//! A name changed after the boundary check must not lead the tool anywhere the
//! check did not judge. Each case changes the filesystem from a hook that runs
//! just before the tool opens one component, so the change lands between the
//! check and that open without any waiting.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use event_bus::EventBus;
use sandbox::{DirectSandbox, SandboxBoundary};
use serde_json::json;

use crate::file_scope::{before_open, before_selection_hook};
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
            rustix::fs::mknodat(
                rustix::fs::CWD,
                &replaced,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::from_raw_mode(0o600),
                0,
            )
            .unwrap();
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
