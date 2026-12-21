//! Direct file tools stay inside the sandbox boundary unless one call is
//! reviewed through the shared escalation gate (ADR 0033).

#[cfg(unix)]
use std::os::unix::fs::{symlink as symlink_dir, symlink as symlink_file};
#[cfg(windows)]
use std::os::windows::fs::{symlink_dir, symlink_file};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[path = "../../test-support/src/process_state.rs"]
mod process_state;
#[cfg(windows)]
#[path = "support/windows_shell.rs"]
mod windows_shell;

use event_bus::{EventBus, EventKind};
use sandbox::{DirectSandbox, LivePaths, PathAccess, SandboxBoundary};
use serde_json::json;
use tools::tool::Tool;
use tools::tools::shell_escalation::{EscalationDecision, FileAccessRequest, ShellEscalationGate};
use tools::tools::{Edit, Grep, Read, Write};
use tools::{ToolError, ToolExecutionContext, ToolExecutor};

const SECRET: &str = "outside-secret-token";

fn link_to_existing(target: &Path, link: &Path) {
    if target.is_dir() {
        symlink_dir(target, link).unwrap();
    } else {
        symlink_file(target, link).unwrap();
    }
    assert_eq!(link.canonicalize().unwrap(), target.canonicalize().unwrap());
}

// PathBuf::push on a verbatim drive would remove the component under test.
fn parent_escape(layout: &Layout) -> PathBuf {
    let mut path = layout.project.as_os_str().to_owned();
    path.push(std::path::MAIN_SEPARATOR_STR);
    path.push("..");
    path.push(std::path::MAIN_SEPARATOR_STR);
    path.push(layout.outside.file_name().unwrap());
    path.push(std::path::MAIN_SEPARATOR_STR);
    path.push("secret.txt");
    let path = PathBuf::from(path);
    assert!(
        path.components()
            .any(|part| part == std::path::Component::ParentDir)
    );
    path
}

fn context() -> ToolExecutionContext {
    ToolExecutionContext {
        run_id: "run-1".into(),
        thread_id: None,
        call_id: None,
        ..Default::default()
    }
}

struct Layout {
    _dirs: Vec<tempfile::TempDir>,
    project: PathBuf,
    scratch: PathBuf,
    cargo: PathBuf,
    readonly: PathBuf,
    outside: PathBuf,
}

fn layout() -> Layout {
    // A socket inside the project directory is the point of some tests (the file
    // boundary must refuse it), so the project directory itself is a short directory.
    let dirs = std::iter::once(test_socket_dir::SocketDir::new().into_tempdir())
        .chain((1..5).map(|_| tempfile::tempdir().unwrap()))
        .collect::<Vec<_>>();
    let path = |index: usize| dirs[index].path().canonicalize().unwrap();
    let layout = Layout {
        project: path(0),
        scratch: path(1),
        cargo: path(2),
        readonly: path(3),
        outside: path(4),
        _dirs: dirs,
    };
    std::fs::write(layout.project.join("inside.txt"), "project file").unwrap();
    std::fs::write(layout.scratch.join("tmp.txt"), "scratch file").unwrap();
    let crate_src = layout.cargo.join("registry/src/index/dep-1.0.0");
    std::fs::create_dir_all(&crate_src).unwrap();
    std::fs::write(crate_src.join("lib.rs"), "dependency source").unwrap();
    std::fs::write(layout.cargo.join("credentials.toml"), SECRET).unwrap();
    std::fs::write(layout.readonly.join("shared.txt"), "read-only file").unwrap();
    std::fs::write(layout.outside.join("secret.txt"), SECRET).unwrap();
    layout
}

fn executor(layout: &Layout) -> (Arc<ToolExecutor>, Arc<EventBus>) {
    let bus = Arc::new(EventBus::new(256));
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::clone(&bus),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(layout.project.clone()),
    );
    let boundary = SandboxBoundary::new(layout.project.clone())
        .cargo_cache(&layout.cargo)
        .read_only(&layout.readonly)
        .with_scratch(&layout.scratch);
    executor.set_file_boundary(&boundary);
    (Arc::new(executor), bus)
}

#[derive(Default)]
struct RecordingGate {
    approve: bool,
    shell_reviews: AtomicUsize,
    requests: Mutex<Vec<FileAccessRequest>>,
}

#[async_trait::async_trait]
impl ShellEscalationGate for RecordingGate {
    async fn decide(&self, _: &ToolExecutionContext, _: &str, _: &str) -> EscalationDecision {
        self.shell_reviews.fetch_add(1, Ordering::Relaxed);
        EscalationDecision::Deny {
            reason: "shell is not under test".into(),
        }
    }

    async fn decide_file_access(
        &self,
        _: &ToolExecutionContext,
        request: &FileAccessRequest,
    ) -> EscalationDecision {
        self.requests.lock().unwrap().push(request.clone());
        if self.approve {
            EscalationDecision::Approve
        } else {
            EscalationDecision::Deny {
                reason: "reviewer declined".into(),
            }
        }
    }
}

fn with_gate(executor: &ToolExecutor, approve: bool) -> Arc<RecordingGate> {
    let gate = Arc::new(RecordingGate {
        approve,
        ..RecordingGate::default()
    });
    executor.set_shell_escalation(gate.clone(), Arc::new(DirectSandbox::new_unchecked()));
    gate
}

fn denial(result: Result<tools::ToolResult, ToolError>) -> String {
    match result {
        Err(ToolError::ExecutionDenied { reason, .. }) => reason,
        other => panic!("expected a denial, got {other:?}"),
    }
}

async fn read(executor: &ToolExecutor, path: &Path) -> Result<tools::ToolResult, ToolError> {
    executor
        .execute(&context(), "read", "read", json!({"path": path}))
        .await
}

#[tokio::test]
async fn boundary_paths_are_usable_without_escalation() {
    // Given: a project, a thread scratch, a Cargo registry source and a read-only region.
    let layout = layout();
    let (executor, _) = executor(&layout);

    // When / Then: reads inside every region succeed without a gate.
    for (path, text) in [
        (layout.project.join("inside.txt"), "project file"),
        (PathBuf::from("inside.txt"), "project file"),
        (layout.scratch.join("tmp.txt"), "scratch file"),
        (
            layout.cargo.join("registry/src/index/dep-1.0.0/lib.rs"),
            "dependency source",
        ),
        (layout.readonly.join("shared.txt"), "read-only file"),
    ] {
        let result = read(&executor, &path).await.unwrap();
        assert!(result.content.contains(text), "{}", path.display());
    }
    let grep = executor
        .execute(
            &context(),
            "grep",
            "grep",
            json!({"pattern":"dependency", "path": layout.cargo.join("registry/src")}),
        )
        .await
        .unwrap();
    assert!(grep.content.contains("dependency source"));

    // Then: writes are accepted in the project and the scratch, including new files.
    for path in [
        layout.project.join("new.txt"),
        layout.scratch.join("new.txt"),
    ] {
        executor
            .execute(
                &context(),
                "write",
                "write",
                json!({"path": path, "content":"written"}),
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "written");
    }
}

#[tokio::test]
async fn outside_and_read_only_targets_are_denied_with_both_remedies_and_no_content() {
    // Given: an executor with a boundary and a subscriber recording every event.
    let layout = layout();
    let (executor, bus) = executor(&layout);
    let mut events = bus.subscribe();
    let secret = layout.outside.join("secret.txt");

    // When: reading outside, reading Cargo credentials, and writing a read-only region.
    let outside = denial(read(&executor, &secret).await);
    let credentials = denial(read(&executor, &layout.cargo.join("credentials.toml")).await);
    let read_only = denial(
        executor
            .execute(
                &context(),
                "write",
                "write",
                json!({"path": layout.readonly.join("shared.txt"), "content":"changed"}),
            )
            .await,
    );
    let edit = denial(
        executor
            .execute(
                &context(),
                "edit",
                "edit",
                json!({"path": layout.cargo.join("registry/src/index/dep-1.0.0/lib.rs"), "old_string":"dependency", "new_string":"patched"}),
            )
            .await,
    );

    // Then: every denial names both ways forward, and no outside content leaks.
    for reason in [&outside, &credentials, &read_only, &edit] {
        assert!(
            reason.contains("sandbox_access: \"unsandboxed\""),
            "{reason}"
        );
        assert!(reason.contains("justification"), "{reason}");
        assert!(reason.contains("allowed directory"), "{reason}");
    }
    assert!(outside.contains("outside the sandbox boundary"));
    #[cfg(windows)]
    assert!(outside.contains("scratch directory for file tools") && !outside.contains("$TMPDIR"));
    assert!(read_only.contains("read-only"));
    assert_eq!(
        std::fs::read_to_string(layout.readonly.join("shared.txt")).unwrap(),
        "read-only file"
    );
    for event in events.drain_pending_snapshot() {
        if let EventKind::Tool(event) = event.kind {
            assert!(!serde_json::to_string(&event).unwrap().contains(SECRET));
        }
    }
}

#[tokio::test]
async fn parent_components_links_and_special_files_cannot_leave_the_boundary() {
    // Given: links between the project and an outside directory.
    let layout = layout();
    let (executor, _) = executor(&layout);
    symlink_dir(&layout.outside, layout.project.join("escape")).unwrap();
    symlink_file(
        layout.outside.join("missing.txt"),
        layout.project.join("dangling"),
    )
    .unwrap();
    symlink_dir(&layout.project, layout.outside.join("into-project")).unwrap();
    #[cfg(unix)]
    let socket = layout.project.join("agent.sock");
    #[cfg(unix)]
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

    // When / Then: `..`, a link out of the project and a dangling link are outside.
    let parent = parent_escape(&layout);
    for path in [
        parent.clone(),
        layout.project.join("escape/secret.txt"),
        PathBuf::from("escape/secret.txt"),
    ] {
        let reason = denial(read(&executor, &path).await);
        assert!(reason.contains("outside the sandbox boundary"), "{reason}");
    }
    for path in [
        layout.project.join("escape/new.txt"),
        layout.project.join("dangling"),
    ] {
        denial(
            executor
                .execute(
                    &context(),
                    "write",
                    "write",
                    json!({"path": path, "content":"x"}),
                )
                .await,
        );
        assert!(!layout.outside.join("new.txt").exists());
        assert!(!layout.outside.join("missing.txt").exists());
    }

    // Then: a link placed outside that resolves into the project is judged by its target.
    let through = read(&executor, &layout.outside.join("into-project/inside.txt"))
        .await
        .unwrap();
    assert!(through.content.contains("project file"));

    // Then: Unix sockets are refused even inside the project.
    #[cfg(unix)]
    {
        let reason = denial(read(&executor, &socket).await);
        assert!(
            reason.contains("not a regular file or directory"),
            "{reason}"
        );
    }
}

#[tokio::test]
async fn grep_does_not_follow_links_out_of_the_boundary() {
    // Given: a project directory containing links to an outside file and directory.
    let layout = layout();
    let (executor, _) = executor(&layout);
    symlink_file(
        layout.outside.join("secret.txt"),
        layout.project.join("link.txt"),
    )
    .unwrap();
    symlink_dir(&layout.outside, layout.project.join("linked-dir")).unwrap();
    assert_eq!(
        layout.project.join("linked-dir").canonicalize().unwrap(),
        layout.outside
    );

    // When: searching the project for the outside content.
    let result = executor
        .execute(
            &context(),
            "grep",
            "grep",
            json!({"pattern": SECRET, "path": layout.project}),
        )
        .await
        .unwrap();

    // Then: no outside content is returned.
    assert!(!result.content.contains(SECRET), "{}", result.content);
}

#[tokio::test]
async fn unsandboxed_access_requires_justification_and_a_gate_approval_per_call() {
    // Given: an outside file and a boundary-only executor.
    let layout = layout();
    let (executor, _) = executor(&layout);
    let secret = layout.outside.join("secret.txt");
    let args = |justification: &str| json!({"path": secret, "sandbox_access":"unsandboxed", "justification": justification});

    // When / Then: an empty justification and a missing gate are refused before review.
    let empty = denial(executor.execute(&context(), "read", "r", args("  ")).await);
    assert!(empty.contains("justification is required"), "{empty}");
    let missing = denial(
        executor
            .execute(&context(), "read", "r", args("need it"))
            .await,
    );
    assert!(missing.contains("no escalation gate"), "{missing}");

    // When: the gate declines.
    let declining = with_gate(&executor, false);
    let declined = denial(
        executor
            .execute(&context(), "read", "r", args("need it"))
            .await,
    );

    // Then: the reviewer's reason is returned, with no file content.
    assert!(declined.contains("reviewer declined"), "{declined}");
    assert!(!declined.contains(SECRET));
    assert_eq!(declining.requests.lock().unwrap().len(), 1);

    // When: the gate approves two calls.
    let approving = with_gate(&executor, true);
    for _ in 0..2 {
        let result = executor
            .execute(&context(), "read", "r", args("user asked for it"))
            .await
            .unwrap();
        assert!(result.content.contains(SECRET));
    }

    // Then: each call was reviewed on its own, with the canonical path and reason.
    let requests = approving.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].tool, "read");
    assert_eq!(requests[0].paths, std::slice::from_ref(&secret));
    assert!(!requests[0].write);
    assert_eq!(requests[0].justification, "user asked for it");
    assert_eq!(requests[0].change, None);
}

#[tokio::test]
async fn a_reviewed_read_carries_the_range_the_read_applies() {
    // Given: an outside 400-line file, outside images and an approving gate.
    let layout = layout();
    let (executor, _) = executor(&layout);
    let lines = layout.outside.join("lines.txt");
    std::fs::write(
        &lines,
        (1..=400).map(|n| format!("line-{n}\n")).collect::<String>(),
    )
    .unwrap();
    let gate = with_gate(&executor, true);
    let call = |path: &Path, extra: serde_json::Value| {
        let mut args =
            json!({"path": path, "sandbox_access":"unsandboxed", "justification": "user asked"});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        args
    };

    // When: reading with an explicit window, with none, above the line cap,
    // and from within a line.
    let mut contents = Vec::new();
    for extra in [
        json!({"offset": 5, "limit": 12}),
        json!({}),
        json!({"limit": 100_000}),
        json!({"offset": 7, "limit": 2, "byte_offset": 5}),
    ] {
        let result = executor
            .execute(&context(), "read", "r", call(&lines, extra))
            .await
            .unwrap();
        contents.push(result.content);
    }

    // Then: the request holds the window the read resolves, defaults and cap
    // included, and that window is what the read returned.
    let range = |offset, limit, byte_offset| {
        Some(tools::tools::read::ReadRange {
            offset,
            limit,
            byte_offset,
        })
    };
    let ranges: Vec<_> = gate
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.read_range)
        .collect();
    assert_eq!(
        ranges,
        [
            range(5, 12, 0),
            range(1, 300, 0),
            range(1, 300, 0),
            range(7, 2, 5)
        ]
    );
    assert!(
        gate.requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.search.is_none())
    );
    let returned = |content: &str| content.lines().filter(|l| l.starts_with("line-")).count();
    assert!(contents[0].contains("line-5\n") && contents[0].contains("line-16"));
    assert!(!contents[0].contains("line-4\n") && !contents[0].contains("line-17"));
    assert_eq!(returned(&contents[0]), 12);
    assert!(contents[1].contains("line-300") && !contents[1].contains("line-301"));
    assert_eq!(returned(&contents[1]), 300);
    assert_eq!(returned(&contents[2]), 300);
    // "line-" of line 7 is skipped: the rest of it, then line 8.
    assert!(contents[3].contains("7\nline-8\n") && !contents[3].contains("line-7"));
    assert!(!contents[3].contains("line-9"));
    gate.requests.lock().unwrap().clear();

    // When: reading images, which the read returns whole whatever the range.
    for name in ["pic.png", "PIC.JPG"] {
        let image = layout.outside.join(name);
        std::fs::write(&image, b"not decoded: the review happens before the read").unwrap();
        // The bytes are no valid image, so the read may fail; the request is
        // recorded before it runs.
        let _ = executor
            .execute(
                &context(),
                "read",
                "r",
                call(&image, json!({"offset": 5, "limit": 12})),
            )
            .await;
    }

    // Then: no range is claimed for them.
    let requests = gate.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| request.read_range.is_none()));
}

#[tokio::test]
async fn a_reviewed_search_carries_what_it_looks_for() {
    // Given: an outside directory with a Rust file and an approving gate.
    let layout = layout();
    let (executor, _) = executor(&layout);
    let source = layout.outside.join("lib.rs");
    std::fs::write(&source, "pub fn find_me() {}\n").unwrap();
    let gate = with_gate(&executor, true);
    let reviewed = |mut args: serde_json::Value| {
        args["sandbox_access"] = json!("unsandboxed");
        args["justification"] = json!("user asked");
        args
    };
    let long = "a".repeat(5000);

    // When: grep and code_symbols search outside, with and without a name.
    for (tool, args) in [
        (
            "grep",
            json!({"pattern": "token|key", "path": layout.outside}),
        ),
        ("grep", json!({"pattern": long, "path": layout.outside})),
        ("code_symbols", json!({"path": source, "name": "find_me"})),
        ("code_symbols", json!({"path": source})),
    ] {
        executor
            .execute(&context(), tool, "s", reviewed(args))
            .await
            .unwrap();
    }

    // Then: each request names the searched path and what the call looks for,
    // a long pattern bounded and a missing name shown as such.
    let requests = gate.requests.lock().unwrap();
    let searched: Vec<_> = requests
        .iter()
        .map(|request| {
            (
                request.tool.as_str(),
                request.paths.clone(),
                request.search.clone(),
            )
        })
        .collect();
    let outside = vec![layout.outside.clone()];
    let file = vec![source.clone()];
    let bounded = format!("{}…[1000 more bytes]", "a".repeat(4000));
    assert_eq!(
        searched,
        [
            (
                "grep",
                outside.clone(),
                Some(json!({"pattern": "token|key"}))
            ),
            ("grep", outside, Some(json!({"pattern": bounded}))),
            (
                "code_symbols",
                file.clone(),
                Some(json!({"name": "find_me"}))
            ),
            ("code_symbols", file, Some(json!({"name": null}))),
        ]
    );
    assert!(requests.iter().all(|request| request.read_range.is_none()));
}

#[tokio::test]
async fn unsandboxed_access_inside_the_boundary_runs_without_review() {
    // Given: a declining gate, and a read-only allowed directory next to the project.
    let layout = layout();
    let (executor, _) = executor(&layout);
    let allowed = LivePaths::default();
    allowed.set(vec![layout.outside.clone()]);
    executor.set_file_boundary(
        &SandboxBoundary::new(layout.project.clone())
            .read_only(&layout.readonly)
            .with_scratch(&layout.scratch)
            .with_allowed(allowed, PathAccess::ReadOnly),
    );
    let gate = with_gate(&executor, false);
    let unsandboxed = |mut args: serde_json::Value| {
        args["sandbox_access"] = json!("unsandboxed");
        args["justification"] = json!("review the allowed directory");
        args
    };

    // When: reads in the project, a read-only region and the allowed directory,
    // and a write in the project, all ask for unsandboxed access.
    for path in [
        layout.project.join("inside.txt"),
        layout.readonly.join("shared.txt"),
        layout.outside.join("secret.txt"),
    ] {
        executor
            .execute(&context(), "read", "r", unsandboxed(json!({"path": path})))
            .await
            .unwrap();
    }
    executor
        .execute(
            &context(),
            "grep",
            "g",
            unsandboxed(json!({"pattern": SECRET, "path": layout.outside})),
        )
        .await
        .unwrap();
    executor
        .execute(
            &context(),
            "write",
            "w",
            unsandboxed(json!({"path": layout.project.join("new.txt"), "content":"written"})),
        )
        .await
        .unwrap();

    // Then: every call ran as if isolated, and the reviewer was never consulted.
    assert_eq!(
        std::fs::read_to_string(layout.project.join("new.txt")).unwrap(),
        "written"
    );
    assert!(gate.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn escalation_review_sees_only_the_one_normalized_path() {
    // Given: an approving gate.
    let layout = layout();
    let (executor, _) = executor(&layout);
    let gate = with_gate(&executor, true);
    let secret = layout.outside.join("secret.txt");

    // When: an outside read repeats its path under an alias and leaves another one empty.
    executor
        .execute(
            &context(),
            "read",
            "r",
            json!({"path": secret, "file": secret, "target": "",
                "sandbox_access":"unsandboxed", "justification":"user asked for it"}),
        )
        .await
        .unwrap();

    // Then: the reviewer is asked about that single path.
    let requests = gate.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].paths, std::slice::from_ref(&secret));
}

#[tokio::test]
async fn read_with_conflicting_aliases_is_rejected_before_boundary_and_review() {
    // Given: an approving gate and a read whose alias names an outside path
    // while `path` names a project file, or the other way around.
    let layout = layout();
    let (executor, _) = executor(&layout);
    let gate = with_gate(&executor, true);
    let secret = layout.outside.join("secret.txt");
    let inside = layout.project.join("inside.txt");

    for args in [
        json!({"path": inside, "file": layout.outside}),
        json!({"path": secret, "file": layout.project, "target": layout.scratch.join("tmp.txt")}),
        json!({"path": inside, "file_path": secret}),
    ] {
        // When: the call is made with and without a reviewed escalation.
        for escalation in [
            json!({}),
            json!({"sandbox_access":"unsandboxed", "justification":"user asked"}),
        ] {
            let mut args = args.clone();
            args.as_object_mut()
                .unwrap()
                .extend(escalation.as_object().unwrap().clone());
            let error = executor
                .execute(&context(), "read", "r", args)
                .await
                .unwrap_err();

            // Then: a clear argument error, not a boundary denial or a review.
            let ToolError::InvalidArgs { detail } = error else {
                panic!("expected InvalidArgs, got {error:?}");
            };
            assert!(detail.contains("path 引数 1 つ"), "{detail}");
        }
    }
    assert!(gate.requests.lock().unwrap().is_empty());
}

#[test]
fn file_tool_access_description_counts_allowed_directories_inside_the_boundary() {
    // Given: the standard file tools.
    let tools: [Box<dyn Tool>; 4] = [
        Box::new(Read),
        Box::new(Grep::default()),
        Box::new(Write::default()),
        Box::new(Edit::default()),
    ];

    // When / Then: each sandbox_access description says allowed directories are inside.
    for tool in tools {
        let schema = tool.schema();
        let description = schema["properties"]["sandbox_access"]["description"]
            .as_str()
            .unwrap();
        assert!(
            description.contains("allowed directories"),
            "{}: {description}",
            tool.name()
        );
        #[cfg(windows)]
        {
            assert!(description.contains("absolute scratch path"));
            assert!(description.contains("%EVORCH_SCRATCH%"));
            assert!(!description.contains("$TMPDIR") && !description.contains("Nix store"));
        }
    }
}

#[tokio::test]
async fn write_escalation_shows_bounded_change_to_the_reviewer() {
    // Given: an approving gate and a large write through a link to an outside directory.
    let layout = layout();
    let (executor, _) = executor(&layout);
    let gate = with_gate(&executor, true);
    symlink_dir(&layout.outside, layout.project.join("escape")).unwrap();
    let content = "x".repeat(10_000);

    // When: writing and editing outside the boundary with escalation.
    executor
        .execute(
            &context(),
            "write",
            "w",
            json!({"path": layout.project.join("escape/notes.txt"), "content": content, "sandbox_access":"unsandboxed", "justification":"user asked"}),
        )
        .await
        .unwrap();
    executor
        .execute(
            &context(),
            "edit",
            "e",
            json!({"path": layout.outside.join("notes.txt"), "old_string":"xx", "new_string":"yy", "replace_all": true, "sandbox_access":"unsandboxed", "justification":"user asked"}),
        )
        .await
        .unwrap();
    std::fs::write(layout.outside.join("list.txt"), "first\nsecond\n").unwrap();
    executor
        .execute(
            &context(),
            "edit",
            "m",
            json!({"path": layout.outside.join("list.txt"), "edits": [
                {"old_string":"first", "new_string":"1"},
                {"old_string":"second", "new_string":"2"},
            ], "sandbox_access":"unsandboxed", "justification":"user asked"}),
        )
        .await
        .unwrap();

    // Then: the reviewer saw the resolved target and a bounded preview.
    let requests = gate.requests.lock().unwrap();
    assert_eq!(requests[0].paths, [layout.outside.join("notes.txt")]);
    assert!(requests[0].write);
    let change = requests[0].change.as_deref().unwrap();
    assert!(
        change.len() < 4100 && change.contains("more bytes"),
        "{change}"
    );
    let edit = requests[1].change.as_deref().unwrap();
    assert!(
        edit.contains("old_string:\nxx")
            && edit.contains("new_string:\nyy")
            && edit.contains("replace_all: true"),
        "{edit}"
    );
    assert_eq!(
        std::fs::read_to_string(layout.outside.join("notes.txt")).unwrap(),
        "y".repeat(10_000)
    );
    let edits = requests[2].change.as_deref().unwrap();
    assert!(
        edits.contains("edits[0].old_string:\nfirst\nedits[0].new_string:\n1")
            && edits.contains("edits[1].old_string:\nsecond\nedits[1].new_string:\n2"),
        "{edits}"
    );
    assert_eq!(
        std::fs::read_to_string(layout.outside.join("list.txt")).unwrap(),
        "1\n2\n"
    );
}

#[tokio::test]
async fn edit_escalation_shows_every_edit_and_its_scope_however_long_the_texts() {
    // Given: a declining gate and edits whose texts exceed the preview budget.
    let layout = layout();
    let (executor, _) = executor(&layout);
    let gate = with_gate(&executor, false);
    let long = |fill: &str| fill.repeat(10_000);
    let many: Vec<_> = (0..200)
        .map(|index| {
            json!({"old_string": format!("old {index} {}", "o".repeat(100)),
                "new_string": format!("new {index} {}", "n".repeat(100)),
                "replace_all": index % 3 == 2})
        })
        .collect();

    // When: each call asks to edit a file outside the boundary.
    for edit in [
        json!({"old_string": long("x"), "new_string": long("x"), "replace_all": true}),
        json!({"edits": [
            {"old_string": long("x"), "new_string": long("x")},
            {"old_string": long("y"), "new_string": long("z"), "replace_all": true},
        ]}),
        json!({"edits": many}),
    ] {
        let mut args = edit;
        args["path"] = json!(layout.outside.join("notes.txt"));
        args["sandbox_access"] = json!("unsandboxed");
        args["justification"] = json!("user asked");
        denial(executor.execute(&context(), "edit", "e", args).await);
    }

    // Then: the texts are cut, but no edit, index or replace_all scope is.
    let requests = gate.requests.lock().unwrap();
    let change = |index: usize| requests[index].change.as_deref().unwrap();
    let single = change(0);
    assert!(
        single.starts_with("replace_all: true\nold_string:\nxxx")
            && single.contains("more bytes]\nnew_string:\nxxx")
            && single.len() < 4_200,
        "{single}"
    );
    let two = change(1);
    assert!(
        two.starts_with("edits: 2\nedits[0].replace_all: false\nedits[0].old_string:\nxxx")
            && two.contains("more bytes]\nedits[1].replace_all: true\nedits[1].old_string:\nyyy")
            && two.contains("more bytes]\nedits[1].new_string:\nzzz")
            && two.ends_with("more bytes]")
            && two.len() < 4_300,
        "{two}"
    );
    let many = change(2);
    assert!(many.starts_with("edits: 200\n"), "{many}");
    for index in 0..200 {
        let scope = format!(
            "edits[{index}].replace_all: {}\nedits[{index}].old_string:\nold {index}",
            index % 3 == 2
        );
        assert!(many.contains(&scope), "{scope} missing from {many}");
        assert!(
            many.contains(&format!("\nedits[{index}].new_string:\nnew {index}")),
            "{many}"
        );
    }
}

#[tokio::test]
async fn benchmark_workspace_never_escalates() {
    // Given: a benchmark executor with an approving gate.
    let layout = layout();
    let (executor, _) = executor(&layout);
    executor
        .set_workspace_boundary(layout.project.clone())
        .unwrap();
    let gate = with_gate(&executor, true);

    // When: a file tool asks to leave the recorded workspace.
    let reason = denial(
        executor
            .execute(
                &context(),
                "read",
                "r",
                json!({"path": layout.project.join("inside.txt"), "sandbox_access":"unsandboxed", "justification":"x"}),
            )
            .await,
    );

    // Then: it is refused without consulting the gate.
    assert!(reason.contains("benchmark"), "{reason}");
    assert!(gate.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn allowed_directories_apply_to_the_same_executor_as_they_change() {
    // Given: one executor per access whose boundary follows a shared, initially empty list.
    let layout = layout();
    let allowed = LivePaths::default();
    let executors = [PathAccess::ReadWrite, PathAccess::ReadOnly].map(|access| {
        let executor = ToolExecutor::with_standard_tools_in(
            Arc::new(EventBus::new(16)),
            Arc::new(DirectSandbox::new_unchecked()),
            Some(layout.project.clone()),
        );
        executor.set_file_boundary(
            &SandboxBoundary::new(layout.project.clone()).with_allowed(allowed.clone(), access),
        );
        executor
    });
    let [writer, reader] = &executors;
    let secret = layout.outside.join("secret.txt");
    let notes = layout.outside.join("notes.txt");
    let write = async |executor: &ToolExecutor, content: &str| {
        executor
            .execute(
                &context(),
                "write",
                "w",
                json!({"path": notes, "content": content}),
            )
            .await
    };
    assert!(denial(read(writer, &secret).await).contains("outside the sandbox boundary"));

    // When: the directory is declared after the executors were configured.
    allowed.set(vec![layout.outside.clone()]);

    // Then: both read it, only the writing role may change it.
    for executor in [writer, reader] {
        assert!(
            read(executor, &secret)
                .await
                .unwrap()
                .content
                .contains(SECRET)
        );
    }
    write(writer, "from writer").await.unwrap();
    assert!(denial(write(reader, "from reader").await).contains("read-only"));
    assert_eq!(
        std::fs::read_to_string(layout.outside.join("notes.txt")).unwrap(),
        "from writer"
    );

    // When / Then: once the declaration is withdrawn, the next call is outside again.
    allowed.set(Vec::new());
    for executor in [writer, reader] {
        assert!(denial(read(executor, &secret).await).contains("outside the sandbox boundary"));
    }
}

#[tokio::test]
async fn explicit_home_cache_permissions_follow_live_declarations_and_runtime_ro() {
    // A child process gives this test a fixture HOME without mutating the
    // process-global environment of parallel tests or exposing the real HOME.
    if std::env::var_os("EVORCH_FILE_HOME_FIXTURE").is_none() {
        let home = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "explicit_home_cache_permissions_follow_live_declarations_and_runtime_ro",
            ])
            .env("HOME", home.path())
            .env("EVORCH_FILE_HOME_FIXTURE", home.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    // Live declarations use canonical host paths, including the verbatim
    // drive spelling that canonical_home captures on Windows.
    let home = PathBuf::from(std::env::var_os("EVORCH_FILE_HOME_FIXTURE").unwrap())
        .canonicalize()
        .unwrap();
    let layout = layout();
    let (executor, _) = executor(&layout);
    let cargo = home.join(".cargo");
    let deep = cargo.join("registry/src/index/dep");
    let locked = deep.join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    let live = LivePaths::new(vec![cargo.clone()]);
    let boundary = SandboxBoundary::new(layout.project.clone())
        .without_tool_caches()
        .cargo_cache(&cargo)
        .with_allowed(live.clone(), PathAccess::ReadWrite)
        .read_only(&locked);
    executor.set_file_boundary(&boundary);
    let executor = &executor;
    let write = |path: PathBuf| async move {
        executor
            .execute(
                &context(),
                "write",
                "cache-write",
                json!({"path":path,"content":"sentinel"}),
            )
            .await
    };
    write(deep.join("broad.txt")).await.unwrap();
    denial(write(locked.join("denied.txt")).await);
    live.set(vec![deep.clone()]);
    write(deep.join("narrow.txt")).await.unwrap();
    denial(write(cargo.join("registry/src/sibling.txt")).await);
    denial(write(locked.join("still-denied.txt")).await);
    live.set(vec![]);
    denial(write(deep.join("revoked.txt")).await);
    assert_eq!(
        std::fs::read_to_string(deep.join("narrow.txt")).unwrap(),
        "sentinel"
    );
    assert!(!locked.join("denied.txt").exists());
    assert_eq!(
        boundary.access(Path::new("/tmp/home/.cargo/registry/src/index/dep/file")),
        None
    );
}

/// A page whose outline names one file input, `e5`, and that records the
/// files Chromium would be given.
#[derive(Default)]
struct UploadPage {
    files: Mutex<Vec<serde_json::Value>>,
}

#[async_trait::async_trait]
impl browser::agent::CdpTarget for UploadPage {
    async fn call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, browser::agent::AgentError> {
        if method == "DOM.setFileInputFiles" {
            self.files.lock().unwrap().push(params["files"].clone());
        }
        Ok(match method {
            "Accessibility.getFullAXTree" => json!({"nodes": [{
                "nodeId": "1", "role": {"value": "button"}, "name": {"value": "Choose file"},
                "backendDOMNodeId": 5
            }]}),
            "DOM.describeNode" => {
                json!({"node": {"nodeName": "INPUT", "localName": "input", "attributes": ["type", "file"]}})
            }
            _ => json!({}),
        })
    }

    async fn navigate(&self, _url: &str) -> Result<(), browser::agent::AgentError> {
        Ok(())
    }
}

struct OnePage(Arc<browser::agent::PageAgent>);

#[async_trait::async_trait]
impl browser::agent::PageProvider for OnePage {
    async fn page(
        &self,
        _key: &str,
    ) -> Result<Arc<browser::agent::PageAgent>, browser::agent::AgentError> {
        Ok(Arc::clone(&self.0))
    }

    async fn open_page(&self, _key: &str) -> Option<Arc<browser::agent::PageAgent>> {
        Some(Arc::clone(&self.0))
    }

    async fn close(&self, _key: &str) -> bool {
        false
    }

    fn release(&self, _key: &str) {}
}

async fn upload(executor: &ToolExecutor, path: PathBuf) -> Result<tools::ToolResult, ToolError> {
    executor
        .execute(
            &context(),
            "browser_upload_file",
            "upload",
            json!({"ref": "e5", "paths": [path]}),
        )
        .await
}

#[tokio::test]
async fn browser_uploads_take_only_files_the_run_sandbox_may_read() {
    // Given: a run boundary, a link inside it that points outside, and a
    // browser page with a file input.
    let layout = layout();
    symlink_file(
        layout.outside.join("secret.txt"),
        layout.project.join("escape.txt"),
    )
    .unwrap();
    let page = Arc::new(UploadPage::default());
    let owner = browser::agent::UploadOwner::default();
    let agent = Arc::new(browser::agent::PageAgent::with_upload_owner(
        page.clone(),
        &owner,
    ));
    agent.snapshot().await.unwrap();
    #[cfg(windows)]
    {
        let browser =
            tools::tools::browser_tools(Arc::new(OnePage(Arc::clone(&agent))), Default::default());
        let upload = browser
            .iter()
            .find(|tool| tool.name() == "browser_upload_file")
            .unwrap();
        assert!(
            upload
                .description()
                .contains("scratch directory for file tools")
        );
        assert!(!upload.description().contains("$TMPDIR"));
    }
    let browsing = |bounded: bool| {
        let executor = ToolExecutor::with_standard_tools_in(
            Arc::new(EventBus::new(64)),
            Arc::new(DirectSandbox::new_unchecked()),
            Some(layout.project.clone()),
        )
        .with_policy(
            sandbox::ApprovalPolicy::standard(sandbox::ApprovalMode::OnRequest)
                .with_override("browser_upload_file", sandbox::PolicyDecision::AutoAllow),
        )
        .with_browser_provider(Arc::new(OnePage(Arc::clone(&agent))), Default::default());
        if bounded {
            executor.set_file_boundary(
                &SandboxBoundary::new(layout.project.clone())
                    .cargo_cache(&layout.cargo)
                    .read_only(&layout.readonly)
                    .with_scratch(&layout.scratch),
            );
        }
        executor
    };
    let bounded = browsing(true);

    // When: the agent uploads files inside, outside and through the link,
    // and once from an executor without a boundary.
    let inside = upload(&bounded, layout.project.join("inside.txt"))
        .await
        .unwrap();
    let read_only = upload(&bounded, layout.readonly.join("shared.txt"))
        .await
        .unwrap();
    let scratch = upload(&bounded, layout.scratch.join("tmp.txt"))
        .await
        .unwrap();
    let outside = denial(upload(&bounded, layout.outside.join("secret.txt")).await);
    let linked = denial(upload(&bounded, layout.project.join("escape.txt")).await);
    let cargo_secret = denial(upload(&bounded, layout.cargo.join("credentials.toml")).await);
    let unbounded = denial(upload(&browsing(false), layout.project.join("inside.txt")).await);

    // Then: only readable files reached the page, checked after resolving links.
    assert!(!inside.is_error, "{}", inside.content);
    assert!(!read_only.is_error, "{}", read_only.content);
    assert!(!scratch.is_error, "{}", scratch.content);
    for reason in [&outside, &linked, &cargo_secret] {
        assert!(reason.contains("cannot be uploaded"), "{reason}");
        #[cfg(windows)]
        assert!(!reason.contains("$TMPDIR"), "{reason}");
    }
    assert!(
        linked.contains(&layout.outside.join("secret.txt").display().to_string()),
        "the link is judged by its target: {linked}"
    );
    assert!(
        unbounded.contains("needs the run's sandbox boundary"),
        "{unbounded}"
    );
    let calls = page.files.lock().unwrap();
    assert_eq!(calls.len(), 3);
    for (files, (source, content)) in calls.iter().zip([
        (layout.project.join("inside.txt"), "project file"),
        (layout.readonly.join("shared.txt"), "read-only file"),
        (layout.scratch.join("tmp.txt"), "scratch file"),
    ]) {
        let paths = files.as_array().unwrap();
        assert_eq!(paths.len(), 1);
        let staged = Path::new(paths[0].as_str().unwrap());
        assert_ne!(staged, source);
        assert_eq!(staged.file_name(), source.file_name());
        assert_eq!(std::fs::read_to_string(staged).unwrap(), content);
    }
    owner.confirmed_reap();
}

const SOURCE: &str = "pub fn find_me() {}\n";

async fn symbols(
    executor: &ToolExecutor,
    args: serde_json::Value,
) -> Result<serde_json::Value, ToolError> {
    let result = executor
        .execute(&context(), "code_symbols", "c", args)
        .await?;
    Ok(serde_json::from_str(&result.content).unwrap())
}

fn found(result: &serde_json::Value) -> Vec<String> {
    result["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["path"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn code_symbols_searches_every_boundary_region_and_denies_the_rest() {
    // Given: Rust files in each region of the boundary and one outside it.
    let layout = layout();
    let (executor, _) = executor(&layout);
    for (dir, file) in [
        (&layout.project, "src/lib.rs"),
        (&layout.scratch, "lib.rs"),
        (&layout.cargo, "registry/src/index/dep-1.0.0/lib.rs"),
        (&layout.readonly, "lib.rs"),
        (&layout.outside, "lib.rs"),
    ] {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, SOURCE).unwrap();
    }

    // When / Then: a workspace-relative path and the allowed regions are searched.
    let relative = symbols(&executor, json!({"path": "src", "name": "find_me"}))
        .await
        .unwrap();
    assert_eq!(found(&relative), ["lib.rs"]);
    for path in [
        layout.scratch.clone(),
        layout.cargo.join("registry/src"),
        layout.readonly.join("lib.rs"),
    ] {
        let result = symbols(&executor, json!({"path": path, "name": "find_me"}))
            .await
            .unwrap();
        assert_eq!(result["items"].as_array().unwrap().len(), 1, "{path:?}");
    }

    // Then: outside the boundary it is denied like read, with both remedies and no symbols.
    for path in [layout.outside.clone(), layout.outside.join("lib.rs")] {
        let reason = denial(
            executor
                .execute(
                    &context(),
                    "code_symbols",
                    "c",
                    json!({"path": path, "name": "find_me"}),
                )
                .await,
        );
        assert!(reason.contains("outside the sandbox boundary"), "{reason}");
        assert!(
            reason.contains("sandbox_access: \"unsandboxed\""),
            "{reason}"
        );
        assert!(!reason.contains("find_me"), "{reason}");
    }
}

#[tokio::test]
async fn code_symbols_outside_the_boundary_needs_a_reviewed_call() {
    // Given: a Rust file outside the boundary and an approving gate.
    let layout = layout();
    let (executor, _) = executor(&layout);
    std::fs::write(layout.outside.join("lib.rs"), SOURCE).unwrap();
    let gate = with_gate(&executor, true);
    let args = |justification: &str| {
        json!({
            "path": layout.outside, "name": "find_me",
            "sandbox_access": "unsandboxed", "justification": justification,
        })
    };

    // When: the justification is empty, then given.
    let empty = denial(
        executor
            .execute(&context(), "code_symbols", "c", args(" "))
            .await,
    );
    let approved = symbols(&executor, args("the user asked for it"))
        .await
        .unwrap();

    // Then: only the justified call was reviewed, with the directory as its target.
    assert!(empty.contains("justification is required"), "{empty}");
    assert_eq!(found(&approved), ["lib.rs"]);
    let requests = gate.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tool, "code_symbols");
    assert_eq!(requests[0].paths, std::slice::from_ref(&layout.outside));
    assert!(!requests[0].write);
}

#[tokio::test]
async fn code_symbols_does_not_follow_links_out_of_the_boundary() {
    // Given: links in the project to an outside Rust file and directory.
    let layout = layout();
    let (executor, _) = executor(&layout);
    std::fs::write(layout.outside.join("secret.rs"), "fn outside_symbol() {}\n").unwrap();
    std::fs::write(layout.project.join("own.rs"), "fn outside_symbol() {}\n").unwrap();
    symlink_file(
        layout.outside.join("secret.rs"),
        layout.project.join("link.rs"),
    )
    .unwrap();
    symlink_dir(&layout.outside, layout.project.join("linked-dir")).unwrap();
    assert_eq!(
        layout.project.join("linked-dir").canonicalize().unwrap(),
        layout.outside
    );

    // When: searching the project, and naming a path through a link.
    let searched = symbols(
        &executor,
        json!({"path": layout.project, "name": "outside_symbol"}),
    )
    .await
    .unwrap();
    let through_link = denial(
        executor
            .execute(
                &context(),
                "code_symbols",
                "c",
                json!({"path": layout.project.join("linked-dir"), "name": "outside_symbol"}),
            )
            .await,
    );

    // Then: only the project's own file is found, and the link target is outside.
    assert_eq!(found(&searched), ["own.rs"]);
    assert_eq!(searched["scanned_files"], 1);
    assert!(
        through_link.contains("outside the sandbox boundary"),
        "{through_link}"
    );
}

#[tokio::test]
async fn code_symbols_never_leaves_the_benchmark_workspace_and_rejects_an_empty_path() {
    // Given: a benchmark executor with an approving gate.
    let layout = layout();
    let (executor, _) = executor(&layout);
    std::fs::write(layout.project.join("lib.rs"), SOURCE).unwrap();
    executor
        .set_workspace_boundary(layout.project.clone())
        .unwrap();
    let gate = with_gate(&executor, true);

    // When: it asks for unsandboxed access, and passes an empty path.
    let reason = denial(
        executor
            .execute(
                &context(),
                "code_symbols",
                "c",
                json!({"path": layout.project, "name": "find_me", "sandbox_access":"unsandboxed", "justification":"x"}),
            )
            .await,
    );
    let empty = executor
        .execute(
            &context(),
            "code_symbols",
            "c",
            json!({"path": "", "name": "find_me"}),
        )
        .await;

    // Then: the first is refused without review and the empty path is not the workspace root.
    assert!(reason.contains("benchmark"), "{reason}");
    assert!(gate.requests.lock().unwrap().is_empty());
    assert!(
        matches!(empty, Err(ToolError::InvalidArgs { .. })),
        "{empty:?}"
    );
}

#[tokio::test]
async fn code_symbols_result_stays_json_within_its_limit_when_redaction_shrinks_it() {
    // Given: many declarations whose long names are redacted to a short marker, so the
    // text before redaction is far above the limit while the redacted text is not.
    let layout = layout();
    let (executor, _) = executor(&layout);
    let source: String = (0..80)
        .map(|index| format!("pub fn ghp_{}{index}() {{}}\n", "A".repeat(200)))
        .collect();
    std::fs::write(layout.project.join("big.rs"), source).unwrap();

    // When: outlining the file through the executor, which limits output before redacting.
    let result = executor
        .execute(
            &context(),
            "code_symbols",
            "c",
            json!({"path": layout.project.join("big.rs")}),
        )
        .await
        .unwrap();

    // Then: the body is the redacted JSON itself, within 8 KiB, with the byte limit reported.
    assert!(result.content.len() <= 8 * 1024, "{}", result.content.len());
    let body: serde_json::Value = serde_json::from_str(&result.content).unwrap();
    assert!(result.content.contains("[REDACTED:github-token]"));
    assert!(!result.content.contains("AAAAAAAAAA"));
    assert!(!body["items"].as_array().unwrap().is_empty());
    assert_eq!(body["limits_hit"], json!(["bytes"]));
}

fn arguments_for_review(tool: &str, path: &Path) -> serde_json::Value {
    let mut args = json!({
        "path": path,
        "sandbox_access": "unsandboxed",
        "justification": "the user asked for exactly this",
    });
    if tool == "write" {
        args["content"] = "written".into();
    }
    args
}

// Given: paths that cannot be resolved to one safe location, and a gate that would approve anything
// When: each is requested with sandbox_access: "unsandboxed"
// Then: the call is refused with the reason and the way forward, before any review is requested
#[tokio::test]
async fn unresolvable_paths_are_refused_before_any_review_even_unsandboxed() {
    let layout = layout();
    let (executor, _) = executor(&layout);
    let gate = with_gate(&executor, true);
    symlink_file(
        layout.outside.join("missing.txt"),
        layout.project.join("dangling"),
    )
    .unwrap();
    let parent_dir = parent_escape(&layout);
    let below_a_file = layout.project.join("inside.txt/child.txt");

    for tool in ["read", "write", "code_symbols"] {
        for path in [&parent_dir, &below_a_file, &layout.project.join("dangling")] {
            let reason = denial(
                executor
                    .execute(&context(), tool, "call", arguments_for_review(tool, path))
                    .await,
            );
            assert!(
                reason.contains("every symlink already resolved"),
                "{tool} {}: {reason}",
                path.display()
            );
            assert!(reason.contains(&path.display().to_string()), "{reason}");
            assert!(!reason.contains(SECRET));
        }
    }

    assert!(gate.requests.lock().unwrap().is_empty());
    assert!(!layout.outside.join("missing.txt").exists());
    assert!(
        !layout
            .outside
            .join("secret.txt")
            .metadata()
            .unwrap()
            .is_dir()
    );
    assert_eq!(
        std::fs::read_to_string(layout.project.join("inside.txt")).unwrap(),
        "project file"
    );
}

// Windows may report a missing child even when a regular file occupies
// one of its parent components. There is no directory to bind a review to.
#[tokio::test]
async fn missing_descendants_of_regular_files_never_reach_review_or_commit() {
    let layout = layout();
    let (executor, _) = executor(&layout);
    let gate = with_gate(&executor, true);
    let inside = layout.project.join("inside.txt");
    let outside = layout.outside.join("secret.txt");
    for parent in [&inside, &outside] {
        for name in ["child", "missing/child"] {
            let path = parent.join(name);
            for tool in ["read", "write", "code_symbols"] {
                let reason = denial(
                    executor
                        .execute(&context(), tool, "child", arguments_for_review(tool, &path))
                        .await,
                );
                assert!(reason.contains("no review can be requested"), "{reason}");
                assert!(!reason.contains(SECRET));
            }
        }
    }
    let patch = json!({"input":"*** Begin Patch\n*** Add File: first.txt\n+first\n*** Add File: inside.txt/missing/child\n+blocked\n*** End Patch"});
    std::fs::write(layout.project.join("src.txt"), b"old\n").unwrap();
    let moved = json!({"input":"*** Begin Patch\n*** Add File: first.txt\n+first\n*** Update File: src.txt\n*** Move to: inside.txt/missing/child\n@@\n-old\n+new\n*** End Patch"});
    for batch in [&patch, &moved] {
        let reason = denial(
            executor
                .execute(&context(), "apply_patch", "batch", batch.clone())
                .await,
        );
        assert!(reason.contains("no review can be requested"), "{reason}");
        assert!(!layout.project.join("first.txt").exists());
        assert_eq!(
            std::fs::read(layout.project.join("src.txt")).unwrap(),
            b"old\n"
        );
    }
    executor
        .set_workspace_boundary(layout.project.clone())
        .unwrap();
    for (tool, args) in [
        ("read", json!({"path":"inside.txt/child"})),
        (
            "write",
            json!({"path":"inside.txt/missing/child", "content":"blocked"}),
        ),
        ("apply_patch", patch),
        ("apply_patch", moved),
    ] {
        assert!(
            matches!(
                executor.validate_call(context(), tool.into(), "prepare".into(), args),
                Err(ToolError::ExecutionDenied { .. })
            ),
            "{tool}"
        );
    }
    assert!(gate.requests.lock().unwrap().is_empty());
    assert!(!layout.project.join("first.txt").exists());
    assert_eq!(std::fs::read_to_string(inside).unwrap(), "project file");
    assert_eq!(std::fs::read_to_string(outside).unwrap(), SECRET);
}

// Given: a directory that does not exist yet below an existing one
// When: a new file is written, inside the project and (reviewed) outside it
// Then: both succeed; only the outside write is reviewed
#[tokio::test]
async fn creating_a_new_file_is_not_an_unresolvable_target() {
    let layout = layout();
    let (executor, _) = executor(&layout);
    let gate = with_gate(&executor, true);

    let inside = layout.project.join("created.txt");
    executor
        .execute(
            &context(),
            "write",
            "inside",
            json!({"path": inside, "content": "new"}),
        )
        .await
        .unwrap();
    let outside = layout.outside.join("created.txt");
    executor
        .execute(
            &context(),
            "write",
            "outside",
            arguments_for_review("write", &outside),
        )
        .await
        .unwrap();

    assert_eq!(std::fs::read_to_string(inside).unwrap(), "new");
    assert_eq!(std::fs::read_to_string(outside).unwrap(), "written");
    let requests = gate.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].paths, [layout.outside.join("created.txt")]);
}

struct SwappingGate {
    swap: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    reviews: Mutex<usize>,
}

#[async_trait::async_trait]
impl ShellEscalationGate for SwappingGate {
    async fn decide(&self, _: &ToolExecutionContext, _: &str, _: &str) -> EscalationDecision {
        EscalationDecision::Deny {
            reason: "shell is not under test".into(),
        }
    }

    async fn decide_file_access(
        &self,
        _: &ToolExecutionContext,
        _: &FileAccessRequest,
    ) -> EscalationDecision {
        *self.reviews.lock().unwrap() += 1;
        if let Some(swap) = self.swap.lock().unwrap().take() {
            swap();
        }
        EscalationDecision::Approve
    }
}

// Given: an outside file a reviewer is asked about
// When: while the review is pending, a component of that path is replaced by a link to other content
// Then: the approval covers only what was shown, so the replaced path is refused and nothing is read
#[tokio::test]
async fn a_name_replaced_while_a_review_is_pending_is_not_approved_for_other_content() {
    const SWAPPED: &str = "swapped-in-content";
    for (tool, file, swapped_component) in [
        ("read", "secret.txt", "sub"),
        ("read", "secret.txt", "sub/secret.txt"),
        ("code_symbols", "lib.rs", "sub"),
        ("code_symbols", "lib.rs", "sub/lib.rs"),
    ] {
        let layout = layout();
        let (executor, _) = executor(&layout);
        let sub = layout.outside.join("sub");
        let elsewhere = layout.outside.join("elsewhere");
        for directory in [&sub, &elsewhere] {
            std::fs::create_dir(directory).unwrap();
        }
        std::fs::write(sub.join("secret.txt"), SECRET).unwrap();
        std::fs::write(elsewhere.join("secret.txt"), SWAPPED).unwrap();
        std::fs::write(sub.join("lib.rs"), "pub fn reviewed_item() {}\n").unwrap();
        std::fs::write(elsewhere.join("lib.rs"), "pub fn swapped_item() {}\n").unwrap();
        let moved = layout.outside.join(swapped_component);
        let replacement = elsewhere.join(
            swapped_component
                .strip_prefix("sub")
                .unwrap()
                .trim_start_matches('/'),
        );
        let gate = Arc::new(SwappingGate {
            swap: Mutex::new(Some(Box::new({
                let moved = moved.clone();
                move || {
                    std::fs::rename(&moved, moved.with_extension("moved")).unwrap();
                    link_to_existing(&replacement, &moved);
                }
            }))),
            reviews: Mutex::new(0),
        });
        executor.set_shell_escalation(gate.clone(), Arc::new(DirectSandbox::new_unchecked()));

        let result = executor
            .execute(
                &context(),
                tool,
                "call",
                arguments_for_review(tool, &sub.join(file)),
            )
            .await;

        let text = format!("{result:?}");
        assert_eq!(
            *gate.reviews.lock().unwrap(),
            1,
            "{tool} {swapped_component}"
        );
        assert!(
            result.is_err() || result.as_ref().is_ok_and(|result| result.is_error),
            "{tool} {swapped_component}: {text}"
        );
        for leaked in [SWAPPED, SECRET, "swapped_item", "reviewed_item"] {
            assert!(!text.contains(leaked), "{tool} {swapped_component}: {text}");
        }
    }
}

// Given: an outside file that write or edit asks a reviewer about
// When: while the review is pending, its directory or the file is replaced by a link to another file
// Then: the approval covers only what was shown, so the other file is neither read nor changed and
//       nothing is created next to it
#[tokio::test]
async fn a_name_replaced_while_a_write_review_is_pending_is_not_written_through() {
    const SWAPPED: &str = "swapped-in-content";
    for (tool, swapped_component) in [
        ("write", "sub"),
        ("write", "sub/target.txt"),
        ("edit", "sub"),
        ("edit", "sub/target.txt"),
    ] {
        let layout = layout();
        let (executor, _) = executor(&layout);
        let sub = layout.outside.join("sub");
        let elsewhere = layout.outside.join("elsewhere");
        for directory in [&sub, &elsewhere] {
            std::fs::create_dir(directory).unwrap();
        }
        std::fs::write(sub.join("target.txt"), "reviewed text").unwrap();
        std::fs::write(elsewhere.join("target.txt"), SWAPPED).unwrap();
        let moved = layout.outside.join(swapped_component);
        let replacement = elsewhere.join(
            swapped_component
                .strip_prefix("sub")
                .unwrap()
                .trim_start_matches('/'),
        );
        let gate = Arc::new(SwappingGate {
            swap: Mutex::new(Some(Box::new({
                let moved = moved.clone();
                move || {
                    std::fs::rename(&moved, moved.with_extension("moved")).unwrap();
                    link_to_existing(&replacement, &moved);
                }
            }))),
            reviews: Mutex::new(0),
        });
        executor.set_shell_escalation(gate.clone(), Arc::new(DirectSandbox::new_unchecked()));
        let mut args = json!({
            "path": sub.join("target.txt"),
            "sandbox_access": "unsandboxed",
            "justification": "the user asked for exactly this",
        });
        if tool == "write" {
            args["content"] = "written".into();
        } else {
            args["old_string"] = "reviewed text".into();
            args["new_string"] = "edited".into();
        }

        let result = executor.execute(&context(), tool, "call", args).await;

        let text = format!("{result:?}");
        assert_eq!(
            *gate.reviews.lock().unwrap(),
            1,
            "{tool} {swapped_component}"
        );
        assert!(
            result.is_err() || result.as_ref().is_ok_and(|result| result.is_error),
            "{tool} {swapped_component}: {text}"
        );
        let mut elsewhere_entries: Vec<_> = std::fs::read_dir(&elsewhere)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        elsewhere_entries.sort();
        assert_eq!(
            elsewhere_entries,
            [std::ffi::OsString::from("target.txt")],
            "{tool} {swapped_component}"
        );
        assert_eq!(
            std::fs::read_to_string(elsewhere.join("target.txt")).unwrap(),
            SWAPPED,
            "{tool} {swapped_component}"
        );
        assert!(
            !text.contains(SWAPPED),
            "{tool} {swapped_component}: {text}"
        );
    }
}

// Given: a project directory the user may search but not list (mode 0100)
// When: a file below it is read, and a directory below it searched
// Then: the known names open, because a pass-through ancestor needs no read permission
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_search_only_ancestor_does_not_block_a_known_file() {
    use std::os::unix::fs::PermissionsExt;
    let layout = layout();
    let (executor, _) = executor(&layout);
    let dir = layout.project.join("closed");
    std::fs::create_dir_all(dir.join("inner")).unwrap();
    std::fs::write(dir.join("inner/file.txt"), "behind a search-only directory").unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o100)).unwrap();

    let result = read(&executor, &dir.join("inner/file.txt")).await;

    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(result.unwrap().content.contains("behind a search-only"));
}

/// The boundary of a Planner confined to its scratch: the project root (read-only), one
/// allowed directory (`readonly`, read-only), the Cargo cache and the scratch.
fn confined_executor(layout: &Layout, gate: Option<&Arc<RecordingGate>>) -> ToolExecutor {
    process_state::directory("evorch-confined-test-", |state| {
        tools::set_shell_job_handle_dir(state.join("handles")).unwrap();
    });
    #[cfg(unix)]
    let local = DirectSandbox::new_unchecked();
    #[cfg(windows)]
    let local = windows_shell::PowerShell;
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(256)),
        Arc::new(local),
        Some(layout.project.clone()),
    );
    let boundary = SandboxBoundary::new(layout.project.clone())
        .cargo_cache(&layout.cargo)
        .with_allowed(
            LivePaths::new(vec![layout.readonly.clone()]),
            PathAccess::ReadOnly,
        )
        .with_scratch(&layout.scratch)
        .scratch_only_writes();
    executor.set_file_boundary(&boundary);
    if let Some(gate) = gate {
        executor.set_shell_escalation(gate.clone(), Arc::new(DirectSandbox::new_unchecked()));
    }
    executor.deny_host_access();
    if let Some(gate) = gate {
        // Setting a gate after the confinement changes nothing.
        executor.set_shell_escalation(gate.clone(), Arc::new(DirectSandbox::new_unchecked()));
    }
    executor
}

// Given: a file-tool executor confined to its scratch, with a project, an allowed directory
//        and links that point out of the scratch
// When: the file tools write, edit, read and search in each of them
// Then: the scratch takes write, edit and read; the project and the allowed directory can be
//       read and searched but no file is created, changed or removed in them or through a
//       link, and nothing outside the boundary is readable
#[tokio::test]
async fn a_confined_run_writes_only_in_its_scratch() {
    let layout = layout();
    let gate = Arc::new(RecordingGate {
        approve: true,
        ..RecordingGate::default()
    });
    let executor = confined_executor(&layout, Some(&gate));
    let ctx = context();
    let call =
        async |tool: &str, args: serde_json::Value| executor.execute(&ctx, tool, tool, args).await;

    let note = layout.scratch.join("note.txt");
    let created = call("write", json!({"path": note, "content": "alpha\n"})).await;
    assert!(!created.unwrap().is_error);
    let edited = call(
        "edit",
        json!({"path": note, "old_string": "alpha", "new_string": "beta"}),
    )
    .await;
    assert!(!edited.unwrap().is_error);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "beta\n");
    let read_back = call("read", json!({"path": note})).await.unwrap();
    assert!(read_back.content.contains("beta"));
    for (tool, args) in [
        ("read", json!({"path": layout.project.join("inside.txt")})),
        ("read", json!({"path": layout.readonly.join("shared.txt")})),
        (
            "grep",
            json!({"pattern": "project file", "path": layout.project}),
        ),
    ] {
        let result = call(tool, args).await.unwrap();
        assert!(!result.is_error, "{tool}: {}", result.content);
    }

    let link_to_project = layout.scratch.join("to-project");
    let link_to_outside = layout.scratch.join("to-outside");
    symlink_file(layout.project.join("inside.txt"), &link_to_project).unwrap();
    symlink_file(layout.outside.join("secret.txt"), &link_to_outside).unwrap();
    assert_eq!(std::fs::read(&link_to_outside).unwrap(), SECRET.as_bytes());
    assert_eq!(std::fs::read(&link_to_project).unwrap(), b"project file");
    let refused = [
        (
            "write",
            json!({"path": layout.project.join("new.txt"), "content": "x"}),
        ),
        (
            "write",
            json!({"path": layout.project.join("inside.txt"), "content": "x"}),
        ),
        (
            "edit",
            json!({"path": layout.project.join("inside.txt"), "old_string": "project", "new_string": "changed"}),
        ),
        (
            "write",
            json!({"path": layout.readonly.join("new.txt"), "content": "x"}),
        ),
        (
            "edit",
            json!({"path": layout.readonly.join("shared.txt"), "old_string": "read-only", "new_string": "changed"}),
        ),
        (
            "write",
            json!({"path": layout.cargo.join("new.txt"), "content": "x"}),
        ),
        (
            "write",
            json!({"path": layout.outside.join("new.txt"), "content": "x"}),
        ),
        ("write", json!({"path": link_to_project, "content": "x"})),
        ("write", json!({"path": link_to_outside, "content": "x"})),
        ("read", json!({"path": layout.outside.join("secret.txt")})),
        ("grep", json!({"pattern": "token", "path": layout.outside})),
    ];
    for (tool, args) in refused {
        let reason = denial(call(tool, args.clone()).await);
        #[cfg(windows)]
        assert!(!reason.contains("$TMPDIR"), "{reason}");
        assert!(
            !reason.contains("unsandboxed"),
            "{tool} {args}: no reviewed retry is offered: {reason}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(layout.project.join("inside.txt")).unwrap(),
        "project file"
    );
    assert_eq!(
        std::fs::read_to_string(layout.readonly.join("shared.txt")).unwrap(),
        "read-only file"
    );
    assert_eq!(
        std::fs::read_to_string(layout.outside.join("secret.txt")).unwrap(),
        SECRET
    );
    for absent in [
        layout.project.join("new.txt"),
        layout.readonly.join("new.txt"),
        layout.cargo.join("new.txt"),
        layout.outside.join("new.txt"),
    ] {
        assert!(!absent.exists(), "{}", absent.display());
    }
    assert!(gate.requests.lock().unwrap().is_empty());
}

// Given: a confined executor (and a fork of it for a nested call), with a review gate that
//        would approve everything and a justification for every call
// When: shell and the file tools ask for `unsandboxed` access, inside and outside the boundary,
//       or the shell asks for network access
// Then: each call is refused before any review, with no host execution; isolated calls still run
#[tokio::test]
async fn a_confined_run_refuses_every_escalation_without_a_review() {
    let layout = layout();
    let gate = Arc::new(RecordingGate {
        approve: true,
        ..RecordingGate::default()
    });
    let executor = confined_executor(&layout, Some(&gate));
    let fork = executor.fork_with_run_tools(std::iter::empty()).unwrap();
    let ctx = context();
    let marker = layout.scratch.join("host-ran");
    #[cfg(unix)]
    let command = format!("touch '{}'", marker.display());
    #[cfg(windows)]
    let command = {
        let scratch = windows_security::installation::Directory::pin(&layout.scratch).unwrap();
        let path = scratch.dos_path().unwrap().join("host-ran");
        format!(
            "[IO.File]::WriteAllText('{}','ok')",
            path.display().to_string().replace('\'', "''")
        )
    };
    for executor in [&executor, &fork] {
        let inside = layout.project.join("inside.txt");
        let outside = layout.outside.join("secret.txt");
        let attempts = [
            (
                "shell",
                json!({"command": command, "sandbox_access": "unsandboxed", "justification": "needed"}),
            ),
            (
                "shell",
                json!({"command": command, "sandbox_access": "network", "justification": "needed"}),
            ),
            (
                "read",
                json!({"path": inside, "sandbox_access": "unsandboxed", "justification": "needed"}),
            ),
            (
                "read",
                json!({"path": outside, "sandbox_access": "unsandboxed", "justification": "needed"}),
            ),
            (
                "grep",
                json!({"pattern": "token", "path": layout.outside, "sandbox_access": "unsandboxed", "justification": "needed"}),
            ),
            (
                "write",
                json!({"path": layout.outside.join("w.txt"), "content": "x", "sandbox_access": "unsandboxed", "justification": "needed"}),
            ),
            (
                "write",
                json!({"path": layout.scratch.join("w.txt"), "content": "x", "sandbox_access": "unsandboxed", "justification": "needed"}),
            ),
            (
                "edit",
                json!({"path": inside, "old_string": "project", "new_string": "x", "sandbox_access": "unsandboxed", "justification": "needed"}),
            ),
        ];
        for (tool, args) in attempts {
            let reason = denial(executor.execute(&ctx, tool, tool, args.clone()).await);
            assert!(
                reason.contains("confined to its own scratch"),
                "{tool} {args}: {reason}"
            );
        }
    }
    assert!(
        gate.requests.lock().unwrap().is_empty(),
        "no review was requested"
    );
    assert_eq!(gate.shell_reviews.load(Ordering::Relaxed), 0);
    assert!(!marker.exists(), "nothing ran outside the sandbox");
    assert!(!layout.outside.join("w.txt").exists());
    assert!(!layout.scratch.join("w.txt").exists());
    assert_eq!(
        std::fs::read_to_string(layout.project.join("inside.txt")).unwrap(),
        "project file"
    );

    let isolated = executor
        .execute(
            &ctx,
            "write",
            "isolated",
            json!({"path": layout.scratch.join("ok.txt"), "content": "ok", "sandbox_access": "isolated"}),
        )
        .await
        .unwrap();
    assert!(!isolated.is_error);
    let shell = executor
        .execute(&ctx, "shell", "shell", json!({"command": command}))
        .await
        .unwrap();
    assert!(!shell.is_error, "{}", shell.content);
    assert!(marker.exists(), "an isolated shell call still runs");
    #[cfg(windows)]
    assert_eq!(std::fs::read(&marker).unwrap(), b"ok");
    assert_eq!(gate.shell_reviews.load(Ordering::Relaxed), 0);
}
