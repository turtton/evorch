//! The explicit `include` list of the user main file.
//!
//! `config.toml` may name further user files in a root-level `include = [...]` list. They are
//! merged after the main file in list order (a glob expands in path order), so a later file
//! wins. Nothing else is read: a `config.d` directory that the list does not name is not a
//! configuration source any more, and its files are only reported (see [`IncludeReport`]).
//!
//! The list is an instruction to the loader, not a setting: it is taken out of the layer before
//! the merge, so it never reaches the effective [`crate::Config`]. Only the user main file may
//! carry one; an included file with an `include` key is an error, so inclusion never nests or
//! loops.
//!
//! Path rules:
//! - A relative path is relative to the directory of the main file, never the working directory.
//!   An absolute path and a leading `~/` (the `HOME` directory) are accepted. `~user`,
//!   environment variables and shell syntax are not expanded.
//! - Only the last path component may be a pattern, made of `*` and `?`; both also match a
//!   leading dot. A directory part with a wildcard, `**`, a character class or a brace is an
//!   error. A pattern matches regular files (or symlinks to them) of one directory, without
//!   descending; no match is not an error.
//! - A path without a pattern names one file. A file that does not exist is skipped with a
//!   warning; anything else that is not a readable regular file is an error.
//! - Two names for the same file (after resolving symlinks) are read once, at the first
//!   position. A direct path to the main file itself is an error.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::error::ConfigError;
use crate::save::invalid_field;

/// The root key of the list.
pub(crate) const KEY: &str = "include";

/// The directory of the legacy automatic drop-ins, which is no longer read by itself.
const LEGACY_DIR: &str = "config.d";

/// What the files of the user layer say, without their contents: for guidance and for diagnosis.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IncludeReport {
    /// The files of the list, in the order they are merged after the main file.
    pub files: Vec<PathBuf>,
    /// Files the list names directly that do not exist (skipped).
    pub missing: Vec<PathBuf>,
    /// `*.toml` files of the legacy `config.d` next to the main file that the list does not
    /// name. They are not read.
    pub legacy_unlisted: Vec<PathBuf>,
    /// Whether the main file already has an `include` list (so a file is added to it, not a
    /// second `include` key).
    pub list_defined: bool,
}

/// Takes the `include` list out of a layer's root table.
///
/// # Errors
/// The value is not a list of non-empty strings.
pub(crate) fn take_directive(layer: &mut toml::Value) -> Result<Option<Vec<String>>, ConfigError> {
    let Some(table) = layer.as_table_mut() else {
        return Ok(None);
    };
    let Some(raw) = table.remove(KEY) else {
        return Ok(None);
    };
    let toml::Value::Array(items) = raw else {
        return Err(invalid_field(KEY, "must be a list of file paths"));
    };
    items
        .into_iter()
        .enumerate()
        .map(|(index, item)| match item {
            toml::Value::String(path) if !path.trim().is_empty() => Ok(path),
            toml::Value::String(_) => Err(invalid_field(
                &format!("{KEY}[{index}]"),
                "must not be empty",
            )),
            _ => Err(invalid_field(
                &format!("{KEY}[{index}]"),
                "must be a string",
            )),
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// An included file is plain configuration: it cannot include more files.
///
/// # Errors
/// The layer has an `include` key (even an empty list).
pub(crate) fn reject_nested(layer: &toml::Value, file: &Path) -> Result<(), ConfigError> {
    if layer
        .as_table()
        .is_some_and(|table| table.contains_key(KEY))
    {
        return Err(invalid_field(
            KEY,
            &format!(
                "{} is an included file; only the main config.toml may have an include list",
                file.display()
            ),
        ));
    }
    Ok(())
}

/// Where a list is resolved from.
pub(crate) struct Context<'a> {
    /// The directory relative paths and `config.d` are taken from.
    pub base: &'a Path,
    /// The main file as the base directory names it.
    pub main: &'a Path,
    pub home: Option<PathBuf>,
    /// A path with a current-format value exists even when the disk has no such file.
    pub overridden: &'a BTreeMap<PathBuf, toml::Value>,
}

pub(crate) struct Resolution {
    pub files: Vec<PathBuf>,
    pub missing: Vec<PathBuf>,
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// Expands the list into the ordered files, reading names and metadata only.
///
/// # Errors
/// An unsupported or malformed entry, a direct entry that is not a regular file, or a directory
/// that cannot be listed.
pub(crate) fn resolve(entries: &[String], ctx: &Context<'_>) -> Result<Resolution, ConfigError> {
    let main = canonical_or_lexical(ctx.main);
    let mut seen = BTreeSet::from([main.clone()]);
    let mut files = Vec::new();
    let mut missing = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let field = format!("{KEY}[{index}]");
        let path = expand(entry, ctx).map_err(|why| invalid_field(&field, why))?;
        let Some(name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
        else {
            return Err(invalid_field(&field, "must name a file"));
        };
        let directory = path.parent().unwrap_or_else(|| Path::new("."));
        check_syntax(entry, directory, &name).map_err(|why| invalid_field(&field, why))?;
        let direct = !name.contains(['*', '?']);
        if direct && canonical_or_lexical(&path) == main {
            return Err(invalid_field(&field, "refers to the main file itself"));
        }
        let candidates = if !direct {
            matches_in(directory, &name).map_err(|why| invalid_field(&field, &why))?
        } else if ctx.overridden.contains_key(&path) {
            vec![path]
        } else {
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_file() => vec![path.clone()],
                Ok(_) => return Err(invalid_field(&field, "is not a regular file")),
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    missing.push(path);
                    continue;
                }
                Err(error) => {
                    return Err(invalid_field(
                        &field,
                        &format!("cannot be accessed ({})", error.kind()),
                    ));
                }
            }
        };
        for candidate in candidates {
            let identity = canonical_or_lexical(&candidate);
            if seen.insert(identity) {
                files.push(candidate);
            }
        }
    }
    Ok(Resolution { files, missing })
}

fn expand(entry: &str, ctx: &Context<'_>) -> Result<PathBuf, &'static str> {
    if entry.ends_with('/') {
        Err("must name a file, not a directory")
    } else if let Some(rest) = entry.strip_prefix("~/") {
        let home = ctx
            .home
            .as_ref()
            .ok_or("starts with `~/` but there is no home directory")?;
        Ok(home.join(rest))
    } else if entry.starts_with('~') {
        Err("only `~/` is expanded; `~user` is not supported")
    } else {
        let path = Path::new(entry);
        Ok(if path.is_absolute() {
            path.to_owned()
        } else {
            ctx.base.join(path)
        })
    }
}

fn check_syntax(entry: &str, directory: &Path, name: &str) -> Result<(), &'static str> {
    if entry.contains("**") || entry.contains(['[', '{']) {
        return Err("`**`, character classes and braces are not supported; use `*` and `?`");
    }
    if directory
        .to_str()
        .is_some_and(|dir| dir.contains(['*', '?']))
    {
        return Err("only the file name may contain `*` or `?`; the directory must be fixed");
    }
    if name.is_empty() {
        return Err("must name a file");
    }
    Ok(())
}

/// The regular files of `directory` whose name matches, in name order.
fn matches_in(directory: &Path, pattern: &str) -> Result<Vec<PathBuf>, String> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("cannot list the directory ({})", error.kind())),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("cannot list the directory ({})", error.kind()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !glob_matches(pattern, &name) {
            continue;
        }
        match std::fs::metadata(entry.path()) {
            Ok(meta) if meta.is_file() => found.push((name, entry.path())),
            Ok(_) => {}
            // A dangling symlink is not a file.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot access a match ({})", error.kind())),
        }
    }
    found.sort();
    Ok(found.into_iter().map(|(_, path)| path).collect())
}

/// `*` matches any run of characters (also none), `?` exactly one.
fn glob_matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                backtrack = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match backtrack {
                Some((star, matched)) => {
                    backtrack = Some((star, matched + 1));
                    p = star + 1;
                    n = matched + 1;
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// The real path of `path`; of a file that does not exist yet, its directory's real path plus
/// the name; the path as written when even that is not available.
fn canonical_or_lexical(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(real) = std::fs::canonicalize(parent)
    {
        return real.join(name);
    }
    path.to_owned()
}

/// `*.toml` files of the legacy `config.d` next to the main file that `listed` does not cover.
/// Names and metadata only; a directory that cannot be listed counts as having none, since
/// this is guidance and not a source.
pub(crate) fn legacy_unlisted(base: &Path, main: &Path, listed: &[PathBuf]) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(base.join(LEGACY_DIR)) else {
        return Vec::new();
    };
    let covered: BTreeSet<PathBuf> = listed
        .iter()
        .map(|path| canonical_or_lexical(path))
        .chain([canonical_or_lexical(main)])
        .collect();
    let mut found: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml") && path.is_file())
        .filter(|path| !covered.contains(&canonical_or_lexical(path)))
        .collect();
    found.sort();
    found
}

/// The legacy `config.d` files that the include list leaves out, and whether the main file has
/// a list at all: the way to read them again differs, and a second `include` key is not valid.
#[derive(Debug, Default)]
pub(crate) struct Unlisted {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) list_defined: bool,
}

/// How to read the legacy files again, as the first words of a message: what to do comes
/// before which files.
pub fn legacy_step(list_defined: bool) -> &'static str {
    if list_defined {
        "Add \"config.d/*.toml\" to the existing include list in config.toml (do not add a second include line)"
    } else {
        "Add include = [\"config.d/*.toml\"] at the top of config.toml, before any [table]"
    }
}

/// The migration guidance for a user whose `config.d` is no longer read.
pub(crate) fn legacy_hint(unlisted: &Unlisted) -> String {
    format!(
        "{} to read the {} file(s) in config.d that are no longer read automatically",
        legacy_step(unlisted.list_defined),
        unlisted.files.len()
    )
}

/// Adds the migration guidance to a load failure when legacy files were left unread, so a
/// core that stops at start tells why without a GUI.
pub(crate) fn with_legacy_hint(error: ConfigError, unlisted: &Unlisted) -> ConfigError {
    let error = match error {
        ConfigError::Migration(message) => ConfigError::Migration(without_values(&message)),
        other => other,
    };
    if unlisted.files.is_empty() {
        return error;
    }
    ConfigError::WithHint {
        source: Box::new(error),
        hint: legacy_hint(unlisted),
    }
}

/// The directory of the legacy drop-ins of a project, which is not read either.
pub(crate) fn project_legacy_files(project_config_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(project_config_dir.join(LEGACY_DIR)) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml") && path.is_file())
        .collect();
    found.sort();
    found
}

/// `message` with the quoted values taken out: a deserialization failure of the merged
/// configuration says `invalid type: string "<value>"`, and the value may come from an included
/// file whose content is not the main file's to show. The key path stays.
pub(crate) fn without_values(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(start) = rest.find(['"', '`']) {
        let (quote, tail) = (&rest[start..=start], &rest[start + 1..]);
        let is_value = quote == "\""
            || rest[..start].ends_with("unknown variant ")
            || rest[..start].ends_with("unknown field ");
        out.push_str(&rest[..=start]);
        let Some(close) = closing_quote(tail, quote) else {
            if is_value {
                out.push('…');
                return out;
            }
            rest = tail;
            continue;
        };
        if is_value {
            out.push('…');
        } else {
            out.push_str(&tail[..close]);
        }
        out.push_str(quote);
        rest = &tail[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Where the quote that ends a quoted span starts in `text`; a backslash escapes the next one.
fn closing_quote(text: &str, quote: &str) -> Option<usize> {
    let mut escaped = false;
    for (index, ch) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if text[index..].starts_with(quote) {
            return Some(index);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_values_are_taken_out_and_key_paths_stay() {
        for (message, shown) in [
            (
                "invalid type: string \"dummy-secret-value-42\", expected u32\nin `metrics.retention_days`",
                "invalid type: string \"…\", expected u32\nin `metrics.retention_days`",
            ),
            (
                "invalid value: string \"a \\\"b\\\" dummy-secret-value-42\", expected x",
                "invalid value: string \"…\", expected x",
            ),
            (
                "unknown variant `dummy-secret-value-42`, expected one of `a`, `b`",
                "unknown variant `…`, expected one of `a`, `b`",
            ),
            ("an unclosed \"dummy-secret-value-42", "an unclosed \"…"),
        ] {
            assert_eq!(without_values(message), shown);
        }
    }

    #[test]
    fn glob_matches_star_question_and_dots() {
        for (pattern, name, expected) in [
            ("*.toml", "a.toml", true),
            ("*.toml", ".a.toml", true),
            ("*.toml", "a.toml.bak", false),
            ("*.toml", ".toml", true),
            ("a?c.toml", "abc.toml", true),
            ("a?c.toml", "ac.toml", false),
            ("10-*-x.toml", "10-mid-x.toml", true),
            ("10-*-x.toml", "10-x.toml", false),
            ("*", "", true),
            ("?", "", false),
            ("a*b*c", "aXbYbZc", true),
        ] {
            assert_eq!(glob_matches(pattern, name), expected, "{pattern} vs {name}");
        }
    }

    #[test]
    fn syntax_outside_the_supported_subset_is_refused() {
        let base = Path::new("/base");
        for entry in [
            "a/**/b.toml",
            "*/x.toml",
            "x[12].toml",
            "{a,b}.toml",
            "~bob/x.toml",
            "dir/",
            "~/",
        ] {
            let ctx = Context {
                base,
                main: &base.join("config.toml"),
                home: Some(PathBuf::from("/home/u")),
                overridden: &BTreeMap::new(),
            };
            assert!(
                resolve(&[entry.to_owned()], &ctx).is_err(),
                "`{entry}` must be refused"
            );
        }
    }

    #[test]
    fn expansion_is_relative_to_the_base_and_only_tilde_slash() {
        let ctx = Context {
            base: Path::new("/base"),
            main: Path::new("/base/config.toml"),
            home: Some(PathBuf::from("/home/u")),
            overridden: &BTreeMap::new(),
        };
        assert_eq!(
            expand("config.d/a.toml", &ctx),
            Ok(PathBuf::from("/base/config.d/a.toml"))
        );
        assert_eq!(
            expand("/abs/a.toml", &ctx),
            Ok(PathBuf::from("/abs/a.toml"))
        );
        assert_eq!(
            expand("~/dot/a.toml", &ctx),
            Ok(PathBuf::from("/home/u/dot/a.toml"))
        );
        // Not expanded: a variable is a literal name.
        assert_eq!(
            expand("$HOME/a.toml", &ctx),
            Ok(PathBuf::from("/base/$HOME/a.toml"))
        );
        assert!(expand("~", &ctx).is_err());
    }
}
