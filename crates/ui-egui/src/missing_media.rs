//! Relink files moved since a project was saved. The timeline is never
//! changed: media keep their ids, so every event and take keeps its source.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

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
            MediaSource::File { path } if !Path::new(path).is_file() => Some(MissingFile {
                id: m.id,
                path: path.clone(),
            }),
            _ => None,
        })
        .collect()
}

fn in_folder(folder: &Path, file: &MissingFile) -> Option<PathBuf> {
    let path = folder.join(file_name(&file.path)?);
    path.is_file().then_some(path)
}

#[derive(Debug)]
pub(crate) struct MissingMedia {
    files: Vec<MissingFile>,
    selected: usize,
    message: Option<String>,
    revision: u64,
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
                let name = file_name(path)?;
                names
                    .iter()
                    .any(|missing| missing.eq_ignore_ascii_case(name))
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
        });
    }
}

impl MissingMedia {
    fn refresh(&mut self, app: &BananaApp) {
        self.files = missing(app.project());
        self.selected = self.selected.min(self.files.len().saturating_sub(1));
        self.revision = app.history.revision();
    }

    fn locate(&mut self, app: &mut BananaApp) {
        let Some(file) = self.files.get(self.selected) else {
            return;
        };
        let mut dialog =
            rfd::FileDialog::new().set_title(crate::i18n::os_text(tr("Locate Missing Media")));
        if let Some(name) = file_name(&file.path) {
            dialog = dialog.set_file_name(name);
        }
        if let Some(folder) = Path::new(&file.path).parent().filter(|p| p.is_dir()) {
            dialog = dialog.set_directory(folder);
        }
        let Some(path) = crate::media_files::media_filters(dialog).pick_file() else {
            return;
        };
        self.message = app.relink_media_file(file.id, &path).err();
        self.refresh(app);
    }

    fn search_folder(&mut self, app: &mut BananaApp, folder: &Path) {
        // Different original files can have identical names. Never assign
        // the same candidate to both just because the names match.
        let mut originals = HashMap::new();
        let mut ambiguous = HashSet::new();
        for file in &self.files {
            if let Some(name) = file_name(&file.path) {
                let key = name.to_ascii_lowercase();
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
        for file in &self.files {
            if file_name(&file.path)
                .is_some_and(|name| ambiguous.contains(&name.to_ascii_lowercase()))
            {
                error =
                    Some(tr("Some missing files share a name. Locate them individually.").into());
                continue;
            }
            if let Some(path) = in_folder(folder, file) {
                match app.relink_media_file(file.id, &path) {
                    Ok(()) => found += 1,
                    Err(e) => error = Some(e),
                }
            }
        }
        self.message = error.or_else(|| {
            (found == 0).then(|| tr("No matching media files were found in this folder.").into())
        });
        self.refresh(app);
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context, app: &mut BananaApp) -> bool {
        // A non-modal window: a file may also have been replaced in Project
        // Media or removed from the project while this dialog was open.
        if self.revision != app.history.revision() {
            self.refresh(app);
        }
        if self.files.is_empty() {
            return false;
        }
        self.selected = self.selected.min(self.files.len() - 1);
        let (mut open, mut locate, mut search, mut skip) = (true, false, false, false);
        crate::floating::Window::new(tr("Locate Missing Media"))
            .id(egui::Id::new("missing-media"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_width(500.0);
                ui.label(tr(
                    "Locate the missing files, or search a folder for matching file names.",
                ));
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(240.0)
                    .show(ui, |ui| {
                        for (i, file) in self.files.iter().enumerate() {
                            if ui
                                .selectable_label(
                                    self.selected == i,
                                    file_name(&file.path).unwrap_or(&file.path),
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
                }
                if let Some(text) = &self.message {
                    ui.colored_label(crate::theme::error(), text);
                }
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    locate = ui.button(tr("Locate")).clicked();
                    search = ui.button(tr("Search Folder")).clicked();
                    skip = ui.button(tr("Continue Offline")).clicked();
                });
            });
        if locate {
            self.locate(app);
        }
        if search
            && let Some(folder) = rfd::FileDialog::new()
                .set_title(crate::i18n::os_text(tr("Search Folder")))
                .pick_folder()
        {
            self.search_folder(app, &folder);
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
    fn opens_with_missing_media_and_relinks_without_moving_events() {
        let dir = std::env::temp_dir().join(format!("bv-relink-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("sound.wav");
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
        dialog.search_folder(&mut app, &dir);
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
