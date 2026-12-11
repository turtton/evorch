//! The file list of a diff made by real Git, against `git diff --numstat -z` of the same trees.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use crate::inspection::diff::{DiffSummary, summarize};

fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "core.quotepath=true",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn tree(dir: &Path) -> String {
    git(dir, &["add", "-A"]);
    String::from_utf8(git(dir, &["write-tree"]))
        .unwrap()
        .trim()
        .to_owned()
}

/// `(added, removed)` per path from `git diff --numstat -z`; `None` counts are binary.
fn numstat(dir: &Path, from: &str, to: &str) -> BTreeMap<String, (Option<u32>, Option<u32>)> {
    let raw = git(dir, &["diff", "--numstat", "-z", from, to]);
    let mut fields = raw
        .split(|b| *b == 0)
        .map(|f| String::from_utf8_lossy(f).into_owned());
    let mut out = BTreeMap::new();
    while let Some(head) = fields.next() {
        if head.is_empty() {
            continue;
        }
        let mut parts = head.splitn(3, '\t');
        let (added, removed, path) = (
            parts.next().unwrap(),
            parts.next().unwrap(),
            parts.next().unwrap(),
        );
        let count = |text: &str| text.parse::<u32>().ok();
        let path = if path.is_empty() {
            fields.next().unwrap();
            fields.next().unwrap()
        } else {
            path.to_owned()
        };
        out.insert(path, (count(added), count(removed)));
    }
    out
}

fn listed(summary: &DiffSummary) -> BTreeMap<String, (Option<u32>, Option<u32>)> {
    summary
        .files
        .iter()
        .map(|file| (file.path.clone(), (file.added, file.removed)))
        .collect()
}

fn diff_of(dir: &Path, from: &str, to: &str) -> String {
    let patch = git(
        dir,
        &[
            "diff",
            "--binary",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            from,
            to,
        ],
    );
    String::from_utf8_lossy(&patch).into_owned()
}

#[test]
fn the_list_of_files_and_their_counts_are_the_ones_git_numstat_gives() {
    // Given: a repository, and a change of every kind a replay can make.
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path();
    git(dir, &["init", "-q"]);
    let write = |name: &str, content: &[u8]| std::fs::write(dir.join(name), content).unwrap();
    let lines = |n: usize| (0..n).map(|i| format!("line {i}\n")).collect::<String>();
    write("plain.txt", lines(5).as_bytes());
    write("a b.txt", lines(4).as_bytes());
    write("old name.txt", lines(30).as_bytes());
    write("gone.txt", lines(3).as_bytes());
    write("blob.bin", &(0..=255).collect::<Vec<u8>>());
    write("script.sh", b"echo hi\n");
    write("dashes.txt", b"keep\n--- not a header\n+++ not a header\n");
    write("empty-gone.txt", b"");
    write("caf\u{e9}.txt", lines(6).as_bytes());
    write("t\tab.txt", lines(6).as_bytes());
    git(dir, &["add", "-A"]);
    let start = tree(dir);

    write("plain.txt", format!("{}extra\n", lines(5)).as_bytes());
    write("a b.txt", lines(3).as_bytes());
    std::fs::rename(dir.join("old name.txt"), dir.join("new\tname \u{e9}.txt")).unwrap();
    std::fs::remove_file(dir.join("gone.txt")).unwrap();
    write("blob.bin", &(0..=255).rev().collect::<Vec<u8>>());
    git(dir, &["update-index", "--chmod=+x", "script.sh"]);
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            dir.join("script.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    write(
        "dashes.txt",
        b"keep\n--- changed header-like\n+++ changed header-like\n+++ added\n",
    );
    write("empty-new.txt", b"");
    std::fs::remove_file(dir.join("empty-gone.txt")).unwrap();
    write("caf\u{e9}.txt", format!("{}x\n", lines(6)).as_bytes());
    write("new binary.bin", &[0, 1, 2, 3, 0, 255]);
    let end = tree(dir);

    // When: the diff Workspace::finish makes is listed.
    let patch = diff_of(dir, &start, &end);
    let summary = summarize(&patch, false);

    // Then: every path and every count is the one numstat gives, and nothing is left out.
    assert_eq!(listed(&summary), numstat(dir, &start, &end));
    assert!(summary.complete, "{summary:?}");
    assert!(summary.files.iter().all(|file| file.path_exact));
    let binary: Vec<_> = summary
        .files
        .iter()
        .filter(|f| f.binary)
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(binary, ["blob.bin", "new binary.bin"]);
}

#[test]
fn a_diff_cut_short_still_lists_every_file_it_reached() {
    // Given: a diff of three files, cut in the middle of the last.
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path();
    git(dir, &["init", "-q"]);
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(dir.join(name), "one\n").unwrap();
    }
    let start = tree(dir);
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(dir.join(name), "one\ntwo\nthree\n").unwrap();
    }
    let patch = diff_of(dir, &start, &tree(dir));
    let cut = &patch[..patch.len() - 8];

    // When / Then: the three are listed, the list says it is not complete, and the cut file has no counts.
    let summary = summarize(cut, true);
    let names: Vec<_> = summary.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(names, ["a.txt", "b.txt", "c.txt"]);
    assert!(!summary.complete);
    assert_eq!(summary.files[2].added, None);
}

#[test]
fn a_diff_cut_between_two_hunks_does_not_report_counts_for_its_last_file() {
    // Given: a text that ends after the first hunk of a file that has a second one.
    let start = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1,2 @@\n a\n+b\n";

    // When: it is summarised as the start of a longer diff.
    let summary = summarize(start, true);

    // Then: the file is listed and its counts are not claimed.
    assert_eq!(summary.files.len(), 1);
    assert_eq!(summary.files[0].added, None);
    assert!(!summary.complete);
    // And: the same text as a whole diff counts it.
    assert_eq!(summarize(start, false).files[0].added, Some(1));
}
