//! Direct file tools stay inside the sandbox boundary unless one call is
//! reviewed through the shared escalation gate (ADR 0033).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use event_bus::{EventBus, EventKind};
use sandbox::{
    DirectSandbox, LiveFlag, LivePaths, PathAccess, SandboxBoundary, ThreadReadDirectory,
};
use serde_json::json;
use tools::tool::Tool;
use tools::tools::shell_escalation::{EscalationDecision, FileAccessRequest, ShellEscalationGate};
use tools::tools::{Edit, Grep, Read, Write};
use tools::{ToolError, ToolExecutionContext, ToolExecutor};

const SECRET: &str = "outside-secret-token";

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
    requests: Mutex<Vec<FileAccessRequest>>,
}

#[async_trait::async_trait]
impl ShellEscalationGate for RecordingGate {
    async fn decide(&self, _: &ToolExecutionContext, _: &str, _: &str) -> EscalationDecision {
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
    std::os::unix::fs::symlink(&layout.outside, layout.project.join("escape")).unwrap();
    std::os::unix::fs::symlink(
        layout.outside.join("missing.txt"),
        layout.project.join("dangling"),
    )
    .unwrap();
    std::os::unix::fs::symlink(&layout.project, layout.outside.join("into-project")).unwrap();
    let socket = layout.project.join("agent.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

    // When / Then: `..`, a link out of the project and a dangling link are outside.
    let parent = layout
        .project
        .join("..")
        .join(layout.outside.file_name().unwrap())
        .join("secret.txt");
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

    // Then: special files are refused even inside the project.
    let reason = denial(read(&executor, &socket).await);
    assert!(
        reason.contains("not a regular file or directory"),
        "{reason}"
    );
}

#[tokio::test]
async fn grep_does_not_follow_links_out_of_the_boundary() {
    // Given: a project directory containing links to an outside file and directory.
    let layout = layout();
    let (executor, _) = executor(&layout);
    std::os::unix::fs::symlink(
        layout.outside.join("secret.txt"),
        layout.project.join("link.txt"),
    )
    .unwrap();
    std::os::unix::fs::symlink(&layout.outside, layout.project.join("linked-dir")).unwrap();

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
    }
}

#[tokio::test]
async fn write_escalation_shows_bounded_change_to_the_reviewer() {
    // Given: an approving gate and a large write through a link to an outside directory.
    let layout = layout();
    let (executor, _) = executor(&layout);
    let gate = with_gate(&executor, true);
    std::os::unix::fs::symlink(&layout.outside, layout.project.join("escape")).unwrap();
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
    let home = PathBuf::from(std::env::var_os("EVORCH_FILE_HOME_FIXTURE").unwrap());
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
    std::os::unix::fs::symlink(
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
    std::os::unix::fs::symlink(
        layout.outside.join("secret.rs"),
        layout.project.join("link.rs"),
    )
    .unwrap();
    std::os::unix::fs::symlink(&layout.outside, layout.project.join("linked-dir")).unwrap();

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
    std::os::unix::fs::symlink(
        layout.outside.join("missing.txt"),
        layout.project.join("dangling"),
    )
    .unwrap();
    let parent_dir = layout
        .project
        .join("..")
        .join(layout.outside.file_name().unwrap())
        .join("secret.txt");
    let below_a_file = layout.project.join("inside.txt/child.txt");

    for tool in ["read", "write", "code_symbols"] {
        for path in [&parent_dir, &layout.project.join("dangling"), &below_a_file] {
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
                    std::os::unix::fs::symlink(&replacement, &moved).unwrap();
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
                    std::os::unix::fs::symlink(&replacement, &moved).unwrap();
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
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(256)),
        Arc::new(DirectSandbox::new_unchecked()),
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
    std::os::unix::fs::symlink(layout.project.join("inside.txt"), &link_to_project).unwrap();
    std::os::unix::fs::symlink(layout.outside.join("secret.txt"), &link_to_outside).unwrap();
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
    let command = format!("touch '{}'", marker.display());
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
}

/// Runs commands directly and counts the starts it was asked to wrap.
struct CountingSandbox {
    wraps: AtomicUsize,
}

impl sandbox::Sandbox for CountingSandbox {
    fn wrap(
        &self,
        spec: sandbox::CommandSpec,
    ) -> Result<sandbox::WrappedCommand, sandbox::SandboxError> {
        self.wraps.fetch_add(1, Ordering::SeqCst);
        DirectSandbox::new_unchecked().wrap(spec)
    }
}

/// A yolo gate: every shell start runs unsandboxed and every input is approved.
#[derive(Default)]
struct YoloGate {
    reviews: AtomicUsize,
}

#[async_trait::async_trait]
impl ShellEscalationGate for YoloGate {
    fn runs_without_sandbox(&self, _: &ToolExecutionContext) -> bool {
        true
    }

    async fn decide(&self, _: &ToolExecutionContext, _: &str, _: &str) -> EscalationDecision {
        self.reviews.fetch_add(1, Ordering::SeqCst);
        EscalationDecision::ApproveWithoutSandbox
    }
}

struct YoloShell {
    executor: ToolExecutor,
    gate: Arc<YoloGate>,
    run: Arc<CountingSandbox>,
    host: Arc<CountingSandbox>,
}

fn yolo_shell() -> YoloShell {
    let counting = || {
        Arc::new(CountingSandbox {
            wraps: AtomicUsize::new(0),
        })
    };
    let (run, host) = (counting(), counting());
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(256)),
        run.clone(),
        Some(std::env::temp_dir()),
    );
    let gate = Arc::new(YoloGate::default());
    executor.set_shell_escalation(gate.clone(), host.clone());
    YoloShell {
        executor,
        gate,
        run,
        host,
    }
}

impl YoloShell {
    fn wraps(&self) -> (usize, usize) {
        (
            self.run.wraps.load(Ordering::SeqCst),
            self.host.wraps.load(Ordering::SeqCst),
        )
    }
}

async fn shell_call(executor: &ToolExecutor, args: serde_json::Value) -> tools::ToolResult {
    executor
        .execute(&context(), "shell", "shell", args)
        .await
        .expect("shell result")
}

// Given: a gate in yolo and executors that are, or are not, confined by deny_host_access
// When: each runs an isolated command, and a confined fork types into its origin's host job
// Then: only the unconfined executor leaves the sandbox, and the fork's input and close are
//       refused without asking the gate and never reach the job
#[tokio::test]
async fn confinement_beats_a_yolo_gate_per_executor() {
    let command = json!({"command": "true"});
    // Confined after the gate was set.
    let confined = yolo_shell();
    confined.executor.deny_host_access();
    shell_call(&confined.executor, command.clone()).await;
    assert_eq!(confined.wraps(), (1, 0));
    // A gate set after the confinement changes nothing for this executor.
    confined
        .executor
        .set_shell_escalation(confined.gate.clone(), confined.host.clone());
    shell_call(&confined.executor, command.clone()).await;
    assert_eq!(confined.wraps(), (2, 0));

    // A fork shares the shell and its gate, but not the confinement.
    let shared = yolo_shell();
    let fork = shared.executor.fork_with_run_tools([]).unwrap();
    fork.deny_host_access();
    shell_call(&fork, command.clone()).await;
    assert_eq!(shared.wraps(), (1, 0));
    shell_call(&shared.executor, command).await;
    assert_eq!(shared.wraps(), (1, 1));

    let started = shell_call(&shared.executor, json!({"command": "cat", "yield_ms": 0})).await;
    let job_id = started.detail.as_ref().unwrap()["shell_job"]["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let input = json!({"action": "stdin", "job_id": job_id, "input": "from-fork\n"});
    let close = json!({"action": "stdin", "job_id": job_id, "close_stdin": true});
    for args in [input, close.clone()] {
        let refused = shell_call(&fork, args).await;
        assert!(refused.is_error);
        assert_eq!(
            refused.content,
            "confined executor cannot send input to a host job"
        );
    }
    assert_eq!(shared.gate.reviews.load(Ordering::SeqCst), 0);

    let sent = shell_call(
        &shared.executor,
        json!({"action": "stdin", "job_id": job_id, "input": "from-owner\n"}),
    )
    .await;
    assert!(!sent.is_error, "{}", sent.content);
    let closed = shell_call(&shared.executor, close).await;
    assert!(!closed.is_error, "{}", closed.content);
    let whole = shell_call(
        &shared.executor,
        json!({"action": "poll", "job_id": job_id, "cursor": 0}),
    )
    .await;
    assert!(whole.content.contains("from-owner"), "{}", whole.content);
    assert!(!whole.content.contains("from-fork"), "{}", whole.content);
    assert_eq!(
        whole.detail.as_ref().unwrap()["shell_job"]["exit_code"],
        0,
        "{}",
        whole.content
    );
}

// ---- A project that is not approved (untrusted mode) -------------------------

const NOT_APPROVED: &str = "is read-only: the project";

fn project_boundary(layout: &Layout, flag: &LiveFlag) -> SandboxBoundary {
    SandboxBoundary::new(layout.project.clone())
        .cargo_cache(&layout.cargo)
        .read_only(&layout.readonly)
        .with_scratch(&layout.scratch)
        .with_read_only_project(flag.clone())
}

/// [`executor`] for a project whose approval `flag` holds (on: not approved).
fn untrusted_executor(layout: &Layout, flag: &LiveFlag) -> Arc<ToolExecutor> {
    let (executor, _) = executor(layout);
    executor.set_file_boundary(&project_boundary(layout, flag));
    executor
}

async fn call(
    executor: &ToolExecutor,
    tool: &str,
    args: serde_json::Value,
) -> Result<tools::ToolResult, ToolError> {
    executor.execute(&context(), tool, tool, args).await
}

fn add_file(path: &Path) -> serde_json::Value {
    json!({"input": format!("*** Begin Patch\n*** Add File: {}\n+added\n*** End Patch", path.display())})
}

// Given: a project that is not approved, with an allowed directory outside it
// When: each writing file tool targets the project or its `.git`
// Then: each is refused with the reason and how to approve, offering no unsandboxed retry,
//       while the project stays readable and the scratch and allowed directory writable
#[tokio::test]
async fn an_unapproved_project_is_read_only_for_file_tools() {
    let layout = layout();
    std::fs::create_dir(layout.project.join(".git")).unwrap();
    let (executor, _) = executor(&layout);
    executor.set_file_boundary(
        &project_boundary(&layout, &LiveFlag::new(true)).with_allowed(
            LivePaths::new(vec![layout.outside.clone()]),
            PathAccess::ReadWrite,
        ),
    );
    for (tool, args) in [
        (
            "write",
            json!({"path": layout.project.join("new.txt"), "content": "x"}),
        ),
        (
            "write",
            json!({"path": layout.project.join(".git/config"), "content": "x"}),
        ),
        (
            "edit",
            json!({"path": layout.project.join("inside.txt"), "old_string": "project", "new_string": "changed"}),
        ),
        ("apply_patch", add_file(&layout.project.join("patched.txt"))),
    ] {
        let reason = denial(call(&executor, tool, args).await);
        assert!(reason.contains(NOT_APPROVED), "{tool}: {reason}");
        assert!(reason.contains("Approve project"), "{tool}: {reason}");
        assert!(!reason.contains("unsandboxed"), "{tool}: {reason}");
    }
    assert_eq!(
        std::fs::read_to_string(layout.project.join("inside.txt")).unwrap(),
        "project file"
    );
    for absent in ["new.txt", ".git/config", "patched.txt"] {
        assert!(!layout.project.join(absent).exists(), "{absent}");
    }

    let shown = read(&executor, &layout.project.join("inside.txt"))
        .await
        .unwrap();
    assert!(shown.content.contains("project file"));
    for directory in [&layout.scratch, &layout.outside] {
        let path = directory.join("written.txt");
        call(&executor, "write", json!({"path": path, "content": "ok"}))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "ok");
    }
}

// Given: a project that is not approved
// When: a write is refused for a reason other than the project (a thread read directory, the
//       output-like read-only region, outside the boundary)
// Then: the refusal says no reviewed access is available, not that the project holds the path
#[tokio::test]
async fn a_refusal_outside_an_unapproved_project_offers_no_review() {
    let layout = layout();
    let thread = tempfile::tempdir().unwrap();
    let thread = thread.path().canonicalize().unwrap();
    let (executor, _) = executor(&layout);
    executor.set_file_boundary(
        &project_boundary(&layout, &LiveFlag::new(true))
            .with_thread_read_directory(ThreadReadDirectory::capture(&thread).unwrap()),
    );
    for path in [
        thread.join("new.txt"),
        layout.readonly.join("new.txt"),
        layout.outside.join("new.txt"),
    ] {
        let reason = denial(call(&executor, "write", json!({"path": path, "content": "x"})).await);
        assert!(
            reason.contains("no reviewed access outside the sandbox boundary is available"),
            "{reason}"
        );
        assert!(reason.contains("Approve project"), "{reason}");
        assert!(!reason.contains(NOT_APPROVED), "{reason}");
        assert!(!reason.contains("retry with sandbox_access"), "{reason}");
        assert!(!path.exists());
    }
}

// Given: a project that is not approved, and a file gate that would approve everything
// When: a file tool asks for unsandboxed access, directly or through a fork
// Then: both reads and writes are refused before any review, and the fork follows the flag
#[tokio::test]
async fn an_unapproved_project_refuses_unsandboxed_file_access_without_a_review() {
    let layout = layout();
    let flag = LiveFlag::new(true);
    let executor = untrusted_executor(&layout, &flag);
    let gate = with_gate(&executor, true);
    let fork = executor.fork_with_run_tools(std::iter::empty()).unwrap();
    for executor in [executor.as_ref(), &fork] {
        for (tool, args) in [
            (
                "read",
                json!({"path": layout.outside.join("secret.txt"), "sandbox_access": "unsandboxed", "justification": "needed"}),
            ),
            (
                "write",
                json!({"path": layout.project.join("new.txt"), "content": "x", "sandbox_access": "unsandboxed", "justification": "needed"}),
            ),
        ] {
            let reason = denial(call(executor, tool, args).await);
            assert!(
                reason.starts_with("sandbox_access \"unsandboxed\" is not available"),
                "{tool}: {reason}"
            );
        }
    }
    assert!(gate.requests.lock().unwrap().is_empty());

    flag.set(false);
    call(
        &fork,
        "write",
        json!({"path": layout.project.join("new.txt"), "content": "x"}),
    )
    .await
    .unwrap();
}

/// Approves every review after setting the project flag, as a revocation made while the
/// review runs.
struct RevokingGate {
    flag: LiveFlag,
    at_review: Mutex<Option<bool>>,
    reviews: AtomicUsize,
}

impl RevokingGate {
    fn new(flag: &LiveFlag, at_review: Option<bool>) -> Arc<Self> {
        Arc::new(Self {
            flag: flag.clone(),
            at_review: Mutex::new(at_review),
            reviews: AtomicUsize::new(0),
        })
    }

    fn review(&self) -> EscalationDecision {
        self.reviews.fetch_add(1, Ordering::SeqCst);
        if let Some(value) = *self.at_review.lock().unwrap() {
            self.flag.set(value);
        }
        EscalationDecision::Approve
    }
}

#[async_trait::async_trait]
impl ShellEscalationGate for RevokingGate {
    async fn decide(&self, _: &ToolExecutionContext, _: &str, _: &str) -> EscalationDecision {
        self.review()
    }

    async fn decide_file_access(
        &self,
        _: &ToolExecutionContext,
        _: &FileAccessRequest,
    ) -> EscalationDecision {
        self.review()
    }
}

// Given: an approved project / When: it is revoked while a file review runs, and the review
// approves / Then: nothing is read or written
#[tokio::test]
async fn a_revocation_during_a_file_review_runs_nothing() {
    let layout = layout();
    let flag = LiveFlag::new(false);
    let executor = untrusted_executor(&layout, &flag);
    let gate = RevokingGate::new(&flag, Some(true));
    executor.set_shell_escalation(gate.clone(), Arc::new(DirectSandbox::new_unchecked()));
    let secret = layout.outside.join("secret.txt");
    for (tool, args) in [
        (
            "read",
            json!({"path": secret, "sandbox_access": "unsandboxed", "justification": "needed"}),
        ),
        (
            "write",
            json!({"path": secret, "content": "x", "sandbox_access": "unsandboxed", "justification": "needed"}),
        ),
    ] {
        flag.set(false);
        let reason = denial(call(&executor, tool, args).await);
        assert!(
            reason.starts_with("The approved request was not run"),
            "{tool}: {reason}"
        );
        assert!(!reason.contains(SECRET));
    }
    assert_eq!(gate.reviews.load(Ordering::SeqCst), 2);
    assert_eq!(std::fs::read_to_string(secret).unwrap(), SECRET);
}

/// An allowed directory `a` holding the project `a/p`, and another one `b`.
struct Nested {
    _root: tempfile::TempDir,
    a: PathBuf,
    project: PathBuf,
    b: PathBuf,
    flag: LiveFlag,
    executor: ToolExecutor,
}

fn nested() -> Nested {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().canonicalize().unwrap();
    let (a, b) = (base.join("a"), base.join("b"));
    let project = a.join("p");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir(&b).unwrap();
    let flag = LiveFlag::new(true);
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(256)),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(project.clone()),
    );
    executor.set_file_boundary(
        &SandboxBoundary::new(project.clone())
            .without_tool_caches()
            .with_allowed(
                LivePaths::new(vec![a.clone(), b.clone()]),
                PathAccess::ReadWrite,
            )
            .with_read_only_project(flag.clone()),
    );
    Nested {
        _root: root,
        a,
        project,
        b,
        flag,
        executor,
    }
}

// Given: a project inside a writable allowed directory / When: it is not approved and then
// approved on the same executor / Then: only the project follows the approval
#[tokio::test]
async fn approval_reaches_the_same_executor_and_only_the_project() {
    let nested = nested();
    let write = |path: PathBuf| {
        call(
            &nested.executor,
            "write",
            json!({"path": path, "content": "x"}),
        )
    };
    let reason = denial(write(nested.project.join("x")).await);
    assert!(reason.contains(NOT_APPROVED), "{reason}");
    write(nested.a.join("one")).await.unwrap();
    write(nested.b.join("one")).await.unwrap();

    nested.flag.set(false);
    write(nested.project.join("x")).await.unwrap();
    write(nested.a.join("two")).await.unwrap();
    write(nested.b.join("two")).await.unwrap();
}

// Given: a project inside a writable allowed directory that was removed
// When: file tools try to create a file at its place / Then: while it is not approved nothing
// recreates it, and the rest of the allowed directory stays writable
#[tokio::test]
async fn a_removed_unapproved_project_is_not_recreated() {
    let nested = nested();
    std::fs::remove_dir(&nested.project).unwrap();
    for (tool, args) in [
        ("apply_patch", add_file(&nested.project.join("new.txt"))),
        (
            "write",
            json!({"path": nested.project.join("x"), "content": "x"}),
        ),
    ] {
        let reason = denial(call(&nested.executor, tool, args).await);
        assert!(reason.contains(NOT_APPROVED), "{tool}: {reason}");
        assert!(!nested.project.exists(), "{tool}");
    }
    call(
        &nested.executor,
        "write",
        json!({"path": nested.a.join("other.txt"), "content": "x"}),
    )
    .await
    .unwrap();

    nested.flag.set(false);
    let added = call(
        &nested.executor,
        "apply_patch",
        add_file(&nested.project.join("new.txt")),
    )
    .await
    .unwrap();
    assert!(!added.is_error, "{}", added.content);
    assert!(nested.project.join("new.txt").exists());
}

// ---- Shell routes and jobs in a project that is not approved ------------------

/// A sandbox that counts its wraps and can change the project flag while a launch is
/// being prepared.
#[derive(Clone)]
struct FlippingSandbox {
    flag: LiveFlag,
    wraps: Arc<AtomicUsize>,
    /// Set when the network variant is taken.
    at_network: Option<bool>,
    /// Applied in order inside each wrap.
    at_wrap: &'static [bool],
}

impl FlippingSandbox {
    fn new(flag: &LiveFlag) -> Self {
        Self {
            flag: flag.clone(),
            wraps: Arc::default(),
            at_network: None,
            at_wrap: &[],
        }
    }

    fn wraps(&self) -> usize {
        self.wraps.load(Ordering::SeqCst)
    }
}

impl sandbox::Sandbox for FlippingSandbox {
    fn wrap(
        &self,
        spec: sandbox::CommandSpec,
    ) -> Result<sandbox::WrappedCommand, sandbox::SandboxError> {
        self.wraps.fetch_add(1, Ordering::SeqCst);
        for value in self.at_wrap {
            self.flag.set(*value);
        }
        DirectSandbox::new_unchecked().wrap(spec)
    }

    fn with_network_access(&self) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        if let Some(value) = self.at_network {
            self.flag.set(value);
        }
        Ok(Arc::new(self.clone()))
    }
}

struct UntrustedShell {
    _layout: Layout,
    executor: ToolExecutor,
    run: FlippingSandbox,
    host: FlippingSandbox,
}

fn untrusted_shell(
    flag: &LiveFlag,
    gate: Arc<dyn ShellEscalationGate>,
    run: FlippingSandbox,
) -> UntrustedShell {
    let layout = layout();
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(256)),
        Arc::new(run.clone()),
        Some(layout.project.clone()),
    );
    executor.set_file_boundary(&project_boundary(&layout, flag));
    let host = FlippingSandbox::new(flag);
    executor.set_shell_escalation(gate, Arc::new(host.clone()));
    UntrustedShell {
        _layout: layout,
        executor,
        run,
        host,
    }
}

impl UntrustedShell {
    async fn start(&self, args: serde_json::Value) -> (String, tools::ToolResult) {
        let started = shell_call(&self.executor, args).await;
        let job = started
            .detail
            .as_ref()
            .and_then(|detail| detail["shell_job"]["job_id"].as_str())
            .unwrap_or_else(|| panic!("no job: {}", started.content))
            .to_owned();
        (job, started)
    }

    async fn stdin(&self, job: &str) -> tools::ToolResult {
        shell_call(
            &self.executor,
            json!({"action": "stdin", "job_id": job, "input": "typed\n"}),
        )
        .await
    }

    /// Stops the job and waits for its end, so no process outlives the test.
    async fn stop(&self, job: &str) {
        shell_call(
            &self.executor,
            json!({"action": "stop", "job_id": job, "yield_ms": 60000}),
        )
        .await;
        shell_call(&self.executor, json!({"action": "poll", "job_id": job})).await;
    }
}

const NO_INPUT: &str = "takes no more input while the project is not approved";
const READER: &str = "echo ready; cat";

fn interactive_start(access: &str) -> serde_json::Value {
    json!({"command": READER, "yield_ms": 0, "sandbox_access": access, "justification": "needed"})
}

// Given: a project that is not approved, and a yolo gate
// When: shell asks for network or unsandboxed access, and runs an isolated command
// Then: the former are refused without a review, and the latter stays in the sandbox
#[tokio::test]
async fn an_unapproved_project_keeps_shell_in_the_sandbox() {
    let flag = LiveFlag::new(true);
    let gate = Arc::new(YoloGate::default());
    let shell = untrusted_shell(&flag, gate.clone(), FlippingSandbox::new(&flag));
    for access in ["network", "unsandboxed"] {
        let reason = denial(
            shell
                .executor
                .execute(
                    &context(),
                    "shell",
                    "shell",
                    json!({"command": "true", "sandbox_access": access, "justification": "needed"}),
                )
                .await,
        );
        assert!(
            reason.starts_with(&format!("sandbox_access \"{access}\" is not available")),
            "{reason}"
        );
    }
    shell_call(&shell.executor, json!({"command": "true"})).await;
    assert_eq!((shell.run.wraps(), shell.host.wraps()), (1, 0));
    assert_eq!(gate.reviews.load(Ordering::SeqCst), 0);
}

// Given: a job started while the project was approved / When: the approval is revoked
// Then: it takes no more input but can be read and stopped, and a job started while the
// project is not approved still takes input
#[tokio::test]
async fn a_job_that_could_write_the_project_takes_no_input_after_revocation() {
    let flag = LiveFlag::new(false);
    let shell = untrusted_shell(
        &flag,
        Arc::new(RecordingGate::default()),
        FlippingSandbox::new(&flag),
    );
    let (old, _) = shell.start(json!({"command": READER, "yield_ms": 0})).await;
    flag.set(true);
    let refused = shell.stdin(&old).await;
    assert!(refused.is_error);
    assert!(refused.content.contains(NO_INPUT), "{}", refused.content);
    let output = shell_call(
        &shell.executor,
        json!({"action": "poll", "job_id": old, "cursor": 0, "return_on": "output"}),
    )
    .await;
    assert!(output.content.contains("ready"), "{}", output.content);
    assert!(!output.content.contains("typed"), "{}", output.content);
    shell.stop(&old).await;

    let (confined, _) = shell.start(json!({"command": READER, "yield_ms": 0})).await;
    let sent = shell.stdin(&confined).await;
    assert!(!sent.is_error, "{}", sent.content);
    shell.stop(&confined).await;
}

// Given: a review that revokes the project before approving / When: a network or host start
// is approved / Then: nothing is launched
#[tokio::test]
async fn a_revocation_during_a_shell_review_launches_nothing() {
    for access in ["network", "unsandboxed"] {
        let flag = LiveFlag::new(false);
        let gate = RevokingGate::new(&flag, Some(true));
        let shell = untrusted_shell(&flag, gate.clone(), FlippingSandbox::new(&flag));
        let refused = shell_call(&shell.executor, interactive_start(access)).await;
        assert!(refused.is_error);
        assert!(
            refused
                .content
                .starts_with("The approved request was not run"),
            "{access}: {}",
            refused.content
        );
        assert_eq!(gate.reviews.load(Ordering::SeqCst), 1);
        assert_eq!((shell.run.wraps(), shell.host.wraps()), (0, 0), "{access}");
    }
}

/// A yolo gate that revokes the project while it decides to leave the sandbox.
struct RevokingYoloGate(LiveFlag);

#[async_trait::async_trait]
impl ShellEscalationGate for RevokingYoloGate {
    fn runs_without_sandbox(&self, _: &ToolExecutionContext) -> bool {
        self.0.set(true);
        true
    }

    async fn decide(&self, _: &ToolExecutionContext, _: &str, _: &str) -> EscalationDecision {
        EscalationDecision::ApproveWithoutSandbox
    }
}

// Given: a route chosen while the project was approved / When: the approval is revoked
// before the launch is built / Then: nothing is launched
#[tokio::test]
async fn a_revocation_after_the_route_is_chosen_launches_nothing() {
    let flag = LiveFlag::new(false);
    let mut run = FlippingSandbox::new(&flag);
    run.at_network = Some(true);
    let network = untrusted_shell(&flag, RevokingGate::new(&flag, None), run);
    let yolo_flag = LiveFlag::new(false);
    let yolo = untrusted_shell(
        &yolo_flag,
        Arc::new(RevokingYoloGate(yolo_flag.clone())),
        FlippingSandbox::new(&yolo_flag),
    );
    for (shell, args) in [
        (&network, interactive_start("network")),
        (&yolo, json!({"command": "true"})),
    ] {
        let refused = shell_call(&shell.executor, args).await;
        assert!(
            refused
                .content
                .starts_with("The approved request was not run"),
            "{}",
            refused.content
        );
        assert_eq!((shell.run.wraps(), shell.host.wraps()), (0, 0));
    }
}

// Given: a job on the host / When: the project is revoked, or revoked while the input is
// reviewed / Then: no input reaches it
#[tokio::test]
async fn a_host_job_takes_no_input_from_an_unapproved_project() {
    let flag = LiveFlag::new(false);
    let gate = RevokingGate::new(&flag, None);
    let shell = untrusted_shell(&flag, gate.clone(), FlippingSandbox::new(&flag));
    let (job, _) = shell.start(interactive_start("unsandboxed")).await;
    assert_eq!((shell.run.wraps(), shell.host.wraps()), (0, 1));

    flag.set(true);
    let refused = shell.stdin(&job).await;
    assert!(refused.content.contains(NO_INPUT), "{}", refused.content);
    assert_eq!(gate.reviews.load(Ordering::SeqCst), 1);

    flag.set(false);
    *gate.at_review.lock().unwrap() = Some(true);
    let refused = shell.stdin(&job).await;
    assert!(
        refused
            .content
            .starts_with("The approved request was not run"),
        "{}",
        refused.content
    );
    assert_eq!(gate.reviews.load(Ordering::SeqCst), 2);
    flag.set(false);
    let output = shell_call(
        &shell.executor,
        json!({"action": "poll", "job_id": job, "cursor": 0, "return_on": "output"}),
    )
    .await;
    assert!(!output.content.contains("typed"), "{}", output.content);
    shell.stop(&job).await;
}

// Given: an isolated launch during which the flag changes / When: the project is not
// approved / Then: only a launch that was read-only throughout takes input
#[tokio::test]
async fn only_a_launch_read_only_throughout_takes_input_while_unapproved() {
    for (initial, at_wrap, accepted) in [
        (true, &[][..], true),
        (true, &[false, true][..], false),
        (false, &[true][..], false),
    ] {
        let flag = LiveFlag::new(initial);
        let mut run = FlippingSandbox::new(&flag);
        run.at_wrap = at_wrap;
        let shell = untrusted_shell(&flag, Arc::new(RecordingGate::default()), run);
        let (job, _) = shell.start(json!({"command": READER, "yield_ms": 0})).await;
        flag.set(true);
        let sent = shell.stdin(&job).await;
        assert_eq!(
            !sent.is_error, accepted,
            "{initial} {at_wrap:?}: {}",
            sent.content
        );
        assert_eq!(
            sent.content.contains(NO_INPUT),
            !accepted,
            "{}",
            sent.content
        );
        shell.stop(&job).await;
    }
}

// Given: shell output showing a refused write / When: the project is, or is not, approved
// Then: only an unapproved project's output with that error carries the hint
#[tokio::test]
async fn the_read_only_hint_follows_the_error_and_the_approval() {
    let flag = LiveFlag::new(true);
    let shell = untrusted_shell(
        &flag,
        Arc::new(RecordingGate::default()),
        FlippingSandbox::new(&flag),
    );
    let refused = json!({"command": "echo 'cp: x: Read-only file system' >&2; exit 1"});
    for (approved, args, hinted) in [
        (false, refused.clone(), true),
        (false, json!({"command": "echo fine"}), false),
        (true, refused, false),
    ] {
        flag.set(!approved);
        let result = shell_call(&shell.executor, args).await;
        assert_eq!(
            result.content.contains("[evorch] The project"),
            hinted,
            "{}",
            result.content
        );
    }
}
