//! Fixed, self-contained search utilities. The shell never looks up these
//! names on PATH or passes a command string to the bundled executables.
use super::{super::stage, Image};
use crate::{denied, relative};
use std::{ffi::OsString, io};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Search {
    Ripgrep,
    Fd,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "expected rg [options] PATTERN [PATH...], rg --files [PATH...], fd [options] [PATTERN [PATH...]], or a pipeline ending in rg [options] PATTERN -",
    )
}

impl Search {
    fn name(self) -> &'static str {
        match self {
            Self::Ripgrep => "rg.exe",
            Self::Fd => "fd.exe",
        }
    }

    pub(super) fn resolve(name: &str) -> Option<Self> {
        [Self::Ripgrep, Self::Fd].into_iter().find(|tool| {
            name.eq_ignore_ascii_case(tool.name())
                || name.eq_ignore_ascii_case(tool.name().trim_end_matches(".exe"))
        })
    }

    /// Only switches with known arity. Never allow helper commands, archives,
    /// pattern/ignore files, options from the environment or recursive links.
    /// Move validated flags ahead of an explicit end-of-options marker.
    pub(super) fn arguments(self, words: &[OsString], filter: bool) -> io::Result<Vec<OsString>> {
        let flags: &[&str] = match self {
            // A subtree snapshot deliberately omits the parent repository.
            // Honor its own .gitignore even without a .git ancestor.
            Self::Ripgrep => &[
                "--no-config",
                "--no-ignore-parent",
                "--no-ignore-global",
                "--no-require-git",
            ],
            Self::Fd if filter => return Err(invalid()),
            Self::Fd => &["--no-ignore", "--no-ignore-parent"],
        };
        let mut args: Vec<OsString> = flags.iter().map(OsString::from).collect();
        args.extend(["--color=never".into(), "-j2".into()]);
        let mut files = false;
        let mut operands = Vec::new();
        let mut words = words.iter().map(|arg| arg.to_str().ok_or_else(invalid));
        while let Some(word) = words.next() {
            let word = word?;
            if word == "--" {
                for arg in words {
                    operands.push(arg?);
                }
                break;
            }
            if !word.starts_with('-') || word == "-" {
                operands.push(word);
                continue;
            }
            args.push(word.into());
            match (self, word) {
                (
                    _,
                    "-i" | "--ignore-case" | "-s" | "--case-sensitive" | "--hidden" | "--no-ignore",
                ) => {}
                (Self::Ripgrep, "--files") if !files && !filter => files = true,
                (
                    Self::Ripgrep,
                    "-n"
                    | "--line-number"
                    | "-c"
                    | "--count"
                    | "-l"
                    | "--files-with-matches"
                    | "-w"
                    | "--word-regexp"
                    | "-x"
                    | "--line-regexp"
                    | "-v"
                    | "--invert-match"
                    | "-S"
                    | "--smart-case"
                    | "-F"
                    | "--fixed-strings"
                    | "--json"
                    | "--no-heading",
                ) => {}
                (
                    Self::Fd,
                    "-H" | "-I" | "-g" | "--glob" | "-F" | "--fixed-strings" | "-p" | "--full-path",
                ) => {}
                (_, "-t" | "--type")
                | (Self::Ripgrep, "-g" | "--glob")
                | (Self::Fd, "-e" | "--extension") => {
                    let value = words.next().ok_or_else(invalid)??;
                    if value.is_empty() || value.starts_with('-') {
                        return Err(invalid());
                    }
                    args.push(value.into());
                }
                _ => return Err(invalid()),
            }
        }
        args.push("--".into());
        let mut operands = operands.as_slice();
        if !files {
            let pattern = match operands.split_first() {
                Some((&value, paths)) => {
                    operands = paths;
                    value
                }
                None if self == Self::Fd => ".",
                None => return Err(invalid()),
            };
            args.push(pattern.into());
        }
        if filter {
            if operands != ["-"] {
                return Err(invalid());
            }
            args.push("-".into());
        } else if operands.is_empty() {
            // No implicit stdin or paths chosen from outside the snapshot.
            args.push(".".into());
        } else {
            for &path in operands {
                validate_path(path)?;
                args.push(path.into());
            }
        }
        Ok(args)
    }

    pub(super) fn pin(
        self,
        stage: &stage::Stage,
        workspace: (u64, u64),
        slot: usize,
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Image> {
        // One read-only loader directory per stage, including repeated rg.
        let loader = *["bin-0", "bin-1", "bin-2", "bin-3"]
            .get(slot)
            .ok_or_else(denied)?;
        let name = self.name();
        let mut row = include_str!("../../../search-tools.txt")
            .lines()
            .map(str::split_whitespace)
            .find_map(|mut cols| (cols.next() == Some(name)).then_some(cols))
            .ok_or_else(denied)?;
        let size: u64 = row.next().and_then(|n| n.parse().ok()).ok_or_else(denied)?;
        let digest = row.next().ok_or_else(denied)?;
        let path = std::env::current_exe()?.with_file_name("search").join(name);
        let file = Image::pin_source(&path, workspace, check)?;
        if file.metadata()?.len() != size {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Windows {name} has an unexpected size"),
            ));
        }
        Image::install(stage, Some(loader), (name, file), size, Some(digest), check)
    }
}

fn validate_path(path: &str) -> io::Result<()> {
    if path == "." {
        return Ok(());
    }
    if path == "-" {
        return Err(invalid());
    }
    let path = path
        .strip_prefix("./")
        .or_else(|| path.strip_prefix(r".\"))
        .unwrap_or(path);
    for part in path.split(['/', '\\']) {
        relative::check_name(part).map_err(|_| invalid())?;
    }
    Ok(())
}
