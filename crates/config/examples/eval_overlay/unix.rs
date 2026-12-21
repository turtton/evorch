use super::Args;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// `path` made absolute and resolved through every link of its nearest existing ancestor.
fn resolved(path: &Path) -> std::io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut tail = Vec::new();
    let mut head = absolute.as_path();
    loop {
        match fs::canonicalize(head) {
            Ok(real) => {
                return Ok(tail.iter().rev().fold(real, |acc, part| acc.join(part)));
            }
            Err(_) => {
                let (Some(parent), Some(name)) = (head.parent(), head.file_name()) else {
                    return Ok(absolute);
                };
                tail.push(name.to_owned());
                head = parent;
            }
        }
    }
}

fn private_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(content)
}

pub(super) struct Output(PathBuf);

pub(super) fn create(args: &Args) -> Result<Output, String> {
    // Refuse before anything is created: an existing path (a link, even a dangling one) is
    // never reused, and the output is not placed in the source or a forbidden place.
    if fs::symlink_metadata(&args.out).is_ok() {
        return Err(format!(
            "the overlay output already exists, and an existing path is never reused: {}",
            args.out.display()
        ));
    }
    let target = resolved(&args.out).map_err(|error| error.to_string())?;
    for place in std::iter::once(&args.source).chain(args.forbid.iter()) {
        let place = resolved(place).map_err(|error| error.to_string())?;
        if target.starts_with(&place) {
            return Err(format!(
                "the overlay output must not be inside {}: {}",
                place.display(),
                args.out.display()
            ));
        }
    }

    if let Some(parent) = args
        .out
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&args.out)
        .map_err(|error| format!("cannot create {}: {error}", args.out.display()))?;
    Ok(Output(args.out.clone()))
}

impl Output {
    pub(super) fn create_layers(&mut self) -> std::io::Result<()> {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(self.0.join("config.d"))
    }

    pub(super) fn write(&mut self, path: &str, content: &[u8]) -> std::io::Result<()> {
        private_file(&self.0.join(path), content)
    }
}
