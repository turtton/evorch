use super::*;
use std::path::Path;
use tools::tools::shell_escalation::{ShellAccess, ShellExecutionContext};

struct Gate {
    calls: Mutex<Vec<String>>,
    ledger: SpawnLedger,
}

#[async_trait::async_trait]
impl ShellEscalationGate for Gate {
    async fn decide(&self, _: &ToolExecutionContext, _: &str, _: &str) -> EscalationDecision {
        panic!("access context required")
    }

    async fn decide_execution(
        &self,
        _: &ToolExecutionContext,
        command: &str,
        justification: &str,
        execution: ShellExecutionContext<'_>,
    ) -> EscalationDecision {
        assert_eq!(execution.access, ShellAccess::Network);
        assert_eq!(execution.workspace_root, execution.cwd);
        self.calls.lock().unwrap().push(command.to_owned());
        if justification == "close admission" {
            self.ledger.close_fence();
            EscalationDecision::Approve
        } else {
            EscalationDecision::Deny {
                reason: "network fixture refused".into(),
            }
        }
    }
}

pub(super) async fn approval_does_not_authorize_a_process(project: &Path) {
    let ledger = SpawnLedger::new();
    let sandbox = platform::detect_owned(SandboxConfig::new(project.into()), &ledger).unwrap();
    let shell = Shell::new(sandbox)
        .with_default_cwd(project.into())
        .with_spawn_ledger(ledger.clone());
    let gate = Arc::new(Gate {
        calls: Mutex::default(),
        ledger: ledger.clone(),
    });
    shell.set_shell_escalation(gate.clone(), composition::unsandboxed());

    let call = |command: &str, reason: &str| {
        json!({
            "command": command, "sandbox_access":"network", "justification":reason
        })
    };
    let reviewed = "curl --head https://example.org/metadata";
    let query = r#"curl "https://example.org/items?q=Public&limit=3""#;
    for bad in [
        "curl https://example.org/items?q=Public",
        r#"curl "https://example.org/items?q=1&q=2""#,
        r#"curl "https://example.org/items?q=Public" & dir"#,
        "cmd.exe",
        "curl https://127.0.0.1/",
        "curl -K file",
        "curl https://example.org | sort",
    ] {
        assert!(shell.execute(call(bad, "reject")).await.unwrap().is_error);
    }
    assert!(shell.execute(call(reviewed, "")).await.unwrap().is_error);
    assert!(gate.calls.lock().unwrap().is_empty());

    let result = shell.execute(call(reviewed, "reject")).await.unwrap();
    assert!(result.is_error && result.content.contains("network fixture refused"));
    assert_eq!(gate.calls.lock().unwrap().as_slice(), &[reviewed]);
    let result = shell.execute(call(query, "reject")).await.unwrap();
    assert!(result.is_error && result.content.contains("network fixture refused"));
    assert_eq!(gate.calls.lock().unwrap().as_slice(), &[reviewed, query]);
    assert!(shell.execute(call(query, "close admission")).await.is_err());
    assert_eq!(
        gate.calls.lock().unwrap().as_slice(),
        &[reviewed, query, query]
    );
    ledger.join_workers().await.unwrap();
    assert_eq!(ledger.child_stats().registered, 0);
}
