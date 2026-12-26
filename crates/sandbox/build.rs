//! Compiles the macOS launcher (`src/owned/launcher/launcher.c`, ADR 0052),
//! which the library embeds. Other targets build nothing.

use std::{env, path::PathBuf};

const SOURCE: &str = "src/owned/launcher/launcher.c";

fn main() {
    println!("cargo::rerun-if-changed={SOURCE}");
    println!("cargo::rerun-if-env-changed=CC");
    println!("cargo::rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let target = env::var("TARGET").expect("Cargo target");
    let target_cc = format!("CC_{}", target.replace('-', "_"));
    println!("cargo::rerun-if-env-changed={target_cc}");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo OUT_DIR"))
        .join("evorch-sandbox-launcher");
    build_launcher(&target_cc, output);
}

// A check of the macOS adapter from another host (the Linux lint job) has
// no Apple toolchain. It embeds an empty image, which the launcher refuses
// to install, so such a build compiles but launches nothing. The compiler
// call exists on a macOS host only: a build script of the Windows product
// targets names no process start (D-NOPROC, #1954).
#[cfg(not(target_os = "macos"))]
fn build_launcher(_target_cc: &str, output: PathBuf) {
    println!("cargo::warning=not built on macOS: the sandbox launcher is left empty");
    std::fs::write(&output, []).expect("empty launcher image");
}

#[cfg(target_os = "macos")]
fn build_launcher(target_cc: &str, output: PathBuf) {
    use std::{ffi::OsString, process::Command};

    let cc = env::var_os(target_cc)
        .or_else(|| env::var_os("CC"))
        .unwrap_or_else(|| OsString::from("cc"));
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64".to_owned(),
        Ok(arch) => arch.to_owned(),
        Err(error) => panic!("Cargo target architecture: {error}"),
    };
    let status = Command::new(&cc)
        .args(["-arch", &arch, "-std=c11", "-O2", "-Wall", "-Wextra", "-o"])
        .arg(&output)
        .arg(SOURCE)
        .status();
    match status {
        Ok(status) if status.success() => {}
        other => panic!("the macOS sandbox launcher cannot be compiled with {cc:?}: {other:?}"),
    }
}
