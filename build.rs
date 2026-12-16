//! Stage Windows ConPTY side-load files next to the built binary.
//!
//! `vendor/portable-pty` loads `conpty.dll` only from the executable's own
//! directory so kitty APC passthrough is explicit and packaging-driven. Copy
//! `conpty.dll` + `OpenConsole.exe` there from `TERMRS_CONPTY_DIR`,
//! `vendor/conpty/`, or `%USERPROFILE%\.cargo\bin` when available.

use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=TERMRS_CONPTY_DIR");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return;
    };
    // OUT_DIR is `<target>/<profile>/build/<pkg>/<hash>/out`; the profile
    // directory is the parent of the `build` component (works for older
    // `<profile>/build/<pkg>-<hash>/out` layouts too).
    let Some(profile_dir) = Path::new(&out_dir)
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(Path::parent)
        .map(Path::to_path_buf)
    else {
        return;
    };

    let mut sources: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = std::env::var("TERMRS_CONPTY_DIR") {
        sources.push(PathBuf::from(dir));
    }
    if let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") {
        let local = Path::new(&manifest).join("vendor").join("conpty");
        println!("cargo:rerun-if-changed={}", local.display());
        sources.push(local);
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        sources.push(Path::new(&home).join(".cargo").join("bin"));
    }

    for name in ["conpty.dll", "OpenConsole.exe"] {
        let Some(src_dir) = sources.iter().find(|dir| dir.join(name).is_file()) else {
            continue;
        };
        let src = src_dir.join(name);
        let dst = profile_dir.join(name);
        if let Err(e) = std::fs::copy(&src, &dst) {
            println!(
                "cargo:warning=cannot stage {} -> {}: {e}",
                src.display(),
                dst.display()
            );
        }
    }
}
