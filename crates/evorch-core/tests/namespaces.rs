//! The real core process and the typed namespaces: a protocol version 1
//! client is refused at the handshake, only implemented capabilities are
//! offered, and nothing outside the namespace table gets through.

/// An operation no namespace has or will have, so these checks stay true when
/// a reserved namespace is implemented.
const NO_SUCH_OPERATION: &str = "no_such_operation";

use serde_json::{Value, json};
use std::{
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    process::Stdio,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};
use workbench_protocol::{
    ErrorCode,
    envelope::{ReplyResult, ServerFrame},
    handshake::{
        BuildInfo, Capability, ClientHello, HandshakeReply, ProtocolVersion, RecommendedAction,
        RejectReason,
    },
    ids::{CapabilityName, ClientId},
    namespaces::{NAMESPACES, NamespaceStatus},
};

async fn exchange(stream: &mut UnixStream, value: &impl serde::Serialize) -> Value {
    let bytes = workbench_protocol::framing::encode_frame(value, 1024 * 1024).unwrap();
    stream.write_all(&bytes).await.unwrap();
    let len = stream.read_u32().await.unwrap();
    assert!(len <= 1024 * 1024);
    let mut bytes = vec![0; len as usize];
    stream.read_exact(&mut bytes).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn hello(versions: &[ProtocolVersion], required: &[&str]) -> ClientHello {
    ClientHello {
        supported_versions: versions.to_vec(),
        required_capabilities: required
            .iter()
            .map(|name| CapabilityName::new(*name).unwrap())
            .collect(),
        optional_capabilities: Vec::new(),
        client_build: BuildInfo {
            name: "test".into(),
            version: "1".into(),
            revision: None,
        },
        client_instance_id: ClientId::new("namespaces").unwrap(),
        desired_core: None,
        local_surface: None,
    }
}

async fn connect(socket: &str, hello: &ClientHello) -> (UnixStream, HandshakeReply) {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    let reply = exchange(&mut stream, hello).await;
    (stream, serde_json::from_value(reply).unwrap())
}

fn request(kind: &str, payload: Value) -> Value {
    json!({"request_id": "req-ns", "session_id": "sess-ns", "kind": kind, "payload": payload})
}

async fn error_code(stream: &mut UnixStream, request: Value) -> ErrorCode {
    let ServerFrame::Reply(reply) =
        serde_json::from_value(exchange(stream, &request).await).unwrap()
    else {
        panic!("expected a reply");
    };
    let ReplyResult::Error(error) = reply.result else {
        panic!("the request was accepted: {request}");
    };
    error.code
}

#[tokio::test]
#[cfg_attr(not(target_os = "linux"), ignore = "a planned restart needs Linux")]
async fn a_version_1_client_is_refused_and_only_implemented_capabilities_are_offered() {
    let dir = test_socket_dir::SplitDir::new();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    // Namespace compatibility is independent of idle policy: Web enabled alone
    // will no longer retain the core in stage 18a, so leave time for admission.
    std::fs::write(
        dir.path().join("config.toml"),
        "[web]\nport = 0\n[core]\nidle_grace_secs = 3600\n",
    )
    .unwrap();
    let executable = std::env::var_os("CARGO_BIN_EXE_evorch-core").unwrap();
    let mut child = tokio::process::Command::new(&executable)
        .args([
            "--config-dir",
            dir.path().to_str().unwrap(),
            "--foreground",
            "--web",
        ])
        .env("XDG_STATE_HOME", dir.sockets().join("state"))
        .env("XDG_RUNTIME_DIR", dir.sockets())
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            test_support::absent_user_bus(dir.sockets()),
        )
        .current_dir(dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready: Value =
        serde_json::from_str(&lines.next_line().await.unwrap().expect("readiness line")).unwrap();
    let socket = ready["socket"].as_str().unwrap().to_owned();
    let root = format!("http://{}", ready["web"].as_str().unwrap());

    // A client of an earlier version (the one before this build's included) is told so; the
    // core does not speak down to it.
    for earlier in [
        ProtocolVersion(1),
        ProtocolVersion(ProtocolVersion::CURRENT.0 - 1),
    ] {
        let (_, reply) = connect(&socket, &hello(&[earlier], &[])).await;
        let HandshakeReply::Rejected(rejected) = reply else {
            panic!("a version {} client was accepted", earlier.0);
        };
        assert_eq!(rejected.reason, RejectReason::UnsupportedVersion);
        assert_eq!(
            rejected.recommended_action,
            RecommendedAction::UpgradeClient
        );
        assert_eq!(rejected.supported_versions, [ProtocolVersion::CURRENT]);
    }

    // What the core offers is the explicit implemented set; safe restart is in it
    // now that the restart is public, and only what was asked for is granted.
    let (mut stream, reply) = connect(
        &socket,
        &hello(&[ProtocolVersion::CURRENT], &["queries.v1"]),
    )
    .await;
    let HandshakeReply::Accepted(server) = reply else {
        panic!("the current version was refused");
    };
    assert_eq!(server.protocol_version, ProtocolVersion::CURRENT);
    assert_eq!(server.capabilities, [Capability::Queries]);
    let (_, reply) = connect(
        &socket,
        &hello(
            &[ProtocolVersion::CURRENT],
            &[Capability::SafeRestart.name()],
        ),
    )
    .await;
    let HandshakeReply::Accepted(restart) = reply else {
        panic!("the advertised safe restart capability was refused");
    };
    assert_eq!(restart.capabilities, [Capability::SafeRestart]);

    // A capability that was not negotiated refuses the request before it runs.
    let command = request(
        "command",
        json!({"type": "execution", "payload": {"type": "stop_chat", "payload": {"thread": "t", "expected_root": "r", "expected": {"type": "root_only"}}}}),
    );
    assert_eq!(
        error_code(&mut stream, command).await,
        ErrorCode::UnsupportedCapability
    );

    // Namespace status follows its operation declarations, so implementing a
    // namespace removes it from this reserved-only refusal check automatically.
    for namespace in NAMESPACES
        .iter()
        .filter(|namespace| namespace.status == NamespaceStatus::Reserved)
    {
        let payload = json!({
            "type": namespace.name,
            "payload": {"type": NO_SUCH_OPERATION, "payload": {}},
        });
        assert_eq!(
            error_code(&mut stream, request("query", payload.clone())).await,
            ErrorCode::UnsupportedCapability,
            "{}",
            payload
        );
    }
    // Flat version 1 clients must not be implicitly upgraded by accepting
    // their old request shape.
    let payload = json!({"type": "get_core_status"});
    assert_eq!(
        error_code(&mut stream, request("query", payload.clone())).await,
        ErrorCode::UnsupportedCapability,
        "{payload}"
    );

    let http = reqwest::Client::new();
    for namespace in NAMESPACES
        .iter()
        .filter(|namespace| namespace.status == NamespaceStatus::Reserved)
    {
        let response = http
            .post(format!("{root}/api/v1/request"))
            .header("Origin", &root)
            .json(&request(
                "query",
                json!({
                    "type": namespace.name,
                    "payload": {"type": NO_SUCH_OPERATION, "payload": {}},
                }),
            ))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_client_error(), "{}", namespace.name);
        let body: Value = response.json().await.unwrap();
        assert_eq!(
            body["payload"]["code"], "unsupported_capability",
            "{}",
            namespace.name
        );
    }

    rustix::process::kill_process(
        rustix::process::Pid::from_raw(child.id().unwrap() as i32).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(child.wait().await.unwrap().success());
}

/// D-2a supplies resource plumbing, not a product handoff entry. Invalid or
/// incomplete inherited arguments must fail before even creating config/locks.
#[test]
fn unpublished_planned_entry_is_rejected_without_cold_boot_fallback() {
    let executable = std::env::var_os("CARGO_BIN_EXE_evorch-core").unwrap();
    for flag in ["--handoff-lifetime-fd", "--handoff-ticket-fd"] {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("not-created");
        let output = std::process::Command::new(&executable)
            .arg("--config-dir")
            .arg(&config)
            .args([flag, "-1"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(
            !config.exists(),
            "unpublished handoff must not enter cold bootstrap"
        );
    }
}

/// A complete planned-handoff entry with real inherited descriptors is refused before any
/// config, state or runtime effect; it never continues as a cold boot.
#[test]
fn a_complete_planned_entry_is_refused_before_any_effect() {
    let executable = std::env::var_os("CARGO_BIN_EXE_evorch-core").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let state = dir.path().join("state");
    let runtime = dir.path().join("runtime");
    let (lifetime, _lifetime_write) = std::io::pipe().unwrap();
    let (ticket, _ticket_write) = std::io::pipe().unwrap();
    // The child inherits both read ends.
    for fd in [&lifetime, &ticket] {
        rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::empty()).unwrap();
    }
    let mut command = std::process::Command::new(&executable);
    command
        .arg("--config-dir")
        .arg(&config)
        .args(["--handoff-lifetime-fd", &lifetime.as_raw_fd().to_string()])
        .args(["--handoff-ticket-fd", &ticket.as_raw_fd().to_string()])
        .env("XDG_STATE_HOME", &state)
        .env("XDG_RUNTIME_DIR", &runtime);
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("a planned handoff is not available"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for path in [config, state, runtime] {
        assert!(!path.exists(), "{}", path.display());
    }
}
