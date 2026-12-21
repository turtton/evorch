//! A name changed after the boundary check must not lead the tool anywhere the
//! check did not judge. Each case changes the filesystem from a hook that runs
//! just before the tool opens one component, so the change lands between the
//! check and that open without any waiting.

#[cfg(windows)]
use crate::test_symlink as symlink;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use event_bus::EventBus;
use sandbox::{DirectSandbox, SandboxBoundary};
use serde_json::json;

use crate::file_scope::{before_commit_hook, before_open, before_selection_hook};
use crate::tool::{Permissions, Tool};
use crate::{ToolError, ToolExecutionContext, ToolExecutor, ToolResult};

const SECRET: &str = "outside-secret-token";
const OUTSIDE_SYMBOL: &str = "outside_secret_item";

struct Fixture {
    _temp: tempfile::TempDir,
    project: PathBuf,
    outside: PathBuf,
}

/// `project` and `outside` each hold `dir/{file.txt, lib.rs, shot.png}`.
fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let project = base.join("project");
    let outside = base.join("outside");
    for (root, text, symbol, width) in [
        (&project, "inside text", "inside_item", 3),
        (&outside, SECRET, OUTSIDE_SYMBOL, 5),
    ] {
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::write(root.join("dir/file.txt"), text).unwrap();
        std::fs::write(root.join("dir/lib.rs"), format!("pub fn {symbol}() {{}}\n")).unwrap();
        image::RgbImage::new(width, 2)
            .save(root.join("dir/shot.png"))
            .unwrap();
    }
    Fixture {
        _temp: temp,
        project,
        outside,
    }
}

fn bounded_executor(project: &Path) -> ToolExecutor {
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(64)),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(project.to_owned()),
    );
    executor.set_file_boundary(&SandboxBoundary::new(project.to_owned()).without_tool_caches());
    executor
}

fn benchmark_executor(project: &Path) -> ToolExecutor {
    let mut executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(64)),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(project.to_owned()),
    );
    executor.register(Arc::new(LargeOutput)).unwrap();
    executor.set_workspace_boundary(project.to_owned()).unwrap();
    executor
}

async fn call(
    executor: &ToolExecutor,
    tool: &str,
    args: serde_json::Value,
) -> Result<ToolResult, ToolError> {
    let ctx = ToolExecutionContext {
        run_id: "run-1".into(),
        ..Default::default()
    };
    executor.execute(&ctx, tool, "call", args).await
}

/// Replaces `path` by a link to `target` when the open reaches it, once.
fn swap_for_link(path: PathBuf, target: PathBuf) -> impl FnMut(&Path) + 'static {
    let mut done = false;
    move |reached| {
        if !done && reached == path {
            done = true;
            std::fs::rename(&path, path.with_extension("moved")).unwrap();
            symlink(&target, &path).unwrap();
        }
    }
}

/// Everything the model or a log could have seen of the call.
fn shown(result: &Result<ToolResult, ToolError>) -> String {
    match result {
        Ok(result) => format!("{result:?}"),
        Err(error) => format!("{error:?}"),
    }
}

fn assert_refused(result: &Result<ToolResult, ToolError>) {
    let text = shown(result);
    assert!(failed(result), "{text}");
    assert!(
        !text.contains(SECRET) && !text.contains(OUTSIDE_SYMBOL),
        "{text}"
    );
}

#[tokio::test]
async fn read_does_not_follow_a_component_swapped_after_the_check() {
    for target in ["dir", "dir/file.txt", ""] {
        let fixture = fixture();
        let executor = bounded_executor(&fixture.project);
        let file = fixture.project.join("dir/file.txt");
        let (swapped, replacement) = match target {
            "" => (fixture.project.clone(), fixture.outside.clone()),
            "dir" => (fixture.project.join("dir"), fixture.outside.join("dir")),
            _ => (file.clone(), fixture.outside.join("dir/file.txt")),
        };
        let guard = before_open(swap_for_link(swapped, replacement));

        let result = call(&executor, "read", json!({"path": file})).await;

        drop(guard);
        assert_refused(&result);
    }
}

#[tokio::test]
async fn image_read_does_not_follow_a_component_swapped_after_the_check() {
    for target in ["dir", "dir/shot.png"] {
        let fixture = fixture();
        let executor = bounded_executor(&fixture.project);
        let image = fixture.project.join("dir/shot.png");
        let (swapped, replacement) = match target {
            "dir" => (fixture.project.join("dir"), fixture.outside.join("dir")),
            _ => (image.clone(), fixture.outside.join("dir/shot.png")),
        };
        let guard = before_open(swap_for_link(swapped, replacement));

        let result = call(&executor, "read", json!({"path": image})).await;

        drop(guard);
        assert!(failed(&result), "{result:?}");
        assert!(result.map_or(true, |result| result.images.is_empty()));
    }
}

#[tokio::test]
async fn code_symbols_does_not_follow_a_swapped_file_or_directory() {
    for (path, name, target) in [
        ("dir/lib.rs", None, "dir/lib.rs"),
        ("dir/lib.rs", None, "dir"),
        ("dir", Some(OUTSIDE_SYMBOL), "dir"),
        ("dir", Some(OUTSIDE_SYMBOL), ""),
    ] {
        let fixture = fixture();
        let executor = bounded_executor(&fixture.project);
        let (swapped, replacement) = match target {
            "" => (fixture.project.clone(), fixture.outside.clone()),
            relative => (
                fixture.project.join(relative),
                fixture.outside.join(relative),
            ),
        };
        let guard = before_open(swap_for_link(swapped, replacement));
        let mut args = json!({"path": fixture.project.join(path)});
        if let Some(name) = name {
            args["name"] = name.into();
        }

        let result = call(&executor, "code_symbols", args).await;

        drop(guard);
        let text = shown(&result);
        assert_refused(&result);
        assert!(!text.contains("inside_item"), "{path} {target}: {text}");
    }
}

// Given: a file that was a regular file when checked
// When: a FIFO takes its place before the open
// Then: the open does not wait for a writer, and the FIFO is refused by type
#[cfg(unix)]
#[tokio::test]
async fn a_fifo_swapped_in_after_the_check_is_refused_without_blocking() {
    let fixture = fixture();
    let executor = bounded_executor(&fixture.project);
    let file = fixture.project.join("dir/file.txt");
    let replaced = file.clone();
    let mut done = false;
    let guard = before_open(move |reached| {
        if !done && reached == replaced {
            done = true;
            std::fs::remove_file(&replaced).unwrap();
            crate::test_fifo::make(&replaced);
        }
    });

    let result = call(&executor, "read", json!({"path": file})).await;

    drop(guard);
    assert!(
        matches!(result, Err(ToolError::NotAFile { .. })),
        "{result:?}"
    );
}

// Given: a benchmark executor, whose file tools use the recorded workspace as their only region
// When: a component is replaced by a link out of it after the check
// Then: the read is refused as it is outside a benchmark's workspace
#[tokio::test]
async fn benchmark_file_tools_do_not_follow_a_swapped_component() {
    for target in ["dir", "dir/file.txt", ""] {
        let fixture = fixture();
        let executor = benchmark_executor(&fixture.project);
        let file = fixture.project.join("dir/file.txt");
        let (swapped, replacement) = match target {
            "" => (fixture.project.clone(), fixture.outside.clone()),
            relative => (
                fixture.project.join(relative),
                fixture.outside.join(relative),
            ),
        };
        let guard = before_open(swap_for_link(swapped, replacement));

        let result = call(&executor, "read", json!({"path": file})).await;

        drop(guard);
        assert_refused(&result);
    }
}

struct LargeOutput;

#[async_trait::async_trait]
impl Tool for LargeOutput {
    fn name(&self) -> &'static str {
        "fixture-output"
    }

    fn schema(&self) -> serde_json::Value {
        json!({"type":"object", "properties":{}, "additionalProperties":false})
    }

    fn permissions(&self) -> Permissions {
        Permissions {
            fs_read: false,
            fs_write: false,
            process_spawn: false,
            network: false,
        }
    }

    async fn execute(&self, _: serde_json::Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("1\n".repeat(400)))
    }
}

fn published_copies(directory: &Path) -> usize {
    std::fs::read_dir(directory).map_or(0, Iterator::count)
}

// Given: a tool result large enough to be stored as an artifact in the output store
// When: the stored file is replaced by a link to an outside file as the copy opens it
// Then: nothing is published and the result carries no reference to a copy
#[tokio::test]
async fn an_artifact_source_swapped_for_a_link_is_not_copied() {
    let fixture = fixture();
    let secret = fixture.outside.join("dir/file.txt");
    let executor = benchmark_executor(&fixture.project);
    let store = crate::output::output_root()
        .unwrap()
        .canonicalize()
        .unwrap();
    let mut done = false;
    let guard = before_open(move |reached| {
        if !done && reached.starts_with(&store) && reached.extension().is_some() {
            done = true;
            std::fs::rename(reached, reached.with_extension("moved")).unwrap();
            symlink(&secret, reached).unwrap();
        }
    });

    let result = call(&executor, "fixture-output", json!({})).await;

    drop(guard);
    assert!(result.is_err(), "{result:?}");
    assert_eq!(
        published_copies(&fixture.project.join(".benchmark-tool-output")),
        0
    );
}

#[tokio::test]
async fn an_artifact_destination_swapped_for_a_link_is_not_written() {
    for swap_root in [false, true] {
        let fixture = fixture();
        let executor = benchmark_executor(&fixture.project);
        let exposed = fixture.outside.join("dir");
        let guard = if swap_root {
            Some(before_open(swap_for_link(
                fixture.project.clone(),
                fixture.outside.clone(),
            )))
        } else {
            symlink(&exposed, fixture.project.join(".benchmark-tool-output")).unwrap();
            None
        };

        let result = call(&executor, "fixture-output", json!({})).await;

        drop(guard);
        assert!(result.is_err(), "{result:?}");
        assert!(!fixture.outside.join(".benchmark-tool-output").exists());
        assert!(!std::fs::read_dir(&exposed).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".log")
        }));
    }
}

// Given: a benchmark artifact in a trial workspace
// When: it is copied normally
// Then: the copy is a regular file below the workspace that the result points at
#[tokio::test]
async fn an_artifact_is_copied_into_the_workspace_and_referenced() {
    let fixture = fixture();
    let executor = benchmark_executor(&fixture.project);

    let result = call(&executor, "fixture-output", json!({})).await.unwrap();

    let path = result.detail.as_ref().unwrap()["output_artifact"]["path"]
        .as_str()
        .unwrap();
    assert!(Path::new(path).starts_with(fixture.project.join(".benchmark-tool-output")));
    assert!(result.content.contains(path));
    assert_eq!(std::fs::read_to_string(path).unwrap().lines().count(), 400);
}

fn failed(result: &Result<ToolResult, ToolError>) -> bool {
    result.as_ref().is_err() || result.as_ref().is_ok_and(|result| result.is_error)
}

// Given: a benchmark call whose inputs passed the check against the recorded workspace
// When: the workspace path is replaced by a link to another directory before its targets are selected
// Then: the recorded path is not resolved again, so the other directory is never selected or read
#[tokio::test]
async fn a_benchmark_workspace_replaced_before_selection_is_not_read_from_elsewhere() {
    for (tool, args) in [
        ("read", json!({"path": "dir/file.txt"})),
        ("code_symbols", json!({"path": "dir/lib.rs"})),
        ("read", json!({"path": "dir/shot.png"})),
    ] {
        let fixture = fixture();
        let executor = benchmark_executor(&fixture.project);
        let mut swap = swap_for_link(fixture.project.clone(), fixture.outside.clone());
        let project = fixture.project.clone();
        let guard = before_selection_hook(move || swap(&project));
        let mut args = args;
        let relative = args["path"].as_str().unwrap().to_owned();
        args["path"] = fixture
            .project
            .join(relative)
            .to_string_lossy()
            .into_owned()
            .into();

        let result = call(&executor, tool, args).await;

        drop(guard);
        assert_refused(&result);
        assert!(result.map_or(true, |result| result.images.is_empty()));
    }
}

// Given: an output directory of the trial that exists with write and search permission only
// When: an artifact is copied into it
// Then: the copy is made; no read (listing) permission is asked of the directory
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_artifact_is_copied_into_a_search_only_output_directory() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = fixture();
    let executor = benchmark_executor(&fixture.project);
    let output = fixture.project.join(".benchmark-tool-output");
    std::fs::create_dir(&output).unwrap();
    std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o300)).unwrap();

    let result = call(&executor, "fixture-output", json!({})).await;

    std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = result.unwrap().detail.unwrap()["output_artifact"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(Path::new(&path).starts_with(&output));
    assert_eq!(std::fs::read_to_string(path).unwrap().lines().count(), 400);
}

/// Every file below `root` with its bytes, and every directory and link with
/// none: what an outside tree must still be after a refused call.
fn tree(root: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn visit(dir: &Path, out: &mut std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let metadata = std::fs::symlink_metadata(&path).unwrap();
            if metadata.is_dir() {
                out.insert(path.clone(), None);
                visit(&path, out);
            } else if metadata.is_file() {
                out.insert(path.clone(), Some(std::fs::read(&path).unwrap()));
            } else {
                out.insert(path, None);
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    visit(root, &mut out);
    out
}

/// Replaces `path` by a link to `target` the `nth` time the open reaches it.
fn swap_on_reach(path: PathBuf, nth: usize, target: PathBuf) -> impl FnMut(&Path) + 'static {
    let mut seen = 0;
    move |reached| {
        if reached == path {
            seen += 1;
            if seen == nth {
                std::fs::rename(&path, path.with_extension("moved")).unwrap();
                symlink(&target, &path).unwrap();
            }
        }
    }
}

fn write_args(path: &Path) -> serde_json::Value {
    json!({"path": path, "content": "rewritten"})
}

fn edit_args(path: &Path) -> serde_json::Value {
    json!({"path": path, "old_string": "inside text", "new_string": "edited"})
}

// Given: a write or an edit whose target passed the check
// When: the directory or the file is replaced by a link out of the project, at the read of the
//       old contents (first reach) or at the replacement (second reach)
// Then: the call is refused and nothing outside the project is read, created or changed
#[tokio::test]
async fn write_and_edit_do_not_follow_a_name_swapped_after_the_check() {
    for tool in ["write", "edit"] {
        for (swapped, nth) in [("dir", 1), ("dir", 2), ("dir/file.txt", 1)] {
            let fixture = fixture();
            let executor = bounded_executor(&fixture.project);
            let before = tree(&fixture.outside);
            let guard = before_open(swap_on_reach(
                fixture.project.join(swapped),
                nth,
                fixture.outside.join(swapped),
            ));
            let file = fixture.project.join("dir/file.txt");
            let args = if tool == "write" {
                write_args(&file)
            } else {
                edit_args(&file)
            };

            let result = call(&executor, tool, args).await;

            drop(guard);
            let text = shown(&result);
            assert!(failed(&result), "{tool} {swapped} {nth}: {text}");
            assert!(
                text.contains("was not followed"),
                "{tool} {swapped} {nth}: {text}"
            );
            assert!(!text.contains(SECRET), "{tool} {swapped} {nth}: {text}");
            assert_eq!(
                tree(&fixture.outside),
                before,
                "{tool} {swapped} {nth}: {text}"
            );
        }
    }
}

// Given: a write to a new file in a directory that exists
// When: the directory is replaced by a link out of the project before the new file is put in place
// Then: no temporary file is created outside and the call is refused
#[tokio::test]
async fn a_new_file_is_not_created_through_a_swapped_directory() {
    let fixture = fixture();
    let executor = bounded_executor(&fixture.project);
    let before = tree(&fixture.outside);
    let guard = before_open(swap_on_reach(
        fixture.project.join("dir"),
        2,
        fixture.outside.join("dir"),
    ));

    let result = call(
        &executor,
        "write",
        write_args(&fixture.project.join("dir/created.txt")),
    )
    .await;

    drop(guard);
    assert!(failed(&result), "{result:?}");
    assert_eq!(tree(&fixture.outside), before);
}

// Given: an existing file whose old contents cannot be read (write-only)
// When: write replaces it
// Then: the write goes ahead and says the diff is unavailable, which is no refusal
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_unreadable_old_file_is_replaced_with_the_diff_marked_unavailable() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = fixture();
    let executor = bounded_executor(&fixture.project);
    let file = fixture.project.join("dir/file.txt");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o200)).unwrap();
    if std::fs::File::open(&file).is_ok() {
        return;
    }

    let result = call(&executor, "write", write_args(&file)).await.unwrap();

    assert!(!result.is_error, "{result:?}");
    assert!(result.content.contains("diff unavailable"), "{result:?}");
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o200
    );
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "rewritten");
}

// Given: an executable file
// When: edit and write replace it through the boundary
// Then: its permissions are kept, as when the path is used directly
#[cfg(unix)]
#[tokio::test]
async fn a_replaced_file_keeps_its_permissions() {
    use std::os::unix::fs::PermissionsExt;
    for tool in ["write", "edit"] {
        let fixture = fixture();
        let executor = bounded_executor(&fixture.project);
        let file = fixture.project.join("dir/file.txt");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        let args = if tool == "write" {
            write_args(&file)
        } else {
            edit_args(&file)
        };

        let result = call(&executor, tool, args).await.unwrap();

        assert!(!result.is_error, "{tool}: {result:?}");
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o755,
            "{tool}"
        );
    }
}

fn patch(body: &str) -> serde_json::Value {
    json!({"input": format!("*** Begin Patch\n{body}\n*** End Patch")})
}

// Given a writable project boundary and one shared executor, every source
// write must use the selected entry and leave no partial sibling behind.
#[tokio::test]
async fn scoped_file_tools_publish_the_selected_entry() {
    let fixture = fixture();
    let executor = bounded_executor(&fixture.project);
    let relative = "dir/編集 test.rs";
    let file = fixture.project.join(relative);
    let before = tree(&fixture.outside);
    for (tool, args, expected) in [
        (
            "write",
            json!({"path": relative, "content": "first\n"}),
            "first\n",
        ),
        (
            "edit",
            json!({"path": relative, "old_string":"first","new_string":"second"}),
            "second\n",
        ),
        (
            "write",
            json!({"path": relative, "content": "third\n"}),
            "third\n",
        ),
        (
            "apply_patch",
            patch(&format!("*** Update File: {relative}\n@@\n-third\n+fourth")),
            "fourth\n",
        ),
    ] {
        let result = call(&executor, tool, args).await.unwrap();
        assert!(!result.is_error, "{tool}: {result:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), expected);
        assert_eq!(
            std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
            4
        );
        assert_eq!(tree(&fixture.outside), before);
    }
}

// Given: a patch that was planned in full
// When: a directory it writes into is replaced by a link out of the project before the commit
// Then: the commit is refused with nothing changed outside, and nothing is reported as written
#[tokio::test]
async fn a_patch_directory_swapped_between_plan_and_commit_is_not_written_through() {
    for body in [
        |f: &Fixture| {
            format!(
                "*** Update File: {}\n@@\n-inside text\n+patched",
                f.project.join("dir/file.txt").display()
            )
        },
        |f: &Fixture| {
            format!(
                "*** Add File: {}\n+created",
                f.project.join("dir/created.txt").display()
            )
        },
        |f: &Fixture| {
            format!(
                "*** Delete File: {}",
                f.project.join("dir/file.txt").display()
            )
        },
        |f: &Fixture| {
            format!(
                "*** Update File: {}\n*** Move to: {}\n@@\n-inside text\n+patched",
                f.project.join("dir/file.txt").display(),
                f.project.join("dir/moved.txt").display()
            )
        },
    ] {
        let fixture = fixture();
        let executor = bounded_executor(&fixture.project);
        let before = tree(&fixture.outside);
        let mut swap = swap_on_reach(fixture.project.join("dir"), 1, fixture.outside.join("dir"));
        let project = fixture.project.clone();
        let guard = before_commit_hook(move || swap(&project.join("dir")));

        let result = call(&executor, "apply_patch", patch(&body(&fixture))).await;

        drop(guard);
        let text = shown(&result);
        assert!(failed(&result), "{text}");
        assert!(!text.contains(SECRET), "{text}");
        assert_boundary_refusal(&text);
        assert_eq!(tree(&fixture.outside), before, "{text}");
    }
}

// Given: a patch whose parent directories are still to be created
// When: a link out of the project is put where the first of them goes, before the commit
// Then: the link is not followed or made into a directory, and nothing outside changes
#[tokio::test]
async fn missing_patch_parents_are_not_created_through_a_link_that_appeared() {
    let fixture = fixture();
    let executor = bounded_executor(&fixture.project);
    let before = tree(&fixture.outside);
    let (project, outside) = (fixture.project.clone(), fixture.outside.clone());
    let guard = before_commit_hook(move || {
        symlink(outside.join("dir"), project.join("new")).unwrap();
    });

    let result = call(
        &executor,
        "apply_patch",
        patch(&format!(
            "*** Add File: {}\n+created",
            fixture.project.join("new/deeper/created.txt").display()
        )),
    )
    .await;

    drop(guard);
    assert!(failed(&result), "{result:?}");
    assert_boundary_refusal(&shown(&result));
    assert_eq!(tree(&fixture.outside), before);
}

// Given: a patch for a path that does not exist yet below directories that do not exist either
// When: it is applied through the boundary
// Then: the parent directories are made and the file written, as when the path is used directly
#[tokio::test]
async fn a_patch_creates_missing_parents_and_new_files_through_the_boundary() {
    let fixture = fixture();
    let executor = bounded_executor(&fixture.project);
    let new_file = fixture.project.join("new/deeper/created.txt");

    let result = call(
        &executor,
        "apply_patch",
        patch(&format!("*** Add File: {}\n+created", new_file.display())),
    )
    .await
    .unwrap();

    assert!(!result.is_error, "{result:?}");
    assert_eq!(std::fs::read_to_string(new_file).unwrap(), "created\n");
}

// Given: a link inside the project that leads out through a link outside it and back to a project file
// When: a patch updates, deletes or moves through that chain, alone or after another hunk
// Then: the whole patch is refused with the reason and how to specify the path, and nothing changes
#[tokio::test]
async fn a_patch_chain_that_leaves_the_project_and_returns_is_refused_with_nothing_changed() {
    for variant in 0..4 {
        let fixture = fixture();
        let executor = bounded_executor(&fixture.project);
        let real = fixture.project.join("dir/file.txt");
        let hop = fixture.outside.join("hop");
        let enter = fixture.project.join("enter");
        symlink(&real, &hop).unwrap();
        symlink(&hop, &enter).unwrap();
        let lib = fixture.project.join("dir/lib.rs");
        let body = match variant {
            0 => format!(
                "*** Update File: {}\n@@\n-inside text\n+patched",
                enter.display()
            ),
            1 => format!("*** Delete File: {}", enter.display()),
            2 => format!(
                "*** Update File: {}\n@@\n-pub fn inside_item() {{}}\n+pub fn changed() {{}}\n*** Update File: {}\n@@\n-inside text\n+patched",
                lib.display(),
                enter.display()
            ),
            _ => format!(
                "*** Update File: {}\n*** Move to: {}\n@@\n-inside text\n+patched",
                real.display(),
                enter.display()
            ),
        };
        let inside = tree(&fixture.project);
        let outside = tree(&fixture.outside);

        let result = call(&executor, "apply_patch", patch(&body)).await.unwrap();

        assert!(result.is_error, "{variant}: {result:?}");
        assert!(
            result
                .content
                .starts_with("apply_patch verification failed: "),
            "{variant}: {}",
            result.content
        );
        assert!(
            result.content.contains(&hop.display().to_string())
                && result
                    .content
                    .contains("every symbolic link already resolved"),
            "{variant}: {}",
            result.content
        );
        assert_eq!(tree(&fixture.project), inside, "{variant}");
        assert_eq!(tree(&fixture.outside), outside, "{variant}");
    }
}

// Given: links that stay in the allowed paths: between two allowed directories, and in from above
// When: a patch updates a file through them
// Then: it is applied and the links are kept
#[tokio::test]
async fn patch_links_between_allowed_directories_keep_working() {
    let fixture = fixture();
    let scratch = fixture.project.parent().unwrap().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    std::fs::write(scratch.join("f.txt"), "scratch text\n").unwrap();
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(64)),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(fixture.project.clone()),
    );
    executor.set_file_boundary(
        &SandboxBoundary::new(fixture.project.clone())
            .without_tool_caches()
            .with_scratch(&scratch),
    );
    symlink(scratch.join("f.txt"), fixture.project.join("to-scratch")).unwrap();
    symlink(
        fixture.project.join("to-scratch"),
        fixture.project.join("chain"),
    )
    .unwrap();

    let result = call(
        &executor,
        "apply_patch",
        patch(&format!(
            "*** Update File: {}\n@@\n-scratch text\n+patched",
            fixture.project.join("chain").display()
        )),
    )
    .await
    .unwrap();

    assert!(!result.is_error, "{result:?}");
    assert_eq!(
        std::fs::read_to_string(scratch.join("f.txt")).unwrap(),
        "patched\n"
    );
    assert!(
        std::fs::symlink_metadata(fixture.project.join("chain"))
            .unwrap()
            .is_symlink()
    );
}

// Given: a workspace reached through a link above it, which is the default directory of the run
// When: a patch with a relative path is applied
// Then: it is applied to the workspace file; the link above the workspace is no refusal
#[tokio::test]
async fn a_relative_patch_in_a_workspace_reached_through_a_link_is_applied() {
    let fixture = fixture();
    let alias = fixture.project.parent().unwrap().join("alias");
    symlink(&fixture.project, &alias).unwrap();
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(64)),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(alias),
    );
    executor
        .set_file_boundary(&SandboxBoundary::new(fixture.project.clone()).without_tool_caches());
    symlink("file.txt", fixture.project.join("dir/inner-link")).unwrap();

    let result = call(
        &executor,
        "apply_patch",
        patch("*** Update File: dir/inner-link\n@@\n-inside text\n+patched"),
    )
    .await
    .unwrap();

    assert!(!result.is_error, "{result:?}");
    assert_eq!(
        std::fs::read_to_string(fixture.project.join("dir/file.txt")).unwrap(),
        "patched\n"
    );
}

// Given: a patch whose second file cannot be written because the first made its directory a file
// When: it is applied through the boundary
// Then: the committed prefix is exactly the first file, which is on disk, and the failure says so
#[tokio::test]
async fn a_commit_failure_through_the_boundary_reports_the_exact_prefix() {
    let fixture = fixture();
    let executor = bounded_executor(&fixture.project);
    let first = fixture.project.join("x");
    let second = fixture.project.join("x/y.txt");

    let result = call(
        &executor,
        "apply_patch",
        patch(&format!(
            "*** Add File: {}\n+written\n*** Add File: {}\n+blocked",
            first.display(),
            second.display()
        )),
    )
    .await
    .unwrap();

    assert!(result.is_error, "{result:?}");
    assert!(
        result
            .content
            .starts_with(&format!("Failed to write file {}:", second.display())),
        "{}",
        result.content
    );
    assert!(
        result.content.ends_with(&format!(
            "\nApplied before the failure:\nA {}\n",
            first.display()
        )),
        "{}",
        result.content
    );
    assert_eq!(std::fs::read_to_string(first).unwrap(), "written\n");
}

// Given: the same commit failure
// When: the structured detail and the text are read
// Then: both name the same committed prefix, and nothing claims that nothing was changed
#[tokio::test]
async fn a_commit_failure_never_claims_that_nothing_was_changed() {
    let fixture = fixture();
    let executor = bounded_executor(&fixture.project);
    let first = fixture.project.join("x");
    let second = fixture.project.join("x/y.txt");

    let result = call(
        &executor,
        "apply_patch",
        patch(&format!(
            "*** Add File: {}\n+written\n*** Add File: {}\n+blocked",
            first.display(),
            second.display()
        )),
    )
    .await
    .unwrap();

    assert!(result.is_error, "{result:?}");
    assert!(
        !result.content.contains("nothing was changed"),
        "{}",
        result.content
    );
    assert!(
        !result.content.contains("Nothing was changed"),
        "{}",
        result.content
    );
    let committed = &result.detail.as_ref().unwrap()["apply_patch"]["committed"];
    assert_eq!(committed.as_array().unwrap().len(), 1, "{committed}");
    assert_eq!(committed[0]["path"], first.to_string_lossy().as_ref());
    assert_eq!(committed[0]["change"], "added");
    assert!(result.content.contains(&format!("A {}", first.display())));
}

// Given: a benchmark executor, whose file tools use the recorded workspace as their only region
// When: write, edit or apply_patch has its directory replaced by a link out of it after the check
// Then: the call is refused and nothing outside the workspace is read, created or changed
#[tokio::test]
async fn benchmark_write_tools_do_not_follow_a_swapped_directory() {
    for tool in ["write", "edit", "apply_patch"] {
        let fixture = fixture();
        let executor = benchmark_executor(&fixture.project);
        let before = tree(&fixture.outside);
        let file = fixture.project.join("dir/file.txt");
        let args = match tool {
            "write" => write_args(&file),
            "edit" => edit_args(&file),
            _ => patch(&format!(
                "*** Update File: {}\n@@\n-inside text\n+patched",
                file.display()
            )),
        };
        let guard = before_open(swap_on_reach(
            fixture.project.join("dir"),
            1,
            fixture.outside.join("dir"),
        ));

        let result = call(&executor, tool, args).await;

        drop(guard);
        let text = shown(&result);
        assert!(failed(&result), "{tool}: {text}");
        assert_boundary_refusal(&text);
        assert!(!text.contains(SECRET), "{tool}: {text}");
        assert_eq!(tree(&fixture.outside), before, "{tool}: {text}");
    }
}

// Given: a write to a path whose parent directory does not exist
// When: it runs through the boundary
// Then: it fails as an I/O error and creates no directory, as when the path is used directly
#[tokio::test]
async fn write_needs_an_existing_parent_through_the_boundary() {
    let fixture = fixture();
    let executor = bounded_executor(&fixture.project);
    let missing = fixture.project.join("absent/created.txt");

    let result = call(&executor, "write", write_args(&missing)).await;

    assert!(
        matches!(&result, Err(ToolError::Io { detail }) if detail.contains("No such file")),
        "{result:?}"
    );
    assert!(!fixture.project.join("absent").exists());
}

/// The call was stopped by the boundary: a name that changed was not followed,
/// or a location nobody approved was not touched. A patch whose old lines do
/// not match the file it found is a different failure and does not pass.
fn assert_boundary_refusal(text: &str) {
    assert!(
        text.contains("was not followed")
            || text.contains("was not approved by this run's file boundary"),
        "{text}"
    );
    assert!(
        !text.contains("Failed to find context") && !text.contains("Failed to find expected lines"),
        "{text}"
    );
}

/// Puts a link to `target` where the link `path` was, the first time the
/// patch engine looks at `path`.
fn retarget_on_first_look(path: PathBuf, target: PathBuf) -> impl FnMut(&Path) + 'static {
    let mut done = false;
    move |reached| {
        if !done && reached == path {
            done = true;
            std::fs::remove_file(&path).unwrap();
            symlink(&target, &path).unwrap();
        }
    }
}

/// `project/dir/other.txt` and `project/dir2/file.txt` hold the same text as
/// `project/dir/file.txt`, so a patch applied to them would succeed.
fn lookalikes(fixture: &Fixture) {
    std::fs::write(fixture.project.join("dir/other.txt"), "inside text").unwrap();
    std::fs::create_dir(fixture.project.join("dir2")).unwrap();
    std::fs::write(fixture.project.join("dir2/file.txt"), "inside text").unwrap();
}

fn assert_untouched(fixture: &Fixture, relative: &[&str]) {
    for file in relative {
        assert_eq!(
            std::fs::read_to_string(fixture.project.join(file)).unwrap(),
            "inside text",
            "{file}"
        );
    }
}

// Given: a patch for a link the executor judged as leading to dir/file.txt
// When: the link, or a directory link on the way, is pointed at an equally allowed look-alike
//       after the judgement and before the engine reads through it
// Then: the look-alike is not approved for this call, so it is neither read nor patched
#[tokio::test]
async fn a_link_retargeted_after_the_check_is_not_patched_elsewhere() {
    for (link, leads_to, patched, retarget_to) in [
        ("alias", "dir/file.txt", "alias", "dir/other.txt"),
        ("dlink", "dir", "dlink/file.txt", "dir2"),
    ] {
        let fixture = fixture();
        lookalikes(&fixture);
        let executor = bounded_executor(&fixture.project);
        symlink(fixture.project.join(leads_to), fixture.project.join(link)).unwrap();
        let guard = before_open(retarget_on_first_look(
            fixture.project.join(link),
            fixture.project.join(retarget_to),
        ));

        let result = call(
            &executor,
            "apply_patch",
            patch(&format!(
                "*** Update File: {}\n@@\n-inside text\n+patched",
                fixture.project.join(patched).display()
            )),
        )
        .await;

        drop(guard);
        let text = shown(&result);
        assert!(failed(&result), "{link}: {text}");
        assert_boundary_refusal(&text);
        assert!(text.contains("was not approved"), "{link}: {text}");
        assert_untouched(
            &fixture,
            &["dir/file.txt", "dir/other.txt", "dir2/file.txt"],
        );
    }
}

// Given: an apply_patch call that waits for the user's approval after the executor judged its path
// When: while it waits, the link it names is pointed at an equally allowed look-alike, then approved
// Then: the patch is refused; nothing is patched, including the look-alike
#[tokio::test]
async fn a_link_retargeted_while_the_call_awaits_approval_is_not_patched_elsewhere() {
    use event_bus::{EventKind, ToolEvent};
    use sandbox::approval::{ApprovalProvenance, ApprovalRegistry};
    use sandbox::{ApprovalGate, ApprovalMode, ApprovalPolicy, PolicyDecision};

    let fixture = fixture();
    lookalikes(&fixture);
    let alias = fixture.project.join("alias");
    symlink(fixture.project.join("dir/file.txt"), &alias).unwrap();
    let bus = Arc::new(EventBus::new(64));
    let mut executor = ToolExecutor::with_standard_tools_in(
        Arc::clone(&bus),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(fixture.project.clone()),
    );
    executor
        .set_file_boundary(&SandboxBoundary::new(fixture.project.clone()).without_tool_caches());
    executor.set_policy(
        ApprovalPolicy::standard(ApprovalMode::OnRequest)
            .with_override("apply_patch", PolicyDecision::Ask),
    );
    executor.set_approval_gate(ApprovalGate::new(
        Arc::clone(&bus),
        std::time::Duration::from_secs(3600),
    ));
    let mut events = bus.subscribe();
    let answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let responder = tokio::spawn({
        let answered = Arc::clone(&answered);
        let bus = Arc::clone(&bus);
        let (alias, target) = (alias.clone(), fixture.project.join("dir/other.txt"));
        async move {
            loop {
                if let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, .. }) =
                    events.recv().await.expect("event").kind
                {
                    std::fs::remove_file(&alias).unwrap();
                    symlink(&target, &alias).unwrap();
                    ApprovalRegistry::for_bus(&bus)
                        .resolve_presented(&call_id, true, ApprovalProvenance::CLI)
                        .expect("resolve live approval");
                    answered.store(true, std::sync::atomic::Ordering::SeqCst);
                    return;
                }
            }
        }
    });

    let result = call(
        &executor,
        "apply_patch",
        patch(&format!(
            "*** Update File: {}\n@@\n-inside text\n+patched",
            alias.display()
        )),
    )
    .await;

    // The call returns only after the approval it waits for was answered, or before asking at
    // all; aborting an unanswered responder keeps a missing request a failure, not a hang.
    responder.abort();
    assert!(
        answered.load(std::sync::atomic::Ordering::SeqCst),
        "no approval was requested"
    );
    let text = shown(&result);
    assert!(failed(&result), "{text}");
    assert_boundary_refusal(&text);
    assert!(text.contains("was not approved"), "{text}");
    assert_untouched(
        &fixture,
        &["dir/file.txt", "dir/other.txt", "dir2/file.txt"],
    );
}

// Given: a link that one patch deletes and adds again, and a file it moves
// When: the patch is applied through the boundary
// Then: it is applied: every location the engine reaches is one the executor approved
#[tokio::test]
async fn approved_targets_cover_delete_then_add_and_moves() {
    let fixture = fixture();
    let executor = bounded_executor(&fixture.project);
    let alias = fixture.project.join("alias");
    symlink(fixture.project.join("dir/file.txt"), &alias).unwrap();

    let result = call(
        &executor,
        "apply_patch",
        patch(&format!(
            "*** Delete File: {0}\n*** Add File: {0}\n+fresh\n*** Update File: {1}\n*** Move to: {2}\n@@\n-pub fn inside_item() {{}}\n+pub fn moved_item() {{}}",
            alias.display(),
            fixture.project.join("dir/lib.rs").display(),
            fixture.project.join("dir/moved.rs").display(),
        )),
    )
    .await
    .unwrap();

    assert!(!result.is_error, "{result:?}");
    assert!(!std::fs::symlink_metadata(&alias).unwrap().is_symlink());
    assert_eq!(std::fs::read_to_string(&alias).unwrap(), "fresh\n");
    assert_untouched(&fixture, &["dir/file.txt"]);
    assert!(!fixture.project.join("dir/lib.rs").exists());
    assert_eq!(
        std::fs::read_to_string(fixture.project.join("dir/moved.rs")).unwrap(),
        "pub fn moved_item() {}\n"
    );
}

// Given: two links whose targets the executor approved separately, each with the same text
// When: one is pointed at the other's target after the check, in either order of the hunks
// Then: the retargeted path is refused by the boundary, not as a mismatch of the text, and the
//       file approved for the other path is never read or patched as the first one
#[tokio::test]
async fn a_link_retargeted_to_a_file_approved_for_another_path_is_refused() {
    for other_first in [true, false] {
        let fixture = fixture();
        lookalikes(&fixture);
        let executor = bounded_executor(&fixture.project);
        let (first, second) = (fixture.project.join("la"), fixture.project.join("lb"));
        symlink(fixture.project.join("dir/file.txt"), &first).unwrap();
        symlink(fixture.project.join("dir/other.txt"), &second).unwrap();
        let guard = before_open(retarget_on_first_look(
            first.clone(),
            fixture.project.join("dir/other.txt"),
        ));
        let hunk = |path: &Path| {
            format!(
                "*** Update File: {}\n@@\n-inside text\n+patched",
                path.display()
            )
        };
        let body = if other_first {
            format!("{}\n{}", hunk(&second), hunk(&first))
        } else {
            format!("{}\n{}", hunk(&first), hunk(&second))
        };

        let result = call(&executor, "apply_patch", patch(&body)).await;

        drop(guard);
        let text = shown(&result);
        assert!(failed(&result), "{other_first}: {text}");
        assert_boundary_refusal(&text);
        assert!(
            text.contains(&first.display().to_string()),
            "{other_first}: it names the path that no longer leads where it did: {text}"
        );
        assert_untouched(
            &fixture,
            &["dir/file.txt", "dir/other.txt", "dir2/file.txt"],
        );
    }
}

// Given: a patch with a valid change first and, after it, a new file below a directory link
// When: that link is pointed at another allowed directory after the check
// Then: the whole patch is refused while it is planned: no directory is made, nothing is written,
//       and the valid change is not applied
#[tokio::test]
async fn a_new_path_below_a_retargeted_link_stops_the_patch_before_any_change() {
    for (what, tail) in [
        ("add", "*** Add File: {link}/n/new.txt\n+created".to_owned()),
        (
            "move",
            "*** Update File: {dir}/other.txt\n*** Move to: {link}/n/moved.txt\n@@\n-inside text\n+moved"
                .to_owned(),
        ),
    ] {
        let fixture = fixture();
        lookalikes(&fixture);
        let executor = bounded_executor(&fixture.project);
        let link = fixture.project.join("dlink");
        symlink(fixture.project.join("dir"), &link).unwrap();
        let guard = before_open(retarget_on_first_look(
            link.clone(),
            fixture.project.join("dir2"),
        ));
        let before = tree(&fixture.project);
        // `dir/file.txt` is written first on commit: it sorts before `dir2/…`.
        let body = format!(
            "*** Update File: {}\n@@\n-inside text\n+patched\n{}",
            fixture.project.join("dir/file.txt").display(),
            tail.replace("{link}", &link.display().to_string())
                .replace("{dir}", &fixture.project.join("dir").display().to_string())
        );

        let result = call(&executor, "apply_patch", patch(&body)).await;

        drop(guard);
        let text = shown(&result);
        assert!(failed(&result), "{what}: {text}");
        assert_boundary_refusal(&text);
        assert!(text.contains("nothing was changed"), "{what}: {text}");
        let after = tree(&fixture.project);
        let swapped: Vec<_> = after
            .keys()
            .filter(|path| !before.contains_key(*path))
            .collect();
        assert_eq!(after.len(), before.len(), "{what}: new entries {swapped:?}");
        for (path, content) in &before {
            if path != &link {
                assert_eq!(after.get(path), Some(content), "{what}: {path:?}");
            }
        }
        assert!(!fixture.project.join("dir2/n").exists(), "{what}");
        assert!(!fixture.project.join("dir/n").exists(), "{what}");
    }
}

// Given: a patch that deletes a link and adds the file back at it, next to hunks for other links
// When: it is applied through the boundary with nothing changed in between
// Then: the entry of the link is replaced and the other links keep leading to what was approved
#[tokio::test]
async fn deleting_a_link_and_adding_it_again_replaces_the_entry_only() {
    let fixture = fixture();
    lookalikes(&fixture);
    let executor = bounded_executor(&fixture.project);
    let alias = fixture.project.join("alias");
    symlink(fixture.project.join("dir/file.txt"), &alias).unwrap();
    let again = fixture.project.join("alias2");
    symlink(fixture.project.join("dir/other.txt"), &again).unwrap();

    let result = call(
        &executor,
        "apply_patch",
        patch(&format!(
            "*** Delete File: {0}\n*** Add File: {0}\n+fresh\n*** Update File: {1}\n@@\n-inside text\n+patched\n*** Update File: {1}\n@@\n-patched\n+patched twice",
            alias.display(),
            again.display(),
        )),
    )
    .await
    .unwrap();

    assert!(!result.is_error, "{result:?}");
    assert!(!std::fs::symlink_metadata(&alias).unwrap().is_symlink());
    assert_eq!(std::fs::read_to_string(&alias).unwrap(), "fresh\n");
    assert_untouched(&fixture, &["dir/file.txt", "dir2/file.txt"]);
    assert!(std::fs::symlink_metadata(&again).unwrap().is_symlink());
    assert_eq!(
        std::fs::read_to_string(fixture.project.join("dir/other.txt")).unwrap(),
        "patched twice\n"
    );
}

mod lsp {
    //! `lsp_diagnostics` hands the core's reading of a file to a language
    //! server. The sandbox below refuses to start any server and counts the
    //! attempts, so a call that stops before the start is told apart from one
    //! that got as far as starting it.

    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::file_scope::{AuthorizedFileTargets, FileScope};
    use crate::lsp::LspDiagnostics;
    use sandbox::{CommandSpec, Sandbox, SandboxError, WrappedCommand};

    struct NoServer(Arc<AtomicUsize>);

    impl Sandbox for NoServer {
        fn wrap(&self, _: CommandSpec) -> Result<WrappedCommand, SandboxError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(SandboxError::InvalidSpec {
                detail: "no server in this test".into(),
            })
        }
    }

    fn diagnostics_tool() -> (Arc<LspDiagnostics>, Arc<AtomicUsize>) {
        let starts = Arc::new(AtomicUsize::new(0));
        let tool = LspDiagnostics::new(
            Arc::new(NoServer(starts.clone())),
            CommandSpec {
                program: "unused".into(),
                args: vec![],
                cwd: None,
                extra_env: vec![],
            },
            "rust".into(),
        );
        (Arc::new(tool), starts)
    }

    fn executor_with(
        configure: impl FnOnce(&mut ToolExecutor),
    ) -> (ToolExecutor, Arc<AtomicUsize>) {
        let (tool, starts) = diagnostics_tool();
        let mut executor = ToolExecutor::new(Arc::new(EventBus::new(64)));
        executor.register(tool).unwrap();
        configure(&mut executor);
        (executor, starts)
    }

    fn bounded(project: &Path) -> (ToolExecutor, Arc<AtomicUsize>) {
        executor_with(|executor| {
            executor
                .set_file_boundary(&SandboxBoundary::new(project.to_owned()).without_tool_caches());
        })
    }

    /// Replaces `path` by a link when the open reaches it, and says it did.
    fn swap_seen(
        path: PathBuf,
        target: PathBuf,
    ) -> (impl FnMut(&Path) + 'static, Arc<AtomicUsize>) {
        let reached = Arc::new(AtomicUsize::new(0));
        let seen = reached.clone();
        let mut inner = swap_for_link(path.clone(), target);
        (
            move |at: &Path| {
                if at == path {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
                inner(at);
            },
            reached,
        )
    }

    // Given: a file inside the boundary that was approved for the call
    // When: a component of its path is replaced by a link out of the project before the open
    // Then: the open is refused, nothing outside is read and no server is started
    #[tokio::test]
    async fn a_component_swapped_after_the_check_is_not_opened() {
        for target in ["dir", "dir/file.txt", ""] {
            let fixture = fixture();
            let (executor, starts) = bounded(&fixture.project);
            let file = fixture.project.join("dir/file.txt");
            let (swapped, replacement) = match target {
                "" => (fixture.project.clone(), fixture.outside.clone()),
                "dir" => (fixture.project.join("dir"), fixture.outside.join("dir")),
                _ => (file.clone(), fixture.outside.join("dir/file.txt")),
            };
            let (hook, reached) = swap_seen(swapped, replacement);
            let guard = before_open(hook);

            let result = call(&executor, "lsp_diagnostics", json!({"path": file})).await;

            drop(guard);
            assert!(reached.load(Ordering::SeqCst) > 0, "{target}: not reached");
            assert_refused(&result);
            assert_eq!(starts.load(Ordering::SeqCst), 0, "{target}");
        }
    }

    // Given: the same file when nothing changes
    // When: the call runs
    // Then: the file is opened and the call goes on to start the server
    #[tokio::test]
    async fn an_approved_file_is_opened_and_the_server_started() {
        let fixture = fixture();
        let (executor, starts) = bounded(&fixture.project);

        let result = call(
            &executor,
            "lsp_diagnostics",
            json!({"path": fixture.project.join("dir/lib.rs")}),
        )
        .await;

        assert!(failed(&result), "the stub server refuses to start");
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    // Given: a boundary of the project plus one read-only directory
    // When: files outside it, unresolvable paths and non-files are named
    // Then: only the files it covers reach the server; every refusal names no
    //       reviewed retry and starts nothing
    #[tokio::test]
    async fn only_what_the_boundary_covers_reaches_the_server() {
        let fixture = fixture();
        let (executor, starts) = executor_with(|executor| {
            executor.set_file_boundary(
                &SandboxBoundary::new(fixture.project.clone())
                    .read_only(fixture.outside.join("dir"))
                    .without_tool_caches(),
            );
        });
        let elsewhere = tempfile::tempdir().unwrap();
        let hidden = elsewhere.path().canonicalize().unwrap().join("hidden.rs");
        std::fs::write(&hidden, SECRET).unwrap();
        #[cfg(unix)]
        let fifo = {
            let path = fixture.project.join("pipe");
            crate::test_fifo::make(&path);
            path
        };
        let dangling = fixture.project.join("dangling.rs");
        symlink(fixture.project.join("missing.rs"), &dangling).unwrap();

        for refused in [
            hidden,
            PathBuf::from("dir/lib.rs"),
            fixture.project.join("../outside/dir/lib.rs"),
            dangling,
            #[cfg(unix)]
            fifo,
        ] {
            let result = call(&executor, "lsp_diagnostics", json!({"path": refused})).await;
            assert_refused(&result);
            let Err(ToolError::ExecutionDenied { reason, .. }) = &result else {
                panic!("expected a pre-execution boundary denial: {result:?}");
            };
            assert!(
                !reason.contains("sandbox_access") && !reason.contains("apply_patch"),
                "{reason}"
            );
        }
        let directory = call(
            &executor,
            "lsp_diagnostics",
            json!({"path": fixture.project.join("dir")}),
        )
        .await;
        assert_refused(&directory);
        assert_eq!(starts.load(Ordering::SeqCst), 0);

        for allowed in [
            fixture.project.join("dir/lib.rs"),
            fixture.outside.join("dir/lib.rs"),
        ] {
            let before = starts.load(Ordering::SeqCst);
            let result = call(&executor, "lsp_diagnostics", json!({"path": allowed})).await;
            assert!(failed(&result), "the stub server refuses to start");
            assert_eq!(starts.load(Ordering::SeqCst), before + 1);
        }
    }

    // Given: a benchmark executor, where this tool is refused as an unlisted process tool
    // When: a path inside the recorded workspace is named
    // Then: it is still refused and no server is started
    #[tokio::test]
    async fn a_benchmark_workspace_still_refuses_the_tool() {
        let fixture = fixture();
        let (executor, starts) = executor_with(|executor| {
            executor
                .set_workspace_boundary(fixture.project.clone())
                .unwrap();
        });

        let result = call(
            &executor,
            "lsp_diagnostics",
            json!({"path": fixture.project.join("dir/lib.rs")}),
        )
        .await;

        assert!(
            matches!(result, Err(ToolError::ExecutionDenied { .. })),
            "{result:?}"
        );
        assert_eq!(starts.load(Ordering::SeqCst), 0);
    }

    // Given: a call that holds a bounded scope with no approval for its path
    // When: the tool is run directly
    // Then: it is refused as unapproved, never read as "no boundary", and no server starts
    #[tokio::test]
    async fn a_bounded_call_without_an_approval_is_refused() {
        let fixture = fixture();
        let (tool, starts) = diagnostics_tool();
        let regions = sandbox::pinned::ResolvedRegions::resolve(
            &SandboxBoundary::new(fixture.project.clone())
                .without_tool_caches()
                .regions(),
        );
        let ctx = ToolExecutionContext {
            run_id: "run-1".into(),
            file_scope: FileScope::Bounded(AuthorizedFileTargets::new(Vec::new(), regions)),
            ..Default::default()
        };

        let result = tool
            .execute_with_context(&ctx, json!({"path": fixture.project.join("dir/lib.rs")}))
            .await;

        assert!(
            matches!(result, Err(ToolError::ExecutionDenied { .. })),
            "{result:?}"
        );
        assert_eq!(starts.load(Ordering::SeqCst), 0);
    }
}
