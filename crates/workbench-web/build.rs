//! Embeds the dist of the wasm web UI (`scripts/build-web-ui.sh`, ADR 0045 plan v3 §2.6).
//!
//! `EVORCH_WEB_DIST` names a dist directory. Every file in it except `dist-manifest.json` is
//! embedded, under its path relative to the directory, so the table the core carries is exactly
//! the directory the build was given: no list in this crate has to agree with it. Without the
//! variable the table is empty, which is what a plain `cargo build` produces.
//!
//! What a finished binary carries is read back from that table at run time (`evorch-core
//! --print-web-ui-digest`), never from a constant computed here.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::{env, fs};

const MANIFEST: &str = "dist-manifest.json";

fn walk(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf)>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
    {
        let entry = entry.expect("a directory entry");
        let path = entry.path();
        println!("cargo:rerun-if-changed={}", path.display());
        if entry.file_type().expect("a file type").is_dir() {
            walk(root, &path, files);
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .expect("below the root")
            .to_str()
            .unwrap_or_else(|| panic!("{} is not UTF-8", path.display()))
            .replace(std::path::MAIN_SEPARATOR, "/");
        if relative != MANIFEST {
            files.push((relative, path));
        }
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=EVORCH_WEB_DIST");
    println!("cargo:rerun-if-changed=build.rs");
    let mut files = Vec::new();
    if let Some(dist) = env::var_os("EVORCH_WEB_DIST").filter(|value| !value.is_empty()) {
        let root = fs::canonicalize(&dist)
            .unwrap_or_else(|error| panic!("EVORCH_WEB_DIST {dist:?}: {error}"));
        println!("cargo:rerun-if-changed={}", root.display());
        walk(&root, &root, &mut files);
        files.sort();
        assert!(
            files.iter().any(|(path, _)| path == "index.html"),
            "EVORCH_WEB_DIST {} has no index.html",
            root.display()
        );
    }
    let mut table = String::from("pub(crate) const EMBEDDED: &[DistFile] = &[\n");
    for (relative, path) in &files {
        let absolute = fs::canonicalize(path).expect("an absolute path");
        writeln!(
            table,
            "    DistFile {{ path: {relative:?}, body: include_bytes!({:?}) }},",
            absolute.to_str().expect("a UTF-8 path")
        )
        .expect("write to a String");
    }
    table.push_str("];\n");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("web_dist.rs");
    fs::write(out, table).expect("write the table");
}
