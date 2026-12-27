//! T6: the tools of an environment, and what is refused.

use std::fs;

use remote_exec::protocol::{Outcome, RejectReason, State};
use serde_json::{Value, json};

use crate::support::{Client, Env, id};

#[tokio::test]
async fn t06_each_offered_tool_runs_in_the_checkout() {
    let env = Env::new().await;
    let checkout = env.checkout();
    let mut client = env.client().await;

    client
        .ok(
            "write",
            json!({"path": "src.rs", "content": "fn first() {}\n"}),
        )
        .await;
    assert_eq!(
        fs::read_to_string(checkout.join("src.rs")).unwrap(),
        "fn first() {}\n"
    );
    let read = client.ok("read", json!({"path": "src.rs"})).await;
    assert!(read.content.contains("fn first"));
    assert_eq!(read.detail.unwrap()["truncated"], false);
    client
        .ok(
            "edit",
            json!({"path": "src.rs", "old_string": "first", "new_string": "second"}),
        )
        .await;
    client
        .ok(
            "apply_patch",
            json!({"input": "*** Begin Patch\n*** Add File: added.txt\n+added\n*** End Patch\n"}),
        )
        .await;
    assert_eq!(
        fs::read_to_string(checkout.join("added.txt")).unwrap(),
        "added\n"
    );
    let found = client
        .ok("grep", json!({"pattern": "second", "path": "."}))
        .await;
    assert!(found.content.contains("src.rs"), "{}", found.content);
    let symbols = client.ok("code_symbols", json!({"path": "src.rs"})).await;
    assert!(symbols.content.contains("second"), "{}", symbols.content);
    let init = client
        .ok("shell", json!({"command": "git init -q && git add src.rs"}))
        .await;
    assert!(init.content.contains("exit_code: 0"));
    fs::write(checkout.join("src.rs"), "fn third() {}\n").unwrap();
    let diff = client.ok("git_diff", json!({})).await;
    assert!(diff.content.contains("+fn third"), "{}", diff.content);
}

#[tokio::test]
async fn t06_a_long_output_is_kept_in_the_environment_and_whole_only_for_a_child_call() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let long = json!({"command": "seq 1 5000"});

    let top = client.ok("shell", long.clone()).await;
    assert!(top.whole_text.is_none());
    let detail = top.detail.unwrap();
    assert_eq!(detail["shell"]["exit_code"], 0);
    let path = detail["output_artifact"]["path"].as_str().unwrap();
    assert!(
        std::path::Path::new(path).starts_with(env.root().join(".evorch/output")),
        "{path}"
    );
    assert_eq!(detail["output_artifact"].as_object().unwrap().len(), 1);
    let kept = client.ok("read", json!({"path": path, "limit": 3})).await;
    assert!(kept.content.contains("1\n2"), "{}", kept.content);

    let child = id();
    client
        .call_as(&child, "shell", long, Some("parent-call"))
        .await;
    let Outcome::Completed { result, .. } = client.outcome(&child).await else {
        panic!("the child call did not complete");
    };
    assert!(result.whole_text.unwrap().ends_with("4999\n5000\n"));
}

#[tokio::test]
async fn t06_a_requested_sandbox_access_changes_nothing_and_asks_for_no_review() {
    let env = Env::new().await;
    let mut client = env.client().await;
    fs::write(env.checkout().join("file"), "content\n").unwrap();
    for access in ["isolated", "network", "unsandboxed"] {
        for justification in [None, Some("because")] {
            let mut args = json!({"command": "echo ran", "sandbox_access": access});
            if let Some(reason) = justification {
                args["justification"] = reason.into();
            }
            let result = client.ok("shell", args).await;
            assert!(result.content.contains("ran"), "{access}");
        }
        let read = client
            .ok("read", json!({"path": "file", "sandbox_access": access}))
            .await;
        assert!(read.content.contains("content"), "{access}");
    }
}

#[tokio::test]
async fn t06_run_js_and_background_operations_are_rejected_without_a_record() {
    let env = Env::new().await;
    let mut client: Client = env.client().await;
    let cases: [(&str, Value, RejectReason); 5] = [
        ("run_js", json!({"code": "1"}), RejectReason::Tool),
        ("web_fetch", json!({"url": "x"}), RejectReason::Tool),
        (
            "shell",
            json!({"command": "echo", "yield_ms": 0}),
            RejectReason::Operation,
        ),
        (
            "shell",
            json!({"action": "poll", "job_id": "job-1"}),
            RejectReason::Operation,
        ),
        (
            "shell",
            json!({"action": "stop", "job_id": "job-1"}),
            RejectReason::Operation,
        ),
    ];
    for (tool, args, reason) in cases {
        let call = client.call(tool, args).await;
        assert_eq!(
            client.outcome(&call).await,
            Outcome::Rejected { reason },
            "{tool}"
        );
        assert_eq!(client.query(&call).await, State::NoRecord);
    }
    // A schema error is the tool's own answer, not a refusal.
    let (_, result) = client.run("read", json!({"nonsense": true})).await;
    assert!(result.is_error);
}
