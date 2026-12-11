//! The file list of a trial's `diff.patch`, read the way `git diff --numstat` counts it.
//!
//! The patch is made by `git diff --binary --src-prefix=a/ --dst-prefix=b/` (see
//! `Workspace::finish`). Every `diff --git` line starts exactly one file of the list, whatever
//! else the file has: a text change, a rename, a mode change, an empty file added or deleted
//! (none of these has a hunk) or a binary change. A file whose lines cannot be followed keeps
//! its place with no counts, and the list is marked incomplete.

/// The most files one list keeps.
pub const MAX_LISTED_FILES: usize = 100;
/// The most bytes of a header line kept as a path when no path can be read from it.
const HEADER_FALLBACK_BYTES: usize = 512;

/// One file of a diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    /// `false` when the path is the start of the header line, because no path could be read.
    pub path_exact: bool,
    /// `None` for a binary file and for one whose lines could not be followed.
    pub added: Option<u32>,
    pub removed: Option<u32>,
    pub binary: bool,
}

/// The files a diff changes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiffSummary {
    /// In diff order, at most [`MAX_LISTED_FILES`].
    pub files: Vec<ChangedFile>,
    /// Files beyond the ones listed.
    pub omitted: usize,
    /// Every file is listed with its counts and nothing was cut off.
    pub complete: bool,
}

#[derive(Default)]
struct Current {
    header: String,
    old_path: Path,
    new_path: Path,
    rename_to: Path,
    binary: bool,
    added: u32,
    removed: u32,
    /// Lines left in the open hunk, old and new side.
    hunk: Option<(u32, u32)>,
    /// A line was not understood, so the counts mean nothing.
    broken: bool,
}

/// A path read from a header, or the reason there is none.
type Path = Option<String>;

/// List the files of `patch`. `cut_off` says the text is only the start of the whole diff.
#[must_use]
pub fn summarize(patch: &str, cut_off: bool) -> DiffSummary {
    let mut summary = DiffSummary::default();
    let mut current: Option<Current> = None;
    let mut binary_body = false;
    let mut complete = !cut_off;
    let ends_with_newline = patch.ends_with('\n');
    let lines: Vec<&str> = patch.split('\n').collect();
    // The text after the last newline is a partial line (or nothing).
    let last = lines.len().saturating_sub(1);
    for (position, line) in lines.iter().enumerate() {
        if position == last && (ends_with_newline || line.is_empty()) {
            break;
        }
        let partial = position == last && !ends_with_newline;
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(done) = current.take() {
                finish(done, &mut summary, &mut complete);
            }
            binary_body = false;
            current = Some(Current {
                header: rest.to_owned(),
                ..Current::default()
            });
            if partial && let Some(file) = current.as_mut() {
                file.broken = true;
            }
            continue;
        }
        let Some(file) = current.as_mut() else {
            continue;
        };
        if partial {
            file.broken = true;
        }
        if binary_body {
            continue;
        }
        if let Some((old, new)) = file.hunk {
            if old > 0 || new > 0 {
                hunk_line(file, line, old, new);
                continue;
            }
            file.hunk = None;
            if line.starts_with('\\') {
                continue;
            }
        }
        header_line(file, line, &mut binary_body);
    }
    if let Some(done) = current.take() {
        let mut done = done;
        // A text that is only the start of the diff may stop between two hunks of this file: its
        // counts are not known.
        if cut_off {
            done.broken = true;
        }
        // An open hunk at the end of the text lacks lines.
        if done.hunk.is_some_and(|(old, new)| old > 0 || new > 0) {
            done.broken = true;
        }
        finish(done, &mut summary, &mut complete);
    }
    summary.complete = complete;
    summary
}

fn hunk_line(file: &mut Current, line: &str, old: u32, new: u32) {
    let (old, new) = match line.as_bytes().first() {
        Some(b' ') => (old.saturating_sub(1), new.saturating_sub(1)),
        Some(b'-') => {
            file.removed = file.removed.saturating_add(1);
            (old.saturating_sub(1), new)
        }
        Some(b'+') => {
            file.added = file.added.saturating_add(1);
            (old, new.saturating_sub(1))
        }
        Some(b'\\') => (old, new),
        _ => {
            file.broken = true;
            (0, 0)
        }
    };
    file.hunk = Some((old, new));
}

fn header_line(file: &mut Current, line: &str, binary_body: &mut bool) {
    if let Some(rest) = line.strip_prefix("--- ") {
        file.old_path = path_of(rest, "a/");
    } else if let Some(rest) = line.strip_prefix("+++ ") {
        file.new_path = path_of(rest, "b/");
    } else if let Some(rest) = line
        .strip_prefix("rename to ")
        .or_else(|| line.strip_prefix("copy to "))
    {
        file.rename_to = path_of(rest, "");
    } else if line.starts_with("GIT binary patch") {
        file.binary = true;
        *binary_body = true;
    } else if line.starts_with("Binary files ") {
        file.binary = true;
    } else if let Some(rest) = line.strip_prefix("@@ ") {
        match hunk_counts(rest) {
            Some(counts) => file.hunk = Some(counts),
            None => file.broken = true,
        }
    } else if !KNOWN_HEADERS.iter().any(|known| line.starts_with(known)) {
        file.broken = true;
    }
}

const KNOWN_HEADERS: [&str; 10] = [
    "index ",
    "old mode ",
    "new mode ",
    "new file mode ",
    "deleted file mode ",
    "similarity index ",
    "dissimilarity index ",
    "rename from ",
    "copy from ",
    "\\ ",
];

/// The line counts of `-a,b +c,d @@ ...`.
fn hunk_counts(rest: &str) -> Option<(u32, u32)> {
    let mut parts = rest.split(' ');
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let count = |range: &str| -> Option<u32> {
        match range.split_once(',') {
            Some((_, count)) => count.parse().ok(),
            None => range.parse::<u32>().ok().map(|_| 1),
        }
    };
    Some((count(old)?, count(new)?))
}

fn finish(file: Current, summary: &mut DiffSummary, complete: &mut bool) {
    let (path, exact) = file_path(&file);
    let counted = !file.binary && !file.broken && !file.hunk.is_some_and(|(o, n)| o > 0 || n > 0);
    if !exact || (!file.binary && !counted) {
        *complete = false;
    }
    if summary.files.len() >= MAX_LISTED_FILES {
        summary.omitted += 1;
        *complete = false;
        return;
    }
    summary.files.push(ChangedFile {
        path,
        path_exact: exact,
        added: counted.then_some(file.added),
        removed: counted.then_some(file.removed),
        binary: file.binary,
    });
}

/// A file's path: `+++`, else `---` for a deletion, else `rename to`, else the `diff --git`
/// header, else the start of that header (not exact).
fn file_path(file: &Current) -> (String, bool) {
    if let Some(path) = file
        .new_path
        .clone()
        .or_else(|| file.old_path.clone())
        .or_else(|| file.rename_to.clone())
        .or_else(|| header_path(&file.header))
    {
        return (path, true);
    }
    let mut end = file.header.len().min(HEADER_FALLBACK_BYTES);
    while !file.header.is_char_boundary(end) {
        end -= 1;
    }
    (file.header[..end].to_owned(), false)
}

/// The path of `a/N b/N` (the same `N` twice) or of the quoted forms Git writes.
fn header_path(header: &str) -> Path {
    if !header.starts_with('"') && !header.contains(" \"") {
        let total = header.len();
        // `a/N b/N` is 2N + 5 bytes.
        let name_len = total.checked_sub(5)? / 2;
        if total != 2 * name_len + 5 {
            return None;
        }
        let first = header.get(..2 + name_len)?;
        let second = header.get(3 + name_len..)?;
        let (first, second) = (first.strip_prefix("a/")?, second.strip_prefix("b/")?);
        return (header.as_bytes().get(2 + name_len) == Some(&b' ') && first == second)
            .then(|| first.to_owned());
    }
    let (first, rest) = quoted_or_plain(header)?;
    let _ = first;
    let (second, rest) = quoted_or_plain(rest.strip_prefix(' ')?)?;
    rest.is_empty()
        .then(|| second.strip_prefix("b/").map(str::to_owned))
        .flatten()
}

/// One token of a header: a C-quoted string, or the text up to the next space.
fn quoted_or_plain(text: &str) -> Option<(String, &str)> {
    if text.starts_with('"') {
        let (value, rest) = unquote(text)?;
        return Some((value, rest));
    }
    let end = text.find(' ').unwrap_or(text.len());
    Some((text[..end].to_owned(), &text[end..]))
}

/// A path after `--- `, `+++ ` or `rename to `: C-quoted, or plain up to the tab Git adds after a
/// name that has a space in it. `/dev/null` is no path.
fn path_of(text: &str, prefix: &str) -> Path {
    let value = if text.starts_with('"') {
        let (value, rest) = unquote(text)?;
        if !rest.is_empty() && !rest.starts_with('\t') {
            return None;
        }
        value
    } else {
        text.split('\t').next().unwrap_or(text).to_owned()
    };
    if value == "/dev/null" {
        return None;
    }
    if prefix.is_empty() {
        Some(value)
    } else {
        value.strip_prefix(prefix).map(str::to_owned)
    }
}

/// Undo Git's C-style quoting of a name; the rest of the text follows the closing quote.
fn unquote(text: &str) -> Option<(String, &str)> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut out = Vec::new();
    let mut at = 1;
    while at < bytes.len() {
        match bytes[at] {
            b'"' => {
                return Some((String::from_utf8_lossy(&out).into_owned(), &text[at + 1..]));
            }
            b'\\' => {
                at += 1;
                let escaped = *bytes.get(at)?;
                match escaped {
                    b'a' => out.push(7),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'v' => out.push(11),
                    b'\\' | b'"' => out.push(escaped),
                    b'0'..=b'3' => {
                        let digits = bytes.get(at..at + 3)?;
                        if !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
                            return None;
                        }
                        let value = digits
                            .iter()
                            .fold(0_u32, |acc, d| acc * 8 + u32::from(d - b'0'));
                        out.push(u8::try_from(value).ok()?);
                        at += 2;
                    }
                    _ => return None,
                }
            }
            other => out.push(other),
        }
        at += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, added: Option<u32>, removed: Option<u32>, binary: bool) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            path_exact: true,
            added,
            removed,
            binary,
        }
    }

    #[test]
    fn a_hunk_counts_every_line_even_one_that_looks_like_a_file_header() {
        // Given: a hunk whose removed and added lines start with `---` and `+++`.
        let patch = "diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n ctx\n---- gone\n+++++ new\n";
        // When / Then: both are content, not headers.
        let summary = summarize(patch, false);
        assert_eq!(summary.files, vec![file("f", Some(1), Some(1), false)]);
        assert!(summary.complete);
    }

    #[test]
    fn a_path_with_a_space_loses_the_tab_git_puts_after_it() {
        let patch = "diff --git a/a b.txt b/a b.txt\n--- a/a b.txt\t\n+++ b/a b.txt\t\n@@ -1 +1 @@\n-x\n+y\n";
        assert_eq!(
            summarize(patch, false).files,
            vec![file("a b.txt", Some(1), Some(1), false)]
        );
    }

    #[test]
    fn an_empty_file_added_a_mode_change_and_a_rename_are_listed_with_zero_counts() {
        let patch = concat!(
            "diff --git a/e b/e\nnew file mode 100644\nindex 0000000..e69de29\n",
            "diff --git a/x b/x\nold mode 100644\nnew mode 100755\n",
            "diff --git a/old b/new\nsimilarity index 100%\nrename from old\nrename to new\n",
        );
        let summary = summarize(patch, false);
        assert_eq!(
            summary.files,
            vec![
                file("e", Some(0), Some(0), false),
                file("x", Some(0), Some(0), false),
                file("new", Some(0), Some(0), false),
            ]
        );
        assert!(summary.complete);
    }

    #[test]
    fn a_binary_patch_is_skipped_to_the_next_file() {
        let patch = "diff --git a/b.bin b/b.bin\nindex 1..2 100644\nGIT binary patch\nliteral 3\nKcmZQz\n\nliteral 0\nHcmV?d00001\n\ndiff --git a/t b/t\n--- a/t\n+++ b/t\n@@ -0,0 +1 @@\n+z\n";
        let summary = summarize(patch, false);
        assert_eq!(
            summary.files,
            vec![
                file("b.bin", None, None, true),
                file("t", Some(1), Some(0), false)
            ]
        );
        assert!(summary.complete);
    }

    #[test]
    fn a_deletion_takes_its_path_from_the_old_side() {
        let patch = "diff --git a/gone b/gone\ndeleted file mode 100644\nindex 1..0000000\n--- a/gone\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n";
        assert_eq!(
            summarize(patch, false).files,
            vec![file("gone", Some(0), Some(1), false)]
        );
    }

    #[test]
    fn quoted_names_are_unquoted_in_headers_and_renames() {
        let patch = concat!(
            "diff --git \"a/t\\tab\" \"b/t\\tab\"\nnew file mode 100644\nindex 0..e69de29\n",
            "diff --git \"a/caf\\303\\251\" \"b/new\\303\\251\"\nsimilarity index 100%\n",
            "rename from \"caf\\303\\251\"\nrename to \"new\\303\\251\"\n",
        );
        let names: Vec<_> = summarize(patch, false)
            .files
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(names, ["t\tab", "newé"]);
    }

    #[test]
    fn a_header_that_names_no_path_still_lists_a_file_and_marks_the_list_incomplete() {
        let patch = "diff --git a/x y b/z\nindex 1..2 100644\n";
        let summary = summarize(patch, false);
        assert_eq!(summary.files.len(), 1);
        assert!(!summary.files[0].path_exact);
        assert!(!summary.complete);
    }

    #[test]
    fn a_cut_off_diff_keeps_the_files_it_has_and_is_incomplete() {
        let patch = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n a\n-b\n";
        let summary = summarize(patch, true);
        assert_eq!(summary.files, vec![file("f", None, None, false)]);
        assert!(!summary.complete);
    }

    #[test]
    fn files_beyond_the_listed_ones_are_counted() {
        let patch = "diff --git a/f b/f\nnew file mode 100644\n".repeat(MAX_LISTED_FILES + 3);
        let summary = summarize(&patch, false);
        assert_eq!(summary.files.len(), MAX_LISTED_FILES);
        assert_eq!(summary.omitted, 3);
        assert!(!summary.complete);
    }
}
