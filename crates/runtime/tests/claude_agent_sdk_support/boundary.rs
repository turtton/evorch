//! Launch the G1 observation client with the product inference sandbox and ledger.
//! This uses the real pinned SDK but deliberately bypasses the text-only product
//! bridge protocol. A result here says nothing about whether the host can reach it.
use super::{HOST_TOOL_DESCRIPTION, MODEL, PNG, bundle_dir, host_tool_schema, huge_png, mock};
use base64::{Engine, engine::general_purpose::STANDARD};
use providers::provider::claude_agent_sdk::{BridgeBundle, MAX_FRAME_BYTES};
use sandbox::{
    ChildKind, SpawnLedger,
    egress::{EgressPolicy, EgressRelay},
    inference::*,
    owned::OwnedChild,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, process::Stdio, sync::Arc};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};

pub const OPUS: &str = "claude-opus-4-6";
pub const OLD_PROMPT: &str = "G1 host base. Model preset: OLD-SONNET.";
pub const NEW_PROMPT: &str = "G1 host base. Model preset: NEW-OPUS.";

pub struct Observation {
    pub trace: Vec<Value>,
    pub wire: Vec<mock::Recorded>,
    pub checkpoints: Vec<(String, usize)>,
}

pub async fn observe(mode: &str, budget: usize) -> Observation {
    let mock = mock::Mock::start().await;
    let dir = test_socket_dir::SplitDir::new();
    let ca = dir.sockets().join("ca.pem");
    let config = dir.sockets().join("config");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let addr = mock.addr; // No DNS, and no other possible target.
    let relay = EgressRelay::start(
        dir.sockets().join("e.sock"),
        EgressPolicy::anthropic_inference(),
        Arc::new(move |_, _| Box::pin(TcpStream::connect(addr))),
    )
    .unwrap();
    let ledger = SpawnLedger::new();
    let root = bundle_dir();
    let bundle = BridgeBundle::open_trusted(&root).unwrap();
    bundle.verify_cli().unwrap();
    let pin: Value = serde_json::from_slice(include_bytes!(
        "../../../../sidecars/claude-agent-sdk/pin.json"
    ))
    .unwrap();
    let sdk = std::fs::read(
        bundle
            .entry()
            .parent()
            .unwrap()
            .join("node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs"),
    )
    .unwrap();
    let sdk_sha = format!("{:x}", Sha256::digest(sdk));
    assert_eq!(sdk_sha, pin["sdk"]["sdkMjsSha256"]);
    assert_eq!(bundle.sdk_version(), pin["sdk"]["version"]);
    assert_eq!(
        bundle.claude_code_version(),
        pin["sdk"]["claudeCodeVersion"]
    );
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(root.join("bundle.json")).unwrap()).unwrap();
    assert_eq!(
        manifest["cli_sha256"],
        pin["platforms"]["x86_64-linux"]["cliSha256"]
    );

    let mut sandbox = InferenceSandbox::detect(
        bundle.ro_paths().to_vec(),
        Some(bundle.loader().to_path_buf()),
        config,
        relay.socket_path().to_path_buf(),
        Some(&ledger),
    )
    .unwrap()
    .with_ro_file(ca, PathBuf::from("/ca/trusted.pem"))
    .unwrap();
    if mode == "large-image" {
        let large = dir.sockets().join("large.png");
        let data = huge_png();
        assert!(data.len() <= 3_932_160);
        assert!(STANDARD.encode(&data).len() > MAX_FRAME_BYTES);
        std::fs::write(&large, data).unwrap();
        sandbox = sandbox
            .with_ro_file(large, PathBuf::from("/large.png"))
            .unwrap();
    }
    let spec = json!({"mode": mode, "entry": bundle.entry(), "cli": bundle.cli(), "library_path": bundle.library_path(),
        "relay": SANDBOX_RELAY_SOCKET, "home": SANDBOX_HOME, "work": SANDBOX_WORK, "config": SANDBOX_CONFIG_DIR, "tmp": SANDBOX_TMP,
        "sonnet": MODEL, "opus": OPUS, "old_prompt": OLD_PROMPT, "new_prompt": NEW_PROMPT, "png": PNG,
        "tool_description": HOST_TOOL_DESCRIPTION, "tool_schema": host_tool_schema()});
    let mut command = sandbox.command(
        bundle.node(),
        &[
            "--input-type=module".into(),
            "-e".into(),
            include_str!("boundary_probe.mjs").into(),
            spec.to_string(),
        ],
        &[
            ("NODE_EXTRA_CA_CERTS".into(), "/ca/trusted.pem".into()),
            ("HOME".into(), SANDBOX_HOME.into()),
            ("TMPDIR".into(), SANDBOX_TMP.into()),
        ],
    );
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = OwnedChild::spawn_blocking(
        Some(ledger.clone()),
        ChildKind::ClaudeAgentSdk,
        None,
        command,
    )
    .await
    .unwrap();
    let mut stdin = child.take_stdin().unwrap();
    let mut stdout = BufReader::new(child.take_stdout().unwrap()).lines();
    let mut stderr = child.take_stderr().unwrap();
    let mut err = String::new();
    let mut checkpoints = Vec::new();
    let read_trace = async {
        let mut trace = String::new();
        while let Some(line) = stdout.next_line().await? {
            let msg: Value = serde_json::from_str(&line)?;
            if let Some(name) = msg["checkpoint"].as_str() {
                let count = mock.requests().len();
                checkpoints.push((name.to_owned(), count));
                stdin.write_all(b"{}\n").await?;
            } else {
                trace = line;
            }
        }
        Ok::<_, std::io::Error>(trace)
    };
    let (out, status) = tokio::select! {
        biased;
        () = mock.wait_requests(budget + 1) => {
            child.kill().unwrap();
            child.wait().await.unwrap();
            panic!("{mode}: exceeded budget of {budget} Messages requests");
        }
        result = async {
            let (trace, _, status) = tokio::try_join!(read_trace, stderr.read_to_string(&mut err), child.wait()).unwrap();
            (trace, status)
        } => result,
    };
    ledger.reap_all_children().await.unwrap();
    let stats = ledger.child_stats();
    assert_eq!(stats.unconfirmed, 0);
    assert_eq!(stats.reaped, stats.registered);
    let wire = mock.requests();
    let summary: Vec<_> = wire.iter().map(summarize_wire).collect();
    eprintln!(
        "{mode}: SDK={} sha256={sdk_sha}; CLI={} sha256={}; Node={}
SDK trace: {out}
Wire counts at checkpoints: {checkpoints:?}
Messages: {}
Other HTTP: {:?}",
        bundle.sdk_version(),
        bundle.claude_code_version(),
        manifest["cli_sha256"],
        bundle.node_version(),
        json!(summary),
        mock.other_paths()
    );
    assert!(status.success(), "{mode}: {status}: {err}");
    assert!(wire.len() <= budget);
    assert!(
        wire.iter().all(|r| !r.body.is_null()),
        "header without body"
    );
    let evidence: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(evidence["node"], format!("v{}", bundle.node_version()));
    assert_eq!(evidence["isolation"]["ok"], true);
    Observation {
        trace: evidence["trace"].as_array().unwrap().clone(),
        wire,
        checkpoints,
    }
}

fn summarize_wire(request: &mock::Recorded) -> Value {
    fn shape(value: &Value) -> Value {
        match value {
            Value::Array(items) => Value::Array(items.iter().map(shape).collect()),
            Value::Object(map) if value["type"] == "image" => {
                let data = STANDARD
                    .decode(value["source"]["data"].as_str().unwrap())
                    .unwrap();
                json!({"type": "image", "mime": map["source"]["media_type"], "bytes": data.len(),
                    "sha256": format!("{:x}", Sha256::digest(&data))})
            }
            Value::Object(map) => Value::Object(
                map.iter()
                    .filter(|(k, _)| *k != "cache_control")
                    .map(|(k, v)| (k.clone(), shape(v)))
                    .collect(),
            ),
            Value::String(text) if text.len() > 256 => {
                json!({"start": text.chars().take(200).collect::<String>(),
                "bytes": text.len(), "sha256": format!("{:x}", Sha256::digest(text))})
            }
            _ => value.clone(),
        }
    }
    json!({ "model": request.model, "stream": request.body["stream"], "prompt_bytes": request.prompt_bytes, "cached_bytes": request.cached_bytes,
        "system": shape(&request.body["system"]), "tools": shape(&request.body["tools"]), "messages": shape(&request.body["messages"]) })
}
