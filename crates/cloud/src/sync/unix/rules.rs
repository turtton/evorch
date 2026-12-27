//! The ignore rules that apply where the walk is: `.ignore` over `.gitignore`, and in each
//! the nearest directory first; then the `info/exclude` of the repository that holds the root.
//!
//! An ignore file that is a link or a directory is not read, as git does not follow one. Any
//! other file that cannot be applied in full refuses the enumeration, since a rule that is
//! silently lost would send what the project excludes.
//!
//! The rules are read with or without the case of ASCII letters, as the [`CaseMode`] says.
//! When it says both, each reading is evaluated through all rules on its own and an entry is
//! excluded when either excludes it: a `!` of one reading does not bring back what the other
//! excludes.

use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use sandbox::pinned::{ChildKind, is_path_changed, open_child_file, stat_child, stat_fd_meta};

use super::case::CaseMode;
use super::collector::display;
use super::hook;
use crate::sync::{EnumerateError, IgnoreProblem, LimitKind, Limits};

const NAMES: [&str; 2] = [".ignore", ".gitignore"];

/// The matchers of one ignore file, one for each reading of the [`CaseMode`].
type Matchers = Vec<Gitignore>;

/// The rules of one directory of the walk.
struct Level {
    /// Where the path of an entry, relative to the root, continues below this directory.
    offset: usize,
    /// In the order of [`NAMES`].
    matchers: [Option<Matchers>; 2],
    bytes: u64,
    patterns: u64,
}

/// The `info/exclude` of the repository.
struct Exclude {
    matchers: Matchers,
    /// The root relative to the top of the repository, ending in `/` unless it is the top.
    below: Vec<u8>,
}

/// The rules of the directories from the root down to the current one.
pub(super) struct RuleStack {
    mode: CaseMode,
    exclude: Option<Exclude>,
    levels: Vec<Level>,
    /// What all held matchers were built from.
    bytes: u64,
    patterns: u64,
}

impl RuleStack {
    pub(super) fn new(mode: CaseMode) -> Self {
        Self {
            mode,
            exclude: None,
            levels: Vec::new(),
            bytes: 0,
            patterns: 0,
        }
    }

    /// Reads the ignore files of `dir`, whose path relative to the root is `path`. Every
    /// successful call is paired with [`RuleStack::pop`].
    pub(super) fn push(
        &mut self,
        dir: &impl AsFd,
        path: &[u8],
        limits: &Limits,
    ) -> Result<(), EnumerateError> {
        let mut level = Level {
            offset: if path.is_empty() { 0 } else { path.len() + 1 },
            matchers: [None, None],
            bytes: 0,
            patterns: 0,
        };
        for (name, slot) in NAMES.into_iter().zip(&mut level.matchers) {
            let mut file = path.to_vec();
            if !file.is_empty() {
                file.push(b'/');
            }
            file.extend_from_slice(name.as_bytes());
            let Some(content) = read(dir, name, &file, limits)? else {
                continue;
            };
            let held = (self.bytes, self.patterns);
            *slot = Some(self.compile(&content, &file, limits)?);
            level.bytes += self.bytes - held.0;
            level.patterns += self.patterns - held.1;
        }
        self.levels.push(level);
        Ok(())
    }

    /// Adds the `info/exclude` at `path` for the whole walk. `below` is the root relative to
    /// the top of the repository, ending in `/` unless it is empty.
    pub(super) fn set_exclude(
        &mut self,
        content: &[u8],
        path: &[u8],
        below: Vec<u8>,
        limits: &Limits,
    ) -> Result<(), EnumerateError> {
        let matchers = self.compile(content, path, limits)?;
        self.exclude = Some(Exclude { matchers, below });
        Ok(())
    }

    /// Builds the matchers of one ignore file once it is known to fit the budget, which it
    /// then counts against. The budget is of the file, however many readings there are.
    fn compile(
        &mut self,
        content: &[u8],
        path: &[u8],
        limits: &Limits,
    ) -> Result<Matchers, EnumerateError> {
        let lines = lines(content, path)?;
        let patterns = lines.iter().filter(|line| is_pattern(line)).count() as u64;
        let bytes = content.len() as u64;
        let over = |limit, max| Err(EnumerateError::LimitExceeded { limit, max });
        if patterns > limits.max_rule_file_patterns {
            return over(LimitKind::RuleFilePatterns, limits.max_rule_file_patterns);
        }
        if self.bytes + bytes > limits.max_rule_bytes_held {
            return over(LimitKind::RuleBytesHeld, limits.max_rule_bytes_held);
        }
        if self.patterns + patterns > limits.max_rule_patterns_held {
            return over(LimitKind::RulePatternsHeld, limits.max_rule_patterns_held);
        }
        for _ in &lines {
            hook::added_pattern_line(path);
        }
        let matchers = self
            .mode
            .readings()
            .iter()
            .map(|&ignore_case| build(&lines, path, ignore_case))
            .collect::<Result<_, _>>()?;
        self.bytes += bytes;
        self.patterns += patterns;
        Ok(matchers)
    }

    pub(super) fn pop(&mut self) {
        if let Some(level) = self.levels.pop() {
            self.bytes -= level.bytes;
            self.patterns -= level.patterns;
        }
    }

    /// Whether the rules exclude the entry at `path`, relative to the root.
    pub(super) fn ignored(&self, path: &[u8], is_dir: bool) -> bool {
        (0..self.mode.readings().len()).any(|reading| self.ignored_in(reading, path, is_dir))
    }

    /// What one reading says, through all rules in their order of precedence.
    fn ignored_in(&self, reading: usize, path: &[u8], is_dir: bool) -> bool {
        for kind in 0..NAMES.len() {
            for level in self.levels.iter().rev() {
                let Some(matchers) = &level.matchers[kind] else {
                    continue;
                };
                let below = Path::new(OsStr::from_bytes(&path[level.offset..]));
                match matchers[reading].matched(below, is_dir) {
                    Match::Ignore(_) => return true,
                    Match::Whitelist(_) => return false,
                    Match::None => {}
                }
            }
        }
        self.exclude.as_ref().is_some_and(|exclude| {
            let below = [exclude.below.as_slice(), path].concat();
            let below = Path::new(OsStr::from_bytes(&below));
            matches!(
                exclude.matchers[reading].matched(below, is_dir),
                Match::Ignore(_)
            )
        })
    }

    /// Whether `info/exclude` excludes the root or a directory between the top of the
    /// repository and the root. The walk never asks about them, as it starts at the root.
    pub(super) fn excludes_root(&self) -> bool {
        let Some(exclude) = &self.exclude else {
            return false;
        };
        let ends = exclude.below.iter().enumerate();
        ends.filter(|&(_, &byte)| byte == b'/').any(|(end, _)| {
            let directory = Path::new(OsStr::from_bytes(&exclude.below[..end]));
            exclude
                .matchers
                .iter()
                .any(|matcher| matches!(matcher.matched(directory, true), Match::Ignore(_)))
        })
    }
}

/// The content of the ignore file `name` of `dir`, or `None` when there is none to read.
fn read(
    dir: &impl AsFd,
    name: &str,
    path: &[u8],
    limits: &Limits,
) -> Result<Option<Vec<u8>>, EnumerateError> {
    let refused = |problem| EnumerateError::IgnoreFile {
        path: display(path),
        problem,
    };
    let failed = |error: io::Error| {
        if is_path_changed(&error) {
            EnumerateError::ChangedDuringWalk {
                path: display(path),
            }
        } else {
            refused(IgnoreProblem::Io(error.kind()))
        }
    };
    let name = OsStr::new(name);
    match stat_child(dir, name) {
        Ok(stat) => match stat.kind {
            ChildKind::File => {}
            ChildKind::Symlink | ChildKind::Directory => return Ok(None),
            ChildKind::Other => return Err(refused(IgnoreProblem::NotRegular)),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(error)),
    }
    hook::before_open(path);
    // A file that is gone now was there a moment ago: reading on without its rules would
    // send what it excluded.
    let file = match open_child_file(dir, name) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(EnumerateError::ChangedDuringWalk {
                path: display(path),
            });
        }
        Err(error) => return Err(failed(error)),
    };
    if stat_fd_meta(&file).map_err(failed)?.kind != ChildKind::File {
        return Err(refused(IgnoreProblem::NotRegular));
    }
    hook::read_fault(path).map_err(failed)?;
    let mut content = Vec::new();
    file.take(limits.max_rule_file_bytes.saturating_add(1))
        .read_to_end(&mut content)
        .map_err(failed)?;
    if content.len() as u64 > limits.max_rule_file_bytes {
        return Err(EnumerateError::LimitExceeded {
            limit: LimitKind::RuleFileBytes,
            max: limits.max_rule_file_bytes,
        });
    }
    Ok(Some(content))
}

/// The lines as `GitignoreBuilder::add` splits them: at `\n` or `\r\n`, without a leading
/// byte order mark.
fn lines<'a>(content: &'a [u8], path: &[u8]) -> Result<Vec<&'a str>, EnumerateError> {
    let body = content.strip_suffix(b"\n").unwrap_or(content);
    body.split(|&byte| byte == b'\n')
        .zip(1..)
        .map(|(raw, line)| {
            let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
            let text = std::str::from_utf8(raw).map_err(|_| EnumerateError::IgnoreFile {
                path: display(path),
                problem: IgnoreProblem::NotUtf8 { line },
            })?;
            Ok(if line == 1 {
                text.trim_start_matches('\u{feff}')
            } else {
                text
            })
        })
        .collect()
}

/// Whether the line becomes a pattern, that is, neither blank nor a comment.
fn is_pattern(line: &str) -> bool {
    !line.starts_with('#') && !line.trim_end().is_empty()
}

/// The matcher of one reading. `ignore_case` folds ASCII letters only, in `!` patterns too.
fn build(lines: &[&str], path: &[u8], ignore_case: bool) -> Result<Gitignore, EnumerateError> {
    let refused = |problem| EnumerateError::IgnoreFile {
        path: display(path),
        problem,
    };
    // With the root `.` the matcher takes the paths it is given as they are.
    let mut builder = GitignoreBuilder::new(".");
    // Before the first line, as it only changes the lines that follow.
    builder
        .case_insensitive(ignore_case)
        .map_err(|_| refused(IgnoreProblem::TooLarge))?;
    for (text, line) in lines.iter().zip(1..) {
        builder
            .add_line(None, text)
            .map_err(|_| refused(IgnoreProblem::BadPattern { line }))?;
    }
    builder
        .build()
        .map_err(|_| refused(IgnoreProblem::TooLarge))
}
