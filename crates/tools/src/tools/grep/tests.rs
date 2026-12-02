//! A name changed after the boundary check must not lead grep anywhere the
//! check did not judge, and a search that is no longer wanted must stop.
//!
//! Every filesystem change is made from a hook that runs on the very call
//! under test, just before the search opens one name, so no waiting or
//! repetition is involved. Hooks that cross into the blocking thread are handed
//! to the tool explicitly.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use event_bus::EventBus;
use sandbox::{DirectSandbox, SandboxBoundary};
use serde_json::json;
use tokio::sync::oneshot;

use super::Grep;
use crate::file_scope::{AuthorizedFileTargets, FileScope, before_open};
use crate::tool::Tool;
use crate::{ToolError, ToolExecutionContext, ToolExecutor, ToolResult};

const SECRET: &str = "outside-secret-token";

/// Test hook run by the walk before it opens a listed entry.
#[derive(Clone)]
pub(super) struct Probe(pub(super) Arc<dyn Fn(&Path) + Send + Sync>);

impl std::fmt::Debug for Probe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Probe")
    }
}

fn probed(hook: impl Fn(&Path) + Send + Sync + 'static) -> Grep {
    Grep {
        probe: Some(Probe(Arc::new(hook))),
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    project: PathBuf,
    outside: PathBuf,
}

/// `project` and `outside` each hold `dir/{a.txt, sub/b.txt}`; the outside
/// copies say `needle outside-secret-token`.
fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let project = base.join("project");
    let outside = base.join("outside");
    for (root, text) in [
        (&project, "needle inside"),
        (&outside, "needle outside-secret-token"),
    ] {
        std::fs::create_dir_all(root.join("dir/sub")).unwrap();
        std::fs::write(root.join("dir/a.txt"), format!("{text}\n")).unwrap();
        std::fs::write(root.join("dir/sub/b.txt"), format!("{text}\n")).unwrap();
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
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(64)),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(project.to_owned()),
    );
    executor.set_workspace_boundary(project.to_owned()).unwrap();
    executor
}

/// What the executor would hand grep after approving `target` inside `project`.
fn approved(project: &Path, target: &Path) -> FileScope {
    let regions = SandboxBoundary::new(project.to_owned())
        .without_tool_caches()
        .regions();
    let selection = sandbox::pinned::TargetSelection::select(&regions, target).unwrap();
    FileScope::Bounded(AuthorizedFileTargets::new(
        vec![(target.to_owned(), false, selection)],
        sandbox::pinned::ResolvedRegions::default(),
    ))
}

async fn run(
    grep: &Grep,
    scope: FileScope,
    pattern: &str,
    path: &Path,
) -> Result<ToolResult, ToolError> {
    let ctx = ToolExecutionContext {
        run_id: "run-1".into(),
        file_scope: scope,
        ..Default::default()
    };
    grep.execute_with_context(&ctx, json!({"pattern": pattern, "path": path}))
        .await
}

async fn call(executor: &ToolExecutor, args: serde_json::Value) -> Result<ToolResult, ToolError> {
    let ctx = ToolExecutionContext {
        run_id: "run-1".into(),
        ..Default::default()
    };
    executor.execute(&ctx, "grep", "call", args).await
}

fn shown(result: &Result<ToolResult, ToolError>) -> String {
    match result {
        Ok(result) => result.content.clone(),
        Err(error) => format!("{error:?}"),
    }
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

/// The same swap for a hook the walk calls from its own thread.
fn swap_once(path: PathBuf, target: PathBuf) -> impl Fn(&Path) + Send + Sync + 'static {
    let done = std::sync::atomic::AtomicBool::new(false);
    move |reached| {
        if reached == path && !done.swap(true, Ordering::SeqCst) {
            std::fs::rename(&path, path.with_extension("moved")).unwrap();
            symlink(&target, &path).unwrap();
        }
    }
}

// Given: the searched directory, one of its ancestors or a single file swapped for a link after the check / When: grep opens the approved path / Then: it is refused and nothing outside is read.
#[tokio::test]
async fn the_approved_path_swapped_for_a_link_after_the_check_is_refused() {
    for (swapped, searched) in [
        ("dir", "dir/sub"),
        ("dir/sub", "dir/sub"),
        ("dir/a.txt", "dir/a.txt"),
        ("", "dir"),
    ] {
        let fixture = fixture();
        let executor = bounded_executor(&fixture.project);
        let (path, replacement) = if swapped.is_empty() {
            (fixture.project.clone(), fixture.outside.clone())
        } else {
            (fixture.project.join(swapped), fixture.outside.join(swapped))
        };
        let guard = before_open(swap_for_link(path, replacement));

        let result = call(
            &executor,
            json!({"pattern": "needle", "path": fixture.project.join(searched)}),
        )
        .await;

        drop(guard);
        let text = shown(&result);
        assert!(!text.contains(SECRET), "{swapped}: {text}");
        assert!(result.is_err(), "{swapped}: {text}");
    }
}

// Given: a benchmark executor and a directory swapped after the check / When: grep runs / Then: it is refused.
#[tokio::test]
async fn a_benchmark_search_root_swapped_after_the_check_is_refused() {
    let fixture = fixture();
    let executor = benchmark_executor(&fixture.project);
    let guard = before_open(swap_for_link(
        fixture.project.join("dir"),
        fixture.outside.join("dir"),
    ));

    let result = call(
        &executor,
        json!({"pattern": "needle", "path": fixture.project.join("dir")}),
    )
    .await;

    drop(guard);
    let text = shown(&result);
    assert!(result.is_err() && !text.contains(SECRET), "{text}");
}

// Given: a child directory swapped for a link between its listing and its open / When: walking / Then: it is skipped and nothing outside is read.
#[tokio::test]
async fn a_listed_directory_swapped_for_a_link_is_skipped() {
    let fixture = fixture();
    let root = fixture.project.join("dir");
    let grep = probed(swap_once(root.join("sub"), fixture.outside.join("dir/sub")));

    let result = run(&grep, approved(&fixture.project, &root), "needle", &root).await;

    let text = shown(&result);
    assert_eq!(text, format!("{}/a.txt:1:needle inside", root.display()));
}

// Given: a listed file swapped for a link to an outside file / When: walking / Then: it is skipped.
#[tokio::test]
async fn a_listed_file_swapped_for_a_link_is_skipped() {
    let fixture = fixture();
    let root = fixture.project.join("dir");
    let grep = probed(swap_once(
        root.join("a.txt"),
        fixture.outside.join("dir/a.txt"),
    ));

    let result = run(&grep, approved(&fixture.project, &root), "needle", &root).await;

    let text = shown(&result);
    assert_eq!(
        text,
        format!("{}/sub/b.txt:1:needle inside", root.display())
    );
}

// Given: an ignore file swapped for a link to an outside rule file before its directory is read / When: walking / Then: the outside rule is not applied.
#[tokio::test]
async fn an_ignore_file_swapped_for_a_link_is_not_read() {
    let fixture = fixture();
    let root = fixture.project.join("dir");
    std::fs::create_dir(fixture.project.join(".git")).unwrap();
    std::fs::write(root.join("sub/.gitignore"), "nothing\n").unwrap();
    std::fs::write(fixture.outside.join("rules"), "*.txt\n").unwrap();
    let ignore = root.join("sub/.gitignore");
    let rules = fixture.outside.join("rules");
    let directory = root.join("sub");
    let grep = probed(move |reached| {
        if reached == directory {
            std::fs::rename(&ignore, ignore.with_extension("moved")).unwrap();
            symlink(&rules, &ignore).unwrap();
        }
    });

    let result = run(&grep, approved(&fixture.project, &root), "needle", &root).await;

    let text = shown(&result);
    assert_eq!(
        text,
        format!(
            "{0}/a.txt:1:needle inside\n{0}/sub/b.txt:1:needle inside",
            root.display()
        ),
        "an outside rule file was read through a link"
    );
}

// Given: the searched directory renamed and a link put in its place after it was opened / When: walking / Then: the original directory is still what is read.
#[tokio::test]
async fn the_opened_directory_is_searched_even_after_its_name_changes() {
    let fixture = fixture();
    let root = fixture.project.join("dir");
    let outside = fixture.outside.join("dir");
    let first = root.join("a.txt");
    let moved = root.clone();
    let grep = probed(move |reached| {
        if reached == first {
            std::fs::rename(&moved, moved.with_extension("moved")).unwrap();
            symlink(&outside, &moved).unwrap();
        }
    });

    let result = run(&grep, approved(&fixture.project, &root), "needle", &root).await;

    let text = shown(&result);
    assert_eq!(
        text,
        format!(
            "{0}/a.txt:1:needle inside\n{0}/sub/b.txt:1:needle inside",
            root.display()
        )
    );
}

// Given: a bounded call that holds no approval for its path / When: grep runs / Then: it is denied, never read as "no boundary".
#[tokio::test]
async fn a_bounded_call_without_an_approval_is_denied() {
    let fixture = fixture();
    let scope = FileScope::Bounded(AuthorizedFileTargets::new(
        Vec::new(),
        sandbox::pinned::ResolvedRegions::default(),
    ));

    let result = run(
        &Grep::default(),
        scope,
        "needle",
        &fixture.project.join("dir"),
    )
    .await;

    assert!(
        matches!(result, Err(ToolError::ExecutionDenied { .. })),
        "{result:?}"
    );
}

// Given: a FIFO named as the target and one inside a searched directory / When: grep runs / Then: neither is read, and nothing blocks.
#[tokio::test]
async fn a_fifo_is_neither_read_nor_waited_for() {
    let fixture = fixture();
    let fifo = fixture.project.join("dir/pipe");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RWXU,
        0,
    )
    .unwrap();
    let grep = Grep::default();

    let named = run(&grep, FileScope::Unrestricted, "needle", &fifo).await;
    let walked = run(
        &grep,
        FileScope::Unrestricted,
        "needle",
        &fixture.project.join("dir"),
    )
    .await;

    assert!(
        matches!(named, Err(ToolError::NotAFile { .. })),
        "{named:?}"
    );
    let root = fixture.project.join("dir").display().to_string();
    assert_eq!(
        shown(&walked),
        format!("{root}/a.txt:1:needle inside\n{root}/sub/b.txt:1:needle inside")
    );
}

/// A hook that parks the walk at its first call until released, and tells the
/// test when the walk's thread is done with the hook for good.
struct Parked {
    grep: Grep,
    reached: oneshot::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
    finished: oneshot::Receiver<()>,
    calls: Arc<AtomicUsize>,
}

fn parked() -> Parked {
    let (reached_tx, reached) = oneshot::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let (finished_tx, finished) = oneshot::channel::<()>();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let reached_tx = Mutex::new(Some(reached_tx));
    let release_rx = Mutex::new(release_rx);
    let grep = probed(move |_| {
        // Dropped together with the hook, once no walk can call it any more.
        let _finished = &finished_tx;
        if counted.fetch_add(1, Ordering::SeqCst) == 0 {
            if let Some(reached) = reached_tx.lock().unwrap().take() {
                let _ = reached.send(());
            }
            let _ = release_rx.lock().unwrap().recv();
        }
    });
    Parked {
        grep,
        reached,
        release,
        finished,
        calls,
    }
}

// Given: a walk parked inside the blocking thread / When: the grep future is dropped / Then: the walk stops at its next entry instead of finishing the tree.
#[tokio::test]
async fn dropping_the_future_stops_the_blocking_walk() {
    let fixture = fixture();
    let root = fixture.project.join("dir");
    let parked = parked();
    let Parked {
        grep,
        reached,
        release,
        finished,
        calls,
    } = parked;
    let task =
        tokio::spawn(async move { run(&grep, FileScope::Unrestricted, "needle", &root).await });
    reached.await.unwrap();

    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    assert!(
        finished.await.is_err(),
        "the hook is dropped only when the walk ends"
    );

    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// Given: a walk parked past the limit / When: the virtual clock is advanced by 60 seconds / Then: the call fails with Timeout and the walk stops.
#[tokio::test(start_paused = true)]
async fn the_time_limit_ends_the_call_and_stops_the_walk() {
    let fixture = fixture();
    let root = fixture.project.join("dir");
    let Parked {
        grep,
        reached,
        release,
        finished,
        calls,
    } = parked();

    let (result, ()) = tokio::join!(
        run(&grep, FileScope::Unrestricted, "needle", &root),
        async {
            reached.await.unwrap();
            tokio::time::advance(std::time::Duration::from_secs(60)).await;
        }
    );
    drop(grep);

    assert!(
        matches!(result, Err(ToolError::Timeout { timeout_ms: 60_000 })),
        "{result:?}"
    );
    release.send(()).unwrap();
    assert!(finished.await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
