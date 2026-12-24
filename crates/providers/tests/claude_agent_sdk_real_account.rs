//! The real-account check of ADR 0053 step 6, run by hand on a Mac with the owner's approval: the
//! product's sign-in, one short turn and a token refresh, all against the official hosts inside
//! the product sandbox, then no process of any launch left and the child area empty.
//!
//! It never prints or keeps a credential or an account identifier. The authorization URL is
//! written to `$EVORCH_REAL_ACCOUNT_DIR/url` for the owner to open; the code the page shows is read
//! from `$EVORCH_REAL_ACCOUNT_DIR/code` and removed at once. The managed profile lives in a private
//! directory below `/private/tmp` that is removed at the end, credential included. Without
//! `EVORCH_REAL_ACCOUNT_DIR` the test does nothing: it is not part of any CI job.

#![cfg(target_os = "macos")]

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use providers::{
    ChatRequest, ContentBlock, Message, ObservationContext, ProviderAuth, ProviderClient, Role,
    ToolSpec,
    provider::claude_agent_sdk::{
        AccountId, BridgeBundle, ClaudeAgentSdkClient, HostProc, ManagedProfile, ProcSource,
        SdkLaunch, SdkSettings, SignInAttempt, SignInConfig, install_host_services, managed_root,
        release_run, wait_retired,
    },
};
use sandbox::SpawnLedger;

const RUN: &str = "real-account-check";
const CODE_WAIT_MINUTES: u64 = 30;

/// How long the owner has to give the code: `EVORCH_REAL_ACCOUNT_WAIT_MINUTES`, or 30 minutes.
fn code_wait() -> Duration {
    let minutes = std::env::var("EVORCH_REAL_ACCOUNT_WAIT_MINUTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(CODE_WAIT_MINUTES);
    Duration::from_secs(minutes * 60)
}

fn bundle_dir() -> PathBuf {
    PathBuf::from(
        std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE")
            .expect("EVORCH_CLAUDE_AGENT_SDK_BUNDLE must name the darwin bundle"),
    )
}

fn table() -> BTreeSet<(u32, u64)> {
    HostProc
        .pids()
        .unwrap()
        .into_iter()
        .filter_map(|pid| Some((pid, HostProc.stat(pid).ok()??.start)))
        .collect()
}

/// The processes that appeared after `baseline` and run the bundle's programs, the launcher or
/// `sandbox-exec`.
fn launched_since(baseline: &BTreeSet<(u32, u64)>) -> Vec<u32> {
    let bundle = bundle_dir().to_string_lossy().into_owned();
    table()
        .difference(baseline)
        .filter(|(pid, _)| {
            let out = std::process::Command::new("ps")
                .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let command = String::from_utf8_lossy(&out.stdout);
            command.contains(&bundle)
                || command.contains("/launcher-")
                || command.starts_with("/usr/bin/sandbox-exec")
        })
        .map(|(pid, _)| *pid)
        .collect()
}

/// The entries of every directory of the child area (the shared working directory and each
/// launch's HOME and TMPDIR), by path. Earlier runs on the same machine may have left some, so
/// the check compares against the set taken before the sign-in.
fn child_area_entries() -> BTreeSet<PathBuf> {
    let uid = String::from_utf8(
        std::process::Command::new("id")
            .arg("-u")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let base = PathBuf::from(format!("/private/tmp/evorch-cw-{}", uid.trim()));
    let mut dirs = vec![base.join("work")];
    for key in std::fs::read_dir(&base).into_iter().flatten().flatten() {
        if key.file_name() != "work" {
            dirs.push(key.path().join("h"));
            dirs.push(key.path().join("t"));
        }
    }
    dirs.iter()
        .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten())
        .map(|entry| entry.path())
        .collect()
}

/// The credential file's access token and expiry, kept in memory only.
fn credential(store: &Path) -> (String, i64) {
    let file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.join(".credentials.json")).unwrap()).unwrap();
    let oauth = &file["claudeAiOauth"];
    (
        oauth["accessToken"].as_str().unwrap_or_default().to_owned(),
        oauth["expiresAt"].as_i64().unwrap_or_default(),
    )
}

/// Marks the stored credential expired, as the clock would, so that the next start refreshes it.
fn expire(store: &Path) {
    let path = store.join(".credentials.json");
    let mut file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    file["claudeAiOauth"]["expiresAt"] = serde_json::json!(1_000);
    let temporary = store.join(".credentials.json.expire");
    std::fs::write(&temporary, file.to_string()).unwrap();
    std::fs::set_permissions(
        &temporary,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    std::fs::rename(&temporary, &path).unwrap();
}

fn now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

async fn wait_for_code(exchange: &Path) -> String {
    let file = exchange.join("code");
    let deadline = Instant::now() + code_wait();
    loop {
        if let Ok(code) = std::fs::read_to_string(&file) {
            std::fs::remove_file(&file).unwrap();
            let code = code.trim().to_owned();
            if !code.is_empty() {
                return code;
            }
        }
        assert!(Instant::now() < deadline, "no code was given in time");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Removes the authorize URL from the exchange directory when the check ends, passed or not.
struct UrlFile(PathBuf);

impl Drop for UrlFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn step(text: &str) {
    println!("STEP {text}");
}

fn turn(model: &str) -> ChatRequest {
    let text = |role, text: &str| Message {
        role,
        content: vec![ContentBlock::Text { text: text.into() }],
    };
    ChatRequest {
        sdk_boundary: None,
        responses_replay: None,
        model: model.into(),
        messages: vec![
            text(Role::System, "Answer with the single word OK."),
            text(Role::User, "OK?"),
        ],
        tools: vec![ToolSpec {
            name: "read".into(),
            description: "Reads a file. Not needed for this answer.".into(),
            description_overridden: false,
            codex_nullable_closed_v1: false,
            input_schema: serde_json::json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        }],
        temperature: None,
        max_tokens: Some(16),
        reasoning_effort: None,
        service_tier: None,
        access_program: None,
        output_schema: None,
        tool_choice: None,
        observation: Some(ObservationContext {
            run_id: RUN.into(),
            ..Default::default()
        }),
    }
}

// Given: the owner's approval, the darwin bundle, and an exchange directory the owner can reach
// When: the product signs in (the owner opens the page and gives the code), the stored credential
//       is marked expired, and one short turn is sent, which refreshes it first
// Then: the sign-in proves an account, the turn is answered, the credential was refreshed, and
//       after the run is released no process of any launch is left and the child area is empty
#[ignore = "the real-account check of ADR 0053 step 6; by hand, with the owner's approval"]
#[tokio::test(flavor = "multi_thread")]
async fn the_real_account_signs_in_runs_a_turn_and_refreshes_inside_the_sandbox() {
    let Some(exchange) = std::env::var_os("EVORCH_REAL_ACCOUNT_DIR").map(PathBuf::from) else {
        eprintln!("EVORCH_REAL_ACCOUNT_DIR is not set: nothing to do");
        return;
    };
    let baseline = table();
    let area_before = child_area_entries();
    let root = tempfile::Builder::new()
        .prefix("evra")
        .tempdir_in("/private/tmp")
        .unwrap();
    let config_dir = root.path().join("cfg");
    std::fs::create_dir(&config_dir).unwrap();
    let ledger = SpawnLedger::new();
    install_host_services(ledger.clone(), &root.path().join("sdk")).unwrap();
    let bundle = BridgeBundle::open(&bundle_dir()).unwrap();

    let config = SignInConfig::new(bundle, managed_root(&config_dir), ledger.clone());
    let mut attempt = SignInAttempt::begin(config)
        .await
        .expect("the login shows its page");
    let url_file = UrlFile(exchange.join("url"));
    std::fs::write(&url_file.0, attempt.url()).unwrap();
    step("url written; waiting for the code");
    let code = wait_for_code(&exchange).await;
    attempt
        .exchange(&code)
        .await
        .expect("the code is exchanged");
    step("code exchanged");
    let checked = attempt.check().await.expect("the account check");
    step(&format!(
        "account proven; {} models offered",
        checked.models.len()
    ));
    let model = checked
        .models
        .iter()
        .find(|model| model.contains("haiku"))
        .or_else(|| checked.models.first())
        .cloned()
        .expect("a model");
    let proven = attempt.prove(checked).await.expect("the sign-in is kept");
    let account: AccountId = proven.account().clone();
    let profile = ManagedProfile::locate(&config_dir, "claude");
    proven.commit_into(&profile).expect("the sign-in is saved");
    let store = profile.store();
    assert!(
        launched_since(&baseline).is_empty(),
        "the sign-in left a process"
    );
    step("sign-in saved; no process left");

    let (before, _) = credential(&store);
    expire(&store);
    let settings = SdkSettings {
        profile: "claude".into(),
        account_id: account.as_str().to_owned(),
        models: vec![model.clone()],
        bundle_dir: bundle_dir(),
        launch: SdkLaunch::Live {
            store: store.clone(),
            expected: account.clone(),
        },
    };
    let client = ClaudeAgentSdkClient::new(settings, None);
    let auth = ProviderAuth::new(account.as_str());
    let answer = client.send(&auth, &turn(&model)).await.expect("the turn");
    let answered = answer
        .message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text { text } if !text.trim().is_empty()));
    step(&format!(
        "turn answered: {answered}; input tokens {}, output tokens {}",
        answer.usage.input_tokens, answer.usage.output_tokens
    ));
    let (after, expires) = credential(&store);
    step(&format!(
        "credential refreshed: {}; expiry in the future: {}",
        after != before && !after.is_empty(),
        expires > now_ms()
    ));

    release_run(RUN);
    wait_retired().await;
    let deadline = Instant::now() + Duration::from_secs(15);
    while !launched_since(&baseline).is_empty() {
        assert!(Instant::now() < deadline, "a process of the run is left");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    step("run released; no process left");
    let left: Vec<PathBuf> = child_area_entries()
        .difference(&area_before)
        .cloned()
        .collect();
    step(&format!(
        "child area entries left by this run: {}",
        left.len()
    ));

    root.close()
        .expect("the temporary profile (credential and binding) is removed");
    step("temporary profile removed");
    drop(url_file);
    assert!(
        !exchange.join("url").exists(),
        "the authorize URL is removed"
    );
    step("authorize URL removed");
    assert!(answered);
    assert!(after != before && expires > now_ms());
    assert!(left.is_empty(), "{left:?}");
}
