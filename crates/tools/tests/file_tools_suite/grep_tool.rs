//! [`Grep`] ツールの統合テスト。
//!
//! Exercise the bounded executor and direct calls, including output limits.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use event_bus::EventBus;
use sandbox::{DirectSandbox, SandboxBoundary};
use tempfile::TempDir;
use tools::{Grep, Tool, ToolError, ToolExecutionContext, ToolExecutor, ToolResult};

/// Output lines carry the hit's path, so a long `TMPDIR` (as in `nix develop`)
/// reaches the byte cap before the 200-line cap these fixtures exercise.
#[cfg(unix)]
fn short_tempdir() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir_in("/tmp").expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical");
    (dir, root)
}

fn tempdir() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical");
    (dir, root)
}

/// An executor whose file boundary is exactly `root`.
fn executor(root: &Path) -> ToolExecutor {
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(64)),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(root.to_owned()),
    );
    executor.set_file_boundary(&SandboxBoundary::new(root.to_owned()).without_tool_caches());
    executor
}

async fn grep(root: &Path, pattern: &str, path: impl AsRef<Path>) -> Result<ToolResult, ToolError> {
    let ctx = ToolExecutionContext {
        run_id: "run-1".into(),
        ..Default::default()
    };
    executor(root)
        .execute(
            &ctx,
            "grep",
            "call",
            serde_json::json!({"pattern": pattern, "path": path.as_ref()}),
        )
        .await
}

async fn content(root: &Path, pattern: &str, path: impl AsRef<Path>) -> String {
    let result = grep(root, pattern, path).await.expect("search");
    assert!(!result.is_error, "{}", result.content);
    result.content
}

fn write(root: &Path, relative: &str, text: impl AsRef<[u8]>) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).expect("directory");
    fs::write(path, text).expect("fixture");
}

/// The expected output for one `needle` hit per file, in path order.
fn hits(root: &Path, files: &[&str]) -> String {
    files
        .iter()
        .map(|file| format!("{}/{file}:1:needle", root.display()))
        .collect::<Vec<_>>()
        .join("\n")
}

// Given: invalid UTF-8 after the output cap / When: searching a file / Then: validation still fails.
#[tokio::test]
async fn grep_rejects_invalid_utf8_after_cap() {
    let (_dir, root) = tempdir();
    let mut bytes = "hit\n".repeat(1000).into_bytes();
    bytes.push(0xff);
    write(&root, "a", bytes);
    let error = grep(&root, "hit", root.join("a"))
        .await
        .expect_err("invalid UTF-8 must not be hidden by truncation");
    assert!(matches!(error, ToolError::Io { .. }), "{error:?}");
}

// Given: prefix paths and double-digit line numbers / When: searching / Then: sorting uses paths only.
#[tokio::test]
async fn grep_sorts_paths_without_reordering_line_numbers() {
    let (_dir, root) = tempdir();
    #[cfg(unix)]
    let other = "a:1";
    #[cfg(windows)]
    let other = "a-1";
    write(&root, other, "hit\n");
    write(&root, "a", "hit\n".repeat(12));
    let mut expected = (1..=12)
        .map(|n| format!("{}/a:{n}:hit", root.display()))
        .collect::<Vec<_>>();
    expected.push(format!("{}/{other}:1:hit", root.display()));
    assert_eq!(content(&root, "hit", &root).await, expected.join("\n"));
}

#[cfg(unix)]
#[tokio::test]
async fn grep_escapes_newlines_in_file_names() {
    let (_dir, root) = tempdir();
    write(&root, "line\nbreak\rname", "needle\n");

    let output = content(&root, "needle", &root).await;

    assert_eq!(
        output,
        format!("{}/line\\nbreak\\rname:1:needle", root.display())
    );
    assert_eq!(output.lines().count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn grep_sorts_escaped_paths_for_output() {
    let (_dir, root) = tempdir();
    write(&root, "a\nb", "needle\n");
    write(&root, "aA", "needle\n");
    write(&root, "a]", "needle\n");

    // Raw `a<LF>b` sorts before `aA`, while its escaped `a\nb` sorts after it.
    let expected = [
        format!("{}/aA:1:needle", root.display()),
        format!("{}/a\\nb:1:needle", root.display()),
        format!("{}/a]:1:needle", root.display()),
    ]
    .join("\n");
    assert_eq!(content(&root, "needle", &root).await, expected);
}

// Given: an ignored decoy directory / When: searching / Then: only visible hits remain.
#[tokio::test]
async fn grep_respects_gitignore() {
    let (_dir, root) = tempdir();
    fs::create_dir(root.join(".git")).expect("git directory");
    write(&root, ".gitignore", "target/\n");
    write(&root, "target/decoy", "needle decoy\n");
    write(&root, ".hidden", "needle visible\n");
    assert_eq!(
        content(&root, "needle", &root).await,
        format!("{}/.hidden:1:needle visible", root.display())
    );
}

// The bounded executor resolves arguments to absolute names. On Windows
// the user temp path alone can exhaust the byte budget before 200 lines.
// Give the same search code a short relative display name in a direct
// call without changing the process-wide cwd.
#[cfg(windows)]
fn short_tempdir() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir_in(".").unwrap();
    let root = PathBuf::from(dir.path().file_name().unwrap());
    (dir, root)
}

#[cfg(windows)]
async fn short_content(_: &Path, pattern: &str, path: impl AsRef<Path>) -> String {
    Grep::default()
        .execute(serde_json::json!({"pattern":pattern,"path":path.as_ref()}))
        .await
        .unwrap()
        .content
}

#[cfg(unix)]
use self::content as short_content;

// Given: far more hits than the cap / When: searching / Then: output stays bounded.
#[tokio::test]
async fn grep_many_matches_are_bounded() {
    let (_dir, root) = short_tempdir();
    write(&root, "a", "hit\n".repeat(100_000));
    let output = short_content(&root, "hit", &root).await;
    assert_eq!(output.lines().count(), 200);
    assert!(output.len() <= 8192);
    assert!(output.contains("[truncated:"));
}

// Given: 201 hits / When: searching / Then: the summary fits within 200 lines.
#[tokio::test]
async fn grep_output_truncates_over_max_lines() {
    let (_dir, root) = short_tempdir();
    write(&root, "a", "hit\n".repeat(201));
    let output = short_content(&root, "hit", root.join("a")).await;
    assert_eq!(output.lines().count(), 200);
    assert!(output.ends_with("[truncated: 2 more lines]"));
}

// Given: a huge Unicode line / When: searching / Then: even the summary fits in 8 KiB.
#[tokio::test]
async fn grep_output_truncates_over_max_chars() {
    let (_dir, root) = tempdir();
    write(&root, "a", "猫".repeat(100_000));
    let output = content(&root, "猫", root.join("a")).await;
    assert!(output.len() <= 8192);
    assert!(output.contains("[truncated:"));
}

// Given: interleaved creation of two files / When: searching / Then: each file forms one ordered group.
#[tokio::test]
async fn grep_output_is_grouped_by_file() {
    let (_dir, root) = tempdir();
    write(&root, "b", "hit\nhit\n");
    write(&root, "a", "hit\nhit\n");
    let shown = root.display();
    assert_eq!(
        content(&root, "hit", &root).await,
        format!("{shown}/a:1:hit\n{shown}/a:2:hit\n{shown}/b:1:hit\n{shown}/b:2:hit")
    );
}

// Given: 複数行ファイルと一致するパターン / When: grep を実行 / Then: 一致行が `path:行番号:行` 形式で行番号順に返る
#[tokio::test]
async fn grep_matches_lines_in_file_with_line_numbers() {
    let (_dir, root) = tempdir();
    write(
        &root,
        "notes.txt",
        "りんご\napple pie\nno match\napple again\n",
    );
    let path = root.join("notes.txt");
    let shown = path.display();
    assert_eq!(
        content(&root, "apple", &path).await,
        format!("{shown}:2:apple pie\n{shown}:4:apple again")
    );
}

// Given: 入れ子のディレクトリ、.git 内の一致、複数ファイルの一致 / When: grep を実行 / Then: ソート済みの決定論的順序で返り .git の一致は含まれない
#[tokio::test]
async fn grep_recurses_directories_sorted_and_skips_git_dir() {
    let (_dir, root) = tempdir();
    write(&root, "b_second.txt", "needle in b\n");
    write(&root, ".git/config", "needle decoy\n");
    write(&root, "a_dir/second.txt", "needle in a2\n");
    write(&root, "a_dir/first.txt", "needle in a1\n");
    let shown = root.display();
    let output = content(&root, "needle", &root).await;
    assert_eq!(
        output,
        format!(
            "{shown}/a_dir/first.txt:1:needle in a1\n\
             {shown}/a_dir/second.txt:1:needle in a2\n\
             {shown}/b_second.txt:1:needle in b"
        )
    );
    assert!(!output.contains("decoy"), ".git 内の一致は含まれないべき");
}

// Given: 存在しないパス / When: grep を実行 / Then: PathNotFound が返る
#[tokio::test]
async fn grep_missing_path_is_path_not_found() {
    let (_dir, root) = tempdir();
    let missing = root.join("missing.txt");
    let error = grep(&root, "needle", &missing)
        .await
        .expect_err("存在しないパスはエラーになるべき");
    assert!(
        matches!(&error, ToolError::PathNotFound { path } if *path == missing.display().to_string()),
        "実際のエラー: {error:?}"
    );
}

// Given: 不正な正規表現と存在するファイル / When: grep を実行 / Then: InvalidPattern が返る
#[tokio::test]
async fn grep_invalid_regex_is_invalid_pattern() {
    let (_dir, root) = tempdir();
    write(&root, "notes.txt", "content\n");
    let error = grep(&root, "[", root.join("notes.txt"))
        .await
        .expect_err("不正な正規表現はエラーになるべき");
    assert!(
        matches!(&error, ToolError::InvalidPattern { detail } if !detail.is_empty()),
        "実際のエラー: {error:?}"
    );
}

// Given: 一致行のないファイル / When: grep を実行 / Then: 空本文の正常結果が返る
#[tokio::test]
async fn grep_no_match_returns_empty_success() {
    let (_dir, root) = tempdir();
    write(&root, "notes.txt", "alpha\nbeta\n");
    assert_eq!(content(&root, "gamma", root.join("notes.txt")).await, "");
}

// Given: 非 UTF-8 ファイルと一致する UTF-8 ファイルを含むディレクトリ / When: grep を実行 / Then: UTF-8 側の一致のみが返りエラーにはならない
#[tokio::test]
async fn grep_skips_non_utf8_files_in_dir() {
    let (_dir, root) = tempdir();
    write(&root, "binary.bin", [0xFF, 0xFE, 0x00, b'a', 0x80]);
    write(&root, "text.txt", "needle here\n");
    assert_eq!(
        content(&root, "needle", &root).await,
        format!("{}/text.txt:1:needle here", root.display())
    );
}

// Given: 非 UTF-8 ファイルが単一の明示的引数として渡される / When: grep を実行 / Then: Io エラーが返る
#[tokio::test]
async fn grep_explicit_non_utf8_file_is_io_error() {
    let (_dir, root) = tempdir();
    write(&root, "binary.bin", [0xFF, 0xFE]);
    let error = grep(&root, "needle", root.join("binary.bin"))
        .await
        .expect_err("明示的な非 UTF-8 ファイルはエラーになるべき");
    assert!(
        matches!(&error, ToolError::Io { .. }),
        "実際のエラー: {error:?}"
    );
}

// --- ignore rules, read through the descriptors of the searched tree ---

// Given: a worktree whose `.git` is a file / When: searching / Then: its .gitignore applies.
#[tokio::test]
async fn gitignore_applies_in_a_worktree_whose_dot_git_is_a_file() {
    let (_dir, root) = tempdir();
    write(&root, ".git", "gitdir: /nonexistent\n");
    write(&root, ".gitignore", "ignored.txt\n");
    write(&root, "ignored.txt", "needle\n");
    write(&root, "kept.txt", "needle\n");
    assert_eq!(
        content(&root, "needle", &root).await,
        hits(&root, &["kept.txt"])
    );
}

// Given: a repository whose parent .gitignore is inside the region / When: searching a subdirectory / Then: the parent rule hides its match.
#[tokio::test]
async fn a_parent_gitignore_inside_the_region_applies_to_a_subdirectory_search() {
    let (_dir, root) = tempdir();
    fs::create_dir(root.join(".git")).unwrap();
    write(&root, ".gitignore", "skipme/\n");
    write(&root, "sub/skipme/a.txt", "needle\n");
    write(&root, "sub/b.txt", "needle\n");
    write(&root, "top.txt", "needle\n");
    assert_eq!(
        content(&root, "needle", root.join("sub")).await,
        hits(&root.join("sub"), &["b.txt"])
    );
}

// Given: .ignore, .rgignore and a whitelist / When: searching without a repository / Then: .rgignore wins over .ignore.
#[tokio::test]
async fn dot_ignore_and_rgignore_apply_with_rgignore_first() {
    let (_dir, root) = tempdir();
    write(&root, ".ignore", "a.txt\nb.txt\n");
    write(&root, ".rgignore", "!a.txt\nc.txt\n");
    for name in ["a", "b", "c", "d"] {
        write(&root, &format!("{name}.txt"), "needle\n");
    }
    assert_eq!(
        content(&root, "needle", &root).await,
        hits(&root, &["a.txt", "d.txt"])
    );
}

// Given: .git/info/exclude inside the region / When: searching / Then: its rule applies.
#[tokio::test]
async fn git_info_exclude_inside_the_region_applies() {
    let (_dir, root) = tempdir();
    write(&root, ".git/info/exclude", "excluded.txt\n");
    write(&root, "excluded.txt", "needle\n");
    write(&root, "shown.txt", "needle\n");
    assert_eq!(
        content(&root, "needle", &root).await,
        hits(&root, &["shown.txt"])
    );
}

// Given: a .gitignore but no repository / When: searching / Then: it is not applied, as with ripgrep.
#[tokio::test]
async fn gitignore_needs_a_repository() {
    let (_dir, root) = tempdir();
    write(&root, ".gitignore", "x.txt\n");
    write(&root, "x.txt", "needle\n");
    write(&root, "y.txt", "needle\n");
    assert_eq!(
        content(&root, "needle", &root).await,
        hits(&root, &["x.txt", "y.txt"])
    );
}

// Given: a negation in a nested .gitignore / When: searching / Then: the nearer file decides.
#[tokio::test]
async fn a_nested_gitignore_overrides_its_parent() {
    let (_dir, root) = tempdir();
    fs::create_dir(root.join(".git")).unwrap();
    write(&root, ".gitignore", "*.log\n");
    write(&root, "sub/.gitignore", "!keep.log\n");
    for file in ["a.log", "sub/keep.log", "sub/drop.log", "keep.log"] {
        write(&root, file, "needle\n");
    }
    assert_eq!(
        content(&root, "needle", &root).await,
        hits(&root, &["sub/keep.log"])
    );
}

// Given: a nested repository / When: searching / Then: the outer .gitignore does not reach into it.
#[tokio::test]
async fn an_outer_gitignore_stops_at_a_nested_repository() {
    let (_dir, root) = tempdir();
    fs::create_dir(root.join(".git")).unwrap();
    write(&root, ".gitignore", "*.tmp\n");
    write(&root, "a.tmp", "needle\n");
    write(&root, "inner/.git/HEAD", "ref\n");
    write(&root, "inner/b.tmp", "needle\n");
    write(&root, "inner/c.txt", "needle\n");
    assert_eq!(
        content(&root, "needle", &root).await,
        hits(&root, &["inner/b.tmp", "inner/c.txt"])
    );
}

// Given: a Jujutsu directory instead of .git / When: searching / Then: it marks a repository.
#[tokio::test]
async fn a_jujutsu_directory_marks_a_repository() {
    let (_dir, root) = tempdir();
    fs::create_dir(root.join(".jj")).unwrap();
    write(&root, ".gitignore", "x.txt\n");
    write(&root, "x.txt", "needle\n");
    write(&root, "y.txt", "needle\n");
    assert_eq!(
        content(&root, "needle", &root).await,
        hits(&root, &["y.txt"])
    );
}

// Given: anchored and directory-only rules / When: searching / Then: only what they name is hidden.
#[tokio::test]
async fn anchored_and_directory_only_rules_match_as_in_git() {
    let (_dir, root) = tempdir();
    fs::create_dir(root.join(".git")).unwrap();
    write(&root, ".gitignore", "/build\nbuild.txt/\n");
    write(&root, "a/build/x.txt", "needle\n");
    write(&root, "build/y.txt", "needle\n");
    write(&root, "z.txt", "needle\n");
    assert_eq!(
        content(&root, "needle", &root).await,
        hits(&root, &["a/build/x.txt", "z.txt"])
    );
}

// Given: a hidden file and a file named .git below the root / When: searching / Then: hidden files are searched and every `.git` entry is not.
#[tokio::test]
async fn hidden_files_are_searched_and_dot_git_entries_never_are() {
    let (_dir, root) = tempdir();
    write(&root, "sub/.git", "needle\n");
    write(&root, ".hidden", "needle\n");
    write(&root, "ok", "needle\n");
    assert_eq!(
        content(&root, "needle", &root).await,
        hits(&root, &[".hidden", "ok"])
    );
}

// Given: a rule in a directory above the region / When: searching inside the region / Then: it is not read.
#[tokio::test]
async fn rules_above_the_region_are_not_read() {
    let (_dir, outer) = tempdir();
    write(&outer, ".ignore", "*.txt\n");
    let region = outer.join("region");
    write(&region, "a.txt", "needle\n");
    assert_eq!(
        content(&region, "needle", &region).await,
        hits(&region, &["a.txt"])
    );
}

// --- search of the file contents ---

// Given: a file with NUL bytes and a text file / When: walking / Then: the binary file is skipped; named explicitly it is text.
#[tokio::test]
async fn a_walked_file_with_a_nul_byte_is_binary_but_a_named_one_is_text() {
    let (_dir, root) = tempdir();
    write(&root, "bin1", b"foo\nneedle a\nneedle b\0needle c\n");
    write(&root, "text", "needle\n");
    assert_eq!(
        content(&root, "needle", &root).await,
        hits(&root, &["text"])
    );
    assert_eq!(
        content(&root, "needle", root.join("bin1")).await,
        format!(
            "{0}:2:needle a\n{0}:3:needle b\0needle c",
            root.join("bin1").display()
        )
    );
}

// Given: a line that is not UTF-8 beside valid ones / When: walking / Then: only the valid lines are hits.
#[tokio::test]
async fn a_walked_line_that_is_not_utf8_is_dropped_but_counted() {
    let (_dir, root) = tempdir();
    write(&root, "bad8", b"needle \xff bad\nneedle ok\r\n");
    assert_eq!(
        content(&root, "needle", &root).await,
        format!("{}/bad8:2:needle ok", root.display())
    );
}

/// Lines `row <n> xxx…` whose length varies with `n`, so that lines straddle
/// every read boundary.
fn rows(count: usize) -> String {
    (1..=count)
        .map(|n| format!("row {n} {}\n", "x".repeat(n % 97)))
        .collect()
}

// Given: a file spanning several reads / When: searching it named and walked / Then: hits and line numbers equal a straightforward line-by-line reference.
#[tokio::test]
async fn matches_and_line_numbers_are_exact_across_chunk_boundaries() {
    let (_dir, root) = short_tempdir();
    let text = rows(4000);
    assert!(text.len() > 3 * (64 << 10));
    write(&root, "rows.txt", &text);
    let path = PathBuf::from(format!("{}/rows.txt", root.display()));
    let pattern = r"^row \d+ x{96}$";
    let regex = regex::Regex::new(pattern).unwrap();
    let reference = text
        .lines()
        .enumerate()
        .filter(|(_, line)| regex.is_match(line))
        .map(|(index, line)| format!("{}:{}:{line}", path.display(), index + 1))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(reference.lines().count() > 30 && reference.len() < 8000);
    assert_eq!(short_content(&root, pattern, &path).await, reference);
    assert_eq!(short_content(&root, pattern, &root).await, reference);
}

// Given: a hit straddling the first read boundary and a last line without a newline / When: searching / Then: both are found with exact numbers.
#[tokio::test]
async fn a_final_line_without_newline_and_a_boundary_hit_are_found() {
    let (_dir, root) = short_tempdir();
    let mut text = String::new();
    let mut lines = 0;
    while text.len() < (64 << 10) - 3 {
        lines += 1;
        text.push_str("filler line\n");
    }
    text.push_str("needle-at-boundary\n");
    text.push_str("tail needle");
    write(&root, "f", &text);
    let path = PathBuf::from(format!("{}/f", root.display()));
    let expected = format!(
        "{0}:{1}:needle-at-boundary\n{0}:{2}:tail needle",
        path.display(),
        lines + 1,
        lines + 2
    );
    assert_eq!(short_content(&root, "needle", &path).await, expected);
    assert_eq!(short_content(&root, "needle", &root).await, expected);
}

// Given: one line of several MiB with a hit, then a short hit / When: searching / Then: the long line counts as a hit too long to show.
#[tokio::test]
async fn a_line_longer_than_the_buffer_is_matched_and_reported_as_too_long_to_show() {
    let (_dir, root) = tempdir();
    let mut line = "a".repeat(3 << 20);
    line.replace_range((2 << 20)..(2 << 20) + 6, "needle");
    line.push('\n');
    line.push_str("needle short\n");
    write(&root, "long.txt", &line);
    let path = root.join("long.txt");
    assert_eq!(
        content(&root, "needle", &path).await,
        "[truncated: 2 more lines]"
    );
    assert_eq!(
        content(&root, "needle", &root).await,
        "[truncated: at least 1 more lines]"
    );
    assert_eq!(content(&root, "absent", &path).await, "");
}

// Given: a hit that straddles the cut between two windows of a long line / When: searching / Then: it is found.
#[tokio::test]
async fn a_hit_across_the_cut_of_a_long_line_is_found() {
    let (_dir, root) = tempdir();
    let mut line = "a".repeat((1 << 20) - 3);
    line.push_str("needle");
    line.push_str(&"b".repeat(200_000));
    write(&root, "long.txt", &line);
    let output = content(&root, "needle", root.join("long.txt")).await;
    assert_eq!(output, "[truncated: 1 more lines]");
    let output = content(&root, "^needle", root.join("long.txt")).await;
    assert_eq!(output, "", "a cut must not look like a line start");
}

// Given: a long line that is not UTF-8 / When: searching named and walked / Then: the named file fails and the walked line is dropped.
#[tokio::test]
async fn a_long_line_that_is_not_utf8_follows_the_same_rules() {
    let (_dir, root) = tempdir();
    let mut bytes = b"needle ".to_vec();
    bytes.extend(vec![b'a'; 2 << 20]);
    bytes.push(0xff);
    bytes.extend(b"\nneedle ok\n");
    write(&root, "long.txt", bytes);
    let error = grep(&root, "needle", root.join("long.txt"))
        .await
        .expect_err("invalid UTF-8");
    assert!(matches!(error, ToolError::Io { .. }), "{error:?}");
    assert_eq!(
        content(&root, "needle", &root).await,
        format!("{}/long.txt:2:needle ok", root.display())
    );
}

// Given: links inside the searched tree / When: walking / Then: none is followed or reported.
#[cfg(unix)]
#[tokio::test]
async fn links_found_while_walking_are_not_followed() {
    let (_dir, root) = tempdir();
    let (_other, outside) = tempdir();
    write(&outside, "secret.txt", "needle secret\n");
    write(&root, "real.txt", "needle\n");
    std::os::unix::fs::symlink(&outside, root.join("dirlink")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("filelink")).unwrap();
    assert_eq!(
        content(&root, "needle", &root).await,
        hits(&root, &["real.txt"])
    );
}

#[cfg(windows)]
#[tokio::test]
async fn grep_skips_windows_junctions() {
    let (_dir, root) = tempdir();
    let project = root.join("project");
    let outside = root.join("outside");
    write(&project, "visible", "needle\n");
    write(&outside, "secret", "needle private\n");
    let parent = windows_security::installation::Directory::pin(&root).unwrap();
    let status = std::process::Command::new(
        windows_security::system_directory()
            .unwrap()
            .join("cmd.exe"),
    )
    .current_dir(parent.dos_path().unwrap())
    .args(["/d", "/c", "mklink", "/j", r"project\alias", "outside"])
    .status()
    .unwrap();
    assert!(status.success());

    assert_eq!(
        fs::read(project.join("alias/secret")).unwrap(),
        b"needle private\n"
    );
    let recorded = Arc::new(executor(&project));
    recorded.set_workspace_boundary(project.clone()).unwrap();
    for base in [project.clone(), parent.dos_path().unwrap().join("project")] {
        let target = base.join("alias").join("missing");
        assert!(matches!(
            recorded.validate_call(
                ToolExecutionContext::default(),
                "write".into(),
                "outside".into(),
                serde_json::json!({"path":target,"content":"blocked"})
            ),
            Err(ToolError::ExecutionDenied { .. })
        ));
        assert!(!outside.join("missing").exists());
    }
    assert_eq!(
        content(&project, "needle", &project).await,
        hits(&project, &["visible"])
    );
    assert_eq!(
        fs::read(outside.join("secret")).unwrap(),
        b"needle private\n"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn grep_refuses_multiply_linked_files_by_name_and_in_a_walk() {
    let (_dir, root) = tempdir();
    let project = root.join("project");
    let outside = root.join("outside");
    write(&project, "visible", "needle\n");
    write(&outside, "secret", "needle private\n");
    fs::hard_link(outside.join("secret"), project.join("link")).unwrap();
    assert_eq!(
        content(&project, "needle", &project).await,
        hits(&project, &["visible"])
    );
    assert!(
        grep(&project, "needle", project.join("link"))
            .await
            .is_err()
    );
    assert_eq!(
        fs::read(outside.join("secret")).unwrap(),
        b"needle private\n"
    );
}

// Given: no boundary at all / When: the tool is called directly / Then: it runs the same search.
#[tokio::test]
async fn a_direct_call_without_a_boundary_uses_the_same_search() {
    let (_dir, root) = tempdir();
    fs::create_dir(root.join(".git")).unwrap();
    write(&root, ".gitignore", "target/\n");
    write(&root, "target/decoy", "needle decoy\n");
    write(&root, "a.txt", "needle\n");
    let direct = Grep::default()
        .execute(serde_json::json!({"pattern": "needle", "path": root}))
        .await
        .expect("search");
    assert_eq!(direct.content, hits(&root, &["a.txt"]));
    assert_eq!(direct.content, content(&root, "needle", &root).await);
}

// Given: a directory above the search root that can be searched through but not read, holding a rule / When: searching below it / Then: the rule applies and the files are read.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn rules_of_a_search_only_ancestor_still_apply() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, root) = tempdir();
    write(&root, "mid/.ignore", "hide.txt\n");
    write(&root, "mid/sub/hide.txt", "needle\n");
    write(&root, "mid/sub/show.txt", "needle\n");
    let mid = root.join("mid");
    fs::set_permissions(&mid, fs::Permissions::from_mode(0o111)).unwrap();

    let output = grep(&root, "needle", mid.join("sub")).await;

    fs::set_permissions(&mid, fs::Permissions::from_mode(0o755)).unwrap();
    let output = output.expect("search").content;
    assert_eq!(output, hits(&root, &["mid/sub/show.txt"]));
}
