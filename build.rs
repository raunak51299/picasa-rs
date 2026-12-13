//! Embeds the Windows icon resource in the executable.
//!
//! The GNU toolchain uses `windres`; the MSVC toolchain uses the Windows SDK
//! `rc.exe`. The icon is loaded again at startup with
//! `winit::window::Icon::from_resource(1, ...)` so the title bar and taskbar
//! use it too.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=packaging/windows/picasa-rs.rc");
    println!("cargo:rerun-if-changed=packaging/windows/picasa-rs.ico");
    println!("cargo:rerun-if-env-changed=PATH");
    println!("cargo:rerun-if-env-changed=ProgramFiles");
    println!("cargo:rerun-if-env-changed=ProgramFiles(x86)");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let rc = root.join("packaging/windows/picasa-rs.rc");

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        compile_msvc(&root, &out, &rc);
    } else {
        compile_gnu(&root, &out, &rc);
    }
}

fn compile_gnu(root: &Path, out: &Path, rc: &Path) {
    let object = out.join("picasa-rs-resource.o");
    // The icon is cosmetic: a missing windres (fresh machine, CI check
    // job) warns and builds without it instead of failing the whole build.
    let status = match Command::new("windres")
        .arg("--input-format=rc")
        .arg("--output-format=coff")
        .arg("-I")
        .arg(root.join("packaging/windows"))
        .arg(rc)
        .arg("-o")
        .arg(&object)
        .status()
    {
        Ok(status) => status,
        Err(error) => {
            println!(
                "cargo:warning=windres not available ({error}); building without the embedded icon"
            );
            return;
        }
    };

    if !status.success() {
        println!(
            "cargo:warning=windres failed with {status}; building without the embedded icon"
        );
        return;
    }
    println!("cargo:rustc-link-arg={}", object.display());
}

fn compile_msvc(root: &Path, out: &Path, rc: &Path) {
    // Same policy as the GNU branch: a missing rc.exe is a warning, not a
    // build failure — the icon is cosmetic and the app tolerates its
    // absence at runtime.
    let Some(rc_exe) = find_rc() else {
        println!(
            "cargo:warning=rc.exe not found; building without the embedded icon (install the Windows SDK or the MSVC build tools for the icon)"
        );
        return;
    };
    let resource = out.join("picasa-rs-resource.res");
    let status = match Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/i")
        .arg(root.join("packaging/windows"))
        .arg("/fo")
        .arg(&resource)
        .arg(rc)
        .status()
    {
        Ok(status) => status,
        Err(error) => {
            println!(
                "cargo:warning=could not run {}: {error}; building without the embedded icon",
                rc_exe.display()
            );
            return;
        }
    };

    if !status.success() {
        println!(
            "cargo:warning=rc.exe failed with {status}; building without the embedded icon"
        );
        return;
    }
    println!("cargo:rustc-link-arg={}", resource.display());
}

fn version_key(path: &Path) -> Vec<u64> {
    path.file_name()
        .map(|name| name.to_string_lossy())
        .map(|name| {
            name.split('.')
                .map(|part| part.parse::<u64>().unwrap_or(0))
                .collect()
        })
        .unwrap_or_default()
}

fn find_rc() -> Option<PathBuf> {
    if let Ok(output) = Command::new("where").arg("rc.exe").output()
        && output.status.success()
        && let Some(line) = String::from_utf8_lossy(&output.stdout).lines().next()
    {
        let path = PathBuf::from(line.trim());
        if path.is_file() {
            return Some(path);
        }
    }

    // Collect candidates from both Program Files roots and pick the newest
    // SDK version overall (numeric version sort, x64 preferred on ties).
    let mut candidates: Vec<(Vec<u64>, PathBuf)> = Vec::new();
    for variable in ["ProgramFiles(x86)", "ProgramFiles"] {
        let Some(base) = env::var_os(variable) else {
            continue;
        };
        let kits = PathBuf::from(base).join("Windows Kits/10/bin");
        let Ok(entries) = std::fs::read_dir(kits) else {
            continue;
        };
        for entry in entries.flatten() {
            let version = entry.path();
            if !version.is_dir() {
                continue;
            }
            let key = version_key(&version);
            for architecture in ["x64", "x86", "arm64"] {
                let candidate = version.join(architecture).join("rc.exe");
                if candidate.is_file() {
                    candidates.push((key.clone(), candidate));
                }
            }
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.into_iter().next().map(|(_, path)| path)
}
