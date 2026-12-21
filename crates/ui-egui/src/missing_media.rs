//! Relink files moved since a project was saved. The timeline is never
//! changed: media keep their ids, so every event and take keeps its source.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

use bv_timeline::{MediaId, MediaSource, Project};

use crate::app::BananaApp;
use crate::egui;
use crate::i18n::tr;

#[derive(Debug)]
struct MissingFile {
    id: MediaId,
    path: String,
}

/// A name from a project made on any supported OS, not a path to traverse.
fn file_name(path: &str) -> Option<&str> {
    let name = path.rsplit(['/', '\\']).next()?;
    let mut parts = Path::new(name).components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(_)), None) if !name.contains(':') => Some(name),
        _ => None,
    }
}

fn missing(project: &Project) -> Vec<MissingFile> {
    project
        .media
        .iter()
        .filter_map(|m| match &m.source {
            MediaSource::File { path } if is_veg(path) || !Path::new(path).is_file() => {
                Some(MissingFile {
                    id: m.id,
                    path: path.clone(),
                })
            }
            _ => None,
        })
        .collect()
}

fn is_veg(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("veg"))
}

// VEG is an import format. The nested reader plays the saved BananaV project.
fn replacement_name(path: &str) -> Option<String> {
    let name = file_name(path)?;
    if is_veg(name) {
        return Path::new(name)
            .with_extension("bvproj")
            .into_os_string()
            .into_string()
            .ok();
    }
    Some(name.to_owned())
}

fn name_key(path: &str) -> Option<String> {
    replacement_name(path).map(|name| name.to_lowercase())
}

#[derive(Debug, Default)]
struct SearchResult {
    matches: HashMap<String, Vec<PathBuf>>,
    incomplete: bool,
}

/// Walk the selected directory only, without following symbolic links or
/// junctions. Bound work and memory even on a large drive or a cyclic tree.
fn scan_folder(folder: &Path, names: &HashSet<String>, cancel: &AtomicBool) -> SearchResult {
    const MAX_ENTRIES: usize = 2_000_000;
    const MAX_DEPTH: usize = 128;
    const MAX_MATCHES: usize = 64;
    const MAX_TOTAL_MATCHES: usize = 16_384;
    let mut result = SearchResult::default();
    let Ok(root) = std::fs::read_dir(folder) else {
        result.incomplete = true;
        return result;
    };
    let mut stack = vec![root];
    let mut entries = 0;
    let mut total_matches = 0;
    while let Some(dir) = stack.last_mut() {
        if cancel.load(Ordering::Relaxed) || entries >= MAX_ENTRIES {
            result.incomplete = true;
            break;
        }
        let Some(entry) = dir.next() else {
            stack.pop();
            continue;
        };
        entries += 1;
        let Ok(entry) = entry else {
            result.incomplete = true;
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            result.incomplete = true;
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                // FILE_ATTRIBUTE_REPARSE_POINT, including directory junctions.
                match entry.metadata() {
                    Ok(m) if m.file_attributes() & 0x400 != 0 => continue,
                    Ok(_) => {}
                    Err(_) => {
                        result.incomplete = true;
                        continue;
                    }
                }
            }
            if stack.len() >= MAX_DEPTH {
                result.incomplete = true;
                continue;
            }
            match std::fs::read_dir(entry.path()) {
                Ok(dir) => stack.push(dir),
                Err(_) => result.incomplete = true,
            }
        } else if kind.is_file() {
            let key = entry.file_name().to_string_lossy().to_lowercase();
            if names.contains(&key) {
                let paths = result.matches.entry(key).or_default();
                if paths.len() < MAX_MATCHES && total_matches < MAX_TOTAL_MATCHES {
                    paths.push(entry.path());
                    total_matches += 1;
                } else {
                    result.incomplete = true;
                }
            }
        }
    }
    for paths in result.matches.values_mut() {
        paths.sort();
    }
    result
}

#[derive(Debug)]
struct SearchJob {
    cancel: Arc<AtomicBool>,
    result: mpsc::Receiver<SearchResult>,
    revision: u64,
}

impl Drop for SearchJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Start with the replacement's exact extension, even for formats that
/// are not in the usual media filters. A replacement may have another type.
fn locate_filters(mut dialog: rfd::FileDialog, path: &str) -> rfd::FileDialog {
    if let Some(ext) = file_name(path)
        .and_then(|name| Path::new(name).extension())
        .and_then(|ext| ext.to_str())
        .filter(|ext| {
            !ext.is_empty()
                && ext.len() <= 64
                && ext
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        })
    {
        let lower = ext.to_ascii_lowercase();
        let mut extensions = crate::media_files::cased(&[&lower]);
        if !extensions.iter().any(|e| e == ext) {
            extensions.push(ext.to_string());
        }
        let label = if lower == "bvproj" {
            format!("{} (*.bvproj)", crate::i18n::os_text(tr("BananaV Project")))
        } else {
            format!("*.{lower}")
        };
        dialog = dialog.add_filter(label, &extensions);
    }
    dialog.add_filter(crate::i18n::os_text(tr("All Files")), &["*"])
}

#[derive(Debug)]
pub(crate) struct MissingMedia {
    files: Vec<MissingFile>,
    selected: usize,
    message: Option<String>,
    revision: u64,
    search: Option<SearchJob>,
    candidates: HashMap<String, Vec<PathBuf>>,
}

impl BananaApp {
    pub(crate) fn offer_missing_media(&mut self) {
        let files = missing(self.project());
        self.set_missing_media(files);
    }

    pub(crate) fn offer_missing_media_names(&mut self, names: &[String]) {
        let files = self
            .project()
            .media
            .iter()
            .filter_map(|m| {
                let MediaSource::File { path } = &m.source else {
                    return None;
                };
                (!Path::new(path).is_file()
                    || names.iter().any(|missing| {
                        file_name(path).is_some_and(|name| missing.eq_ignore_ascii_case(name))
                            || missing == &m.name
                    }))
                .then(|| MissingFile {
                    id: m.id,
                    path: path.clone(),
                })
            })
            .collect();
        self.set_missing_media(files);
    }

    fn set_missing_media(&mut self, files: Vec<MissingFile>) {
        self.dialogs.missing_media = (!files.is_empty()).then_some(MissingMedia {
            files,
            selected: 0,
            message: None,
            revision: self.history.revision(),
            search: None,
            candidates: HashMap::new(),
        });
    }
}

impl MissingMedia {
    fn refresh(&mut self, app: &BananaApp) {
        // The importer can also report files that exist but could not be
        // read. Keep these until their source is replaced or removed.
        self.files.retain(|file| {
            app.project().media(file.id).is_some_and(
                |m| matches!(&m.source, MediaSource::File { path } if path == &file.path),
            )
        });
        let known: HashSet<_> = self.files.iter().map(|file| file.id).collect();
        self.files.extend(
            missing(app.project())
                .into_iter()
                .filter(|file| !known.contains(&file.id)),
        );
        self.selected = self.selected.min(self.files.len().saturating_sub(1));
        self.revision = app.history.revision();
    }

    fn locate(&mut self, app: &mut BananaApp) {
        let Some(file) = self.files.get(self.selected) else {
            return;
        };
        let mut dialog =
            rfd::FileDialog::new().set_title(crate::i18n::os_text(tr("Locate Missing Media")));
        let name = replacement_name(&file.path);
        if let Some(name) = &name {
            dialog = dialog.set_file_name(name);
        }
        if let Some(folder) = Path::new(&file.path).parent().filter(|p| p.is_dir()) {
            dialog = dialog.set_directory(folder);
        }
        let Some(path) = locate_filters(dialog, name.as_deref().unwrap_or_default()).pick_file()
        else {
            return;
        };
        self.link(app, file.id, &path);
    }

    fn link(&mut self, app: &mut BananaApp, id: MediaId, path: &Path) {
        self.message = app.relink_media_file(id, path).err();
        if self.message.is_none() {
            self.files.retain(|file| file.id != id);
        }
        self.refresh(app);
    }

    fn start_search(&mut self, folder: PathBuf, ctx: &egui::Context) {
        let names = self
            .files
            .iter()
            .filter_map(|file| name_key(&file.path))
            .collect();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let ctx = ctx.clone();
        match std::thread::Builder::new()
            .name("missing-media-search".into())
            .spawn(move || {
                let result = scan_folder(&folder, &names, &worker_cancel);
                let _ = tx.send(result);
                ctx.request_repaint();
            }) {
            Ok(_) => {
                self.message = None;
                self.candidates.clear();
                self.search = Some(SearchJob {
                    cancel,
                    result: rx,
                    revision: self.revision,
                });
            }
            Err(e) => self.message = Some(trf!("Could not search the folders: {}", e)),
        }
    }

    fn poll_search(&mut self, app: &mut BananaApp) {
        let Some(job) = &self.search else { return };
        let result = match job.result.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        let revision = job.revision;
        self.search = None;
        if revision != app.history.revision() {
            self.message = Some(tr("The project changed. Search again.").into());
        } else if let Some(result) = result {
            self.apply_search(app, result);
        } else {
            self.message = Some(tr("The folder search stopped unexpectedly.").into());
        }
    }

    fn apply_search(&mut self, app: &mut BananaApp, result: SearchResult) {
        // Different original files can have identical names. Never assign
        // the same candidate to both just because the names match.
        let mut originals = HashMap::new();
        let mut ambiguous = HashSet::new();
        for file in &self.files {
            if let Some(key) = name_key(&file.path) {
                if originals
                    .insert(key.clone(), &file.path)
                    .is_some_and(|p| p != &file.path)
                {
                    ambiguous.insert(key);
                }
            }
        }
        let mut found = 0;
        let mut error = None;
        let mut linked = HashSet::new();
        let mut needs_choice = false;
        self.candidates = result.matches;
        let missing_ids: HashSet<_> = self.files.iter().map(|file| file.id).collect();
        let mut used: HashMap<PathBuf, Option<&str>> = app
            .project()
            .media
            .iter()
            .filter_map(|m| match &m.source {
                MediaSource::File { path } if !missing_ids.contains(&m.id) => {
                    Some((PathBuf::from(path), None))
                }
                _ => None,
            })
            .collect();
        for file in &self.files {
            let Some(key) = name_key(&file.path) else {
                continue;
            };
            let Some(paths) = self.candidates.get(&key) else {
                continue;
            };
            if paths.len() != 1
                || ambiguous.contains(&key)
                || result.incomplete
                || paths.first().is_some_and(|p| {
                    used.get(p)
                        .is_some_and(|old| *old != Some(file.path.as_str()))
                })
            {
                needs_choice = true;
                continue;
            }
            if let Some(path) = paths.first() {
                match app.relink_media_file(file.id, path) {
                    Ok(()) => {
                        found += 1;
                        linked.insert(file.id);
                        // Multiple references to the same original are valid;
                        // different original paths of this name were excluded above.
                        used.insert(path.clone(), Some(file.path.as_str()));
                    }
                    Err(e) => error = Some(e),
                }
            }
        }
        self.message = if result.incomplete {
            Some(
                tr("Some folders could not be searched completely. Choose matches manually.")
                    .into(),
            )
        } else if !ambiguous.is_empty() {
            Some(tr("Some missing files share a name. Locate them individually.").into())
        } else if needs_choice {
            Some(tr("Some file names have multiple or conflicting matches. Choose the correct file.").into())
        } else {
            error.or_else(|| {
                (found == 0)
                    .then(|| tr("No matching media files were found in this folder.").into())
            })
        };
        self.files.retain(|file| !linked.contains(&file.id));
        self.refresh(app);
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context, app: &mut BananaApp) -> bool {
        // A non-modal window: a file may also have been replaced in Project
        // Media or removed from the project while this dialog was open.
        if self.revision != app.history.revision() {
            self.refresh(app);
        }
        self.poll_search(app);
        if self.files.is_empty() {
            return false;
        }
        self.selected = self.selected.min(self.files.len() - 1);
        let (mut open, mut locate, mut search, mut skip) = (true, false, false, false);
        let mut cancel_search = false;
        let mut candidate = None;
        let searching = self.search.is_some();
        if searching {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        crate::floating::Window::new(tr("Locate Missing Media"))
            .id(egui::Id::new("missing-media"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_width(500.0);
                ui.label(tr(
                    "Locate the missing files, or search a folder and its subfolders.",
                ));
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(240.0)
                    .show(ui, |ui| {
                        for (i, file) in self.files.iter().enumerate() {
                            if ui
                                .selectable_label(
                                    self.selected == i,
                                    &file.path,
                                )
                                .on_hover_text(&file.path)
                                .clicked()
                            {
                                self.selected = i;
                            }
                        }
                    });
                if let Some(file) = self.files.get(self.selected) {
                    ui.label(egui::RichText::new(&file.path).weak());
                    if is_veg(&file.path) {
                        ui.label(tr("Select the saved .bvproj to play the nested project. If you do not have one yet, open the .veg separately and save it as a BananaV project."));
                    }
                    if let Some(paths) = name_key(&file.path).and_then(|key| self.candidates.get(&key)) {
                        ui.label(tr("Choose the correct file:"));
                        egui::ScrollArea::vertical().id_salt("matching-paths").max_height(160.0).show(ui, |ui| {
                            for path in paths {
                                if ui.button(path.to_string_lossy().into_owned()).clicked() {
                                    candidate = Some((file.id, path.clone()));
                                }
                            }
                        });
                    }
                }
                if let Some(text) = &self.message {
                    ui.colored_label(crate::theme::error(), text);
                }
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    if searching {
                        ui.spinner();
                        ui.label(tr("Searching the folders…"));
                        cancel_search = ui.button(tr("Cancel")).clicked();
                    } else {
                        locate = ui.button(tr("Locate")).clicked();
                        search = ui.button(tr("Search Folder")).clicked();
                    }
                    skip = ui.button(tr("Continue Offline")).clicked();
                });
            });
        if cancel_search {
            self.search = None;
        }
        if let Some((id, path)) = candidate {
            self.link(app, id, &path);
        }
        if locate {
            self.locate(app);
        }
        if search
            && let Some(folder) = rfd::FileDialog::new()
                .set_title(crate::i18n::os_text(tr("Search Folder")))
                .pick_folder()
        {
            self.start_search(folder, ctx);
        }
        if !open || skip {
            // Return focus to the owner rather than leaving Windows with no
            // active application window when the floating viewport closes.
            ctx.send_viewport_cmd_to(
                egui::ViewportId::ROOT,
                egui::ViewportCommand::Minimized(false),
            );
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
        }
        open && !skip && !self.files.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bv_core::Tick;
    use bv_engine::Engine;

    #[test]
    fn nested_veg_locates_the_saved_project_even_when_the_original_exists() {
        assert_eq!(
            replacement_name(r"D:\old\Scene.2.VeG").as_deref(),
            Some("Scene.2.bvproj")
        );
        assert_eq!(replacement_name("clip.MOV").as_deref(), Some("clip.MOV"));
        let dir = std::env::temp_dir().join(format!("bv-relink-veg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let original = dir.join("Scene.2.veg");
        let saved = dir.join("Scene.2.bvproj");
        std::fs::write(&original, []).unwrap();
        let mut app = BananaApp::new(egui::Context::default());
        let mut inner = Project::new(Default::default());
        let bars =
            bv_timeline::MediaInfo::generated(bv_timeline::Generator::ColorBars, &inner.settings);
        let media = inner.add_media(bars);
        let video = inner
            .tracks
            .iter()
            .find(|t| t.kind == bv_timeline::TrackKind::Video)
            .unwrap()
            .id;
        inner
            .insert_media(media, Tick::ZERO, Some(video), None)
            .unwrap();
        std::fs::write(&saved, inner.to_json()).unwrap();
        let mut info = Engine::probe_file(&saved.to_string_lossy()).unwrap();
        info.source = MediaSource::File {
            path: original.to_string_lossy().into_owned(),
        };
        let id = app.modify(|p| p.add_media(info));
        app.offer_missing_media();
        let mut dialog = app.dialogs.missing_media.take().unwrap();
        let names = dialog
            .files
            .iter()
            .filter_map(|file| name_key(&file.path))
            .collect();
        dialog.apply_search(&mut app, scan_folder(&dir, &names, &AtomicBool::new(false)));
        assert!(dialog.files.is_empty());
        assert!(
            matches!(&app.project().media(id).unwrap().source, MediaSource::File { path } if Path::new(path) == saved)
        );
        let _ = std::fs::remove_file(original);
        let _ = std::fs::remove_file(saved);
        let _ = std::fs::remove_dir(dir);
    }

    #[test]
    fn opens_with_missing_media_and_relinks_without_moving_events() {
        let dir = std::env::temp_dir().join(format!("bv-relink-{}", std::process::id()));
        let nested = dir.join("new").join("audio");
        std::fs::create_dir_all(&nested).unwrap();
        let wav = nested.join("sound.wav");
        crate::tabs::trimmer::tests_wav(&wav, 2);
        let mut info = Engine::probe_file(&wav.to_string_lossy()).unwrap();
        let old_path = dir.join("old").join("sound.wav");
        info.source = MediaSource::File {
            path: old_path.to_string_lossy().into_owned(),
        };
        info.name = "My audio".into();
        let mut app = BananaApp::new(egui::Context::default());
        let id = app.modify(|p| p.add_media(info));
        app.place_media(id, Tick::ZERO, None);
        let tracks = app.project().tracks.clone();
        let project_file = dir.join("project.bvproj");
        std::fs::write(&project_file, app.project().to_json()).unwrap();
        app.open_path(project_file.clone());
        let mut dialog = app
            .dialogs
            .missing_media
            .take()
            .expect("missing file dialog");
        assert_eq!(dialog.files.len(), 1);
        assert_eq!(dialog.files[0].id, id);
        assert!(
            app.relink_media_file(id, &dir.join("unreadable.wav"))
                .is_err()
        );
        assert_eq!(app.project().tracks, tracks);
        let names = dialog
            .files
            .iter()
            .filter_map(|file| name_key(&file.path))
            .collect();
        dialog.apply_search(&mut app, scan_folder(&dir, &names, &AtomicBool::new(false)));
        assert!(dialog.files.is_empty());
        assert!(dialog.message.is_none());
        let linked = app.project().media(id).unwrap();
        assert_eq!(linked.name, "My audio");
        assert!(matches!(&linked.source, MediaSource::File { path } if Path::new(path) == wav));
        assert_eq!(app.project().tracks, tracks);
        assert!(app.is_dirty());
        assert!(app.project().check_invariants().is_ok());
        app.undo();
        assert_eq!(missing(app.project()).len(), 1);
        let _ = std::fs::remove_file(wav);
        let _ = std::fs::remove_file(project_file);
        let _ = std::fs::remove_dir(nested);
        let _ = std::fs::remove_dir(dir.join("new"));
        let _ = std::fs::remove_dir(dir);
    }

    #[test]
    fn recursive_search_lists_duplicate_names_without_choosing() {
        let dir = std::env::temp_dir().join(format!("bv-relink-dupes-{}", std::process::id()));
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let first = a.join("sound.wav");
        let second = b.join("sound.wav");
        crate::tabs::trimmer::tests_wav(&first, 2);
        crate::tabs::trimmer::tests_wav(&second, 2);
        let mut info = Engine::probe_file(&first.to_string_lossy()).unwrap();
        let old = dir.join("old").join("sound.wav");
        info.source = MediaSource::File {
            path: old.to_string_lossy().into_owned(),
        };
        let mut app = BananaApp::new(egui::Context::default());
        let id = app.modify(|p| p.add_media(info));
        app.offer_missing_media();
        let mut dialog = app.dialogs.missing_media.take().unwrap();
        let names = dialog
            .files
            .iter()
            .filter_map(|file| name_key(&file.path))
            .collect();
        dialog.apply_search(&mut app, scan_folder(&dir, &names, &AtomicBool::new(false)));
        assert_eq!(dialog.files.len(), 1);
        assert_eq!(
            dialog.candidates.get("sound.wav").unwrap(),
            &[first.clone(), second.clone()]
        );
        assert!(
            matches!(&app.project().media(id).unwrap().source, MediaSource::File { path } if Path::new(path) == old)
        );
        dialog.link(&mut app, id, &second);
        assert!(dialog.files.is_empty());
        assert!(
            matches!(&app.project().media(id).unwrap().source, MediaSource::File { path } if Path::new(path) == second)
        );
        let _ = std::fs::remove_file(first);
        let _ = std::fs::remove_file(second);
        let _ = std::fs::remove_dir(a);
        let _ = std::fs::remove_dir(b);
        let _ = std::fs::remove_dir(dir);
    }

    #[test]
    fn portable_names_never_escape_the_selected_folder() {
        assert_eq!(file_name(r"D:\old\clip.mp4"), Some("clip.mp4"));
        assert_eq!(file_name("/old/clip.mp4"), Some("clip.mp4"));
        assert_eq!(file_name("/old/.."), None);
        assert_eq!(file_name("/old/"), None);
        assert_eq!(file_name("C:relative"), None);
    }
}
