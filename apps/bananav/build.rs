//! A deeper stack for BananaV's main thread, the interface's, which calls
//! the plug-ins that run in this process (their editors, their overlays,
//! what they do when a setting changes): 16 MiB, as the engine's threads
//! that call them have (`bv_ofx::PLUGIN_STACK`). Windows gives a program's
//! main thread 1 MiB, and plug-ins' code may recurse deeply or keep large
//! buffers on the stack. It is only reserved address space until used.

use std::path::PathBuf;
use std::process::Command;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/STACK:16777216");
        println!("cargo:rerun-if-changed=bananav.rc");
        println!("cargo:rerun-if-changed=../../packaging/icons/bananav.ico");
        // The Windows SDK is on the compiler's PATH even when Cargo runs
        // outside a Visual Studio developer shell.
        let compiler = cc::Build::new().try_get_compiler()?;
        let rc = compiler
            .get_envs()
            .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            .and_then(|(_, paths)| {
                std::env::split_paths(paths)
                    .map(|dir| dir.join("rc.exe"))
                    .find(|path| path.is_file())
            })
            .unwrap_or_else(|| PathBuf::from("rc.exe"));
        let res = PathBuf::from(std::env::var("OUT_DIR")?).join("bananav.res");
        let status = Command::new(rc)
            .args(["/nologo", "/fo"])
            .arg(&res)
            .arg("bananav.rc")
            .status()?;
        if !status.success() {
            return Err("The Windows resource compiler could not embed the BananaV icon".into());
        }
        println!("cargo:rustc-link-arg-bins={}", res.display());
    }
    Ok(())
}
