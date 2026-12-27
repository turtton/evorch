//! The cloud token operations of a real `evorch-core` process: they change the store the CLI
//! reads, beside what is already in it, while the CLI is kept from changing it, and the value
//! ends up nowhere else.
#![cfg(unix)]

use std::{
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
};

use core_instance::{InstanceError, MaintenanceGuard};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, BufReader};
use workbench_client::{ClientConfig, Subscription, UnixTransport, WorkbenchClient};
use workbench_protocol::{
    commands::Command,
    events::{Subscribe, SubscriptionScope, UiEvent},
    handshake::{BuildInfo, LocalSurface},
    ids::{ClientId, OperationId},
    namespaces::auth::*,
    operation::OperationState,
    queries::{Query, QueryReply},
};

const SENTINEL: &str = "SENTINEL-process-5b7c0e19d4";
/// Names the config directory whose store the probe looks into.
const PROBE_DIR: &str = "EVORCH_CLOUD_TOKEN_PROBE";
const PROBE_MARK: &str = "cloud-token-probe: exists=";

/// The store key, computed here as `evorch cloud token` documents it.
fn key(config_dir: &Path) -> String {
    let canonical = config_dir.canonicalize().unwrap();
    let digest = format!("{:x}", Sha256::digest(canonical.as_os_str().as_bytes()));
    format!("evorch-cloud-fly-{}", &digest[..32])
}

/// Run by the test below in a process of its own, whose environment hides the desktop's keyring
/// without changing this one's. Does nothing otherwise.
#[test]
fn cloud_token_store_probe() {
    let Some(config_dir) = std::env::var_os(PROBE_DIR).map(PathBuf::from) else {
        return;
    };
    let exists =
        sandbox::credential::secret_exists(config_dir.join("credentials"), &key(&config_dir))
            .unwrap();
    println!("\n{PROBE_MARK}{exists}");
}

/// What `evorch cloud token status` would find, seen by a process with the core's environment.
async fn status_sees(config_dir: &Path, runtime: &Path) -> bool {
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["cloud_token_store_probe", "--exact", "--nocapture"])
        .env(PROBE_DIR, config_dir)
        .env("XDG_RUNTIME_DIR", runtime)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            test_support::absent_user_bus(runtime),
        )
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let answer = stdout
        .lines()
        .find_map(|line| line.strip_prefix(PROBE_MARK))
        .expect("the probe ran");
    answer.parse().unwrap()
}

async fn run(
    client: &WorkbenchClient,
    events: &mut Subscription,
    id: &OperationId,
    command: AuthCommand,
) {
    client.command(Command::Auth(command)).await.unwrap();
    loop {
        let envelope = events.next().await.expect("the subscription is open");
        if let UiEvent::Auth(AuthEvent::AuthOperationCompleted { operation }) = envelope.event
            && &operation.operation.operation_id == id
        {
            assert_eq!(operation.operation.state, OperationState::Ready);
            return;
        }
    }
}

async fn state(client: &WorkbenchClient) -> CloudTokenState {
    let query = Query::Auth(AuthQuery::GetCloudCredential {
        provider: CloudProvider::Fly,
    });
    match client.query(query).await.unwrap() {
        QueryReply::Auth(AuthReply::CloudCredential(credential)) => credential.state,
        other => panic!("{other:?}"),
    }
}

/// Every regular file under `dir`, but for `except`, holds no sentinel.
fn assert_absent(dir: &Path, except: &Path) {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(path) = pending.pop() {
        let kind = std::fs::symlink_metadata(&path).unwrap().file_type();
        if kind.is_dir() {
            pending.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        } else if kind.is_file() && path != except {
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                !bytes
                    .windows(SENTINEL.len())
                    .any(|window| window == SENTINEL.as_bytes()),
                "{path:?}"
            );
        }
    }
}

// Given: a running core whose store holds another credential
// When: a desktop client stores and removes the cloud token over the protocol
// Then: the CLI's lookup agrees each time, the other credential stays, the CLI cannot take the
// directory while the core runs, and the value is in no other file or log of the core
#[tokio::test]
#[cfg_attr(not(target_os = "linux"), ignore = "hides the keyring through D-Bus")]
async fn a_running_core_stores_and_removes_the_token_the_cli_reads() {
    let dir = test_socket_dir::SplitDir::new();
    let config_dir = dir.path().to_path_buf();
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[core]\nidle_grace_secs = 3600\n",
    )
    .unwrap();
    let credentials = config_dir.join("credentials/credentials.json");
    std::fs::create_dir(config_dir.join("credentials")).unwrap();
    std::fs::write(&credentials, r#"{"other-acct":"other-value"}"#).unwrap();
    std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o600)).unwrap();
    let stderr_path = config_dir.join("core.stderr");
    let runtime = dir.sockets();
    let state_home = runtime.join("state");

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_evorch-core"))
        .args(["--config-dir", config_dir.to_str().unwrap(), "--foreground"])
        .env("XDG_STATE_HOME", &state_home)
        .env("XDG_RUNTIME_DIR", runtime)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            test_support::absent_user_bus(runtime),
        )
        .current_dir(&config_dir)
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&stderr_path).unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let line = lines.next_line().await.unwrap().unwrap_or_else(|| {
        panic!(
            "no readiness line: {}",
            std::fs::read_to_string(&stderr_path).unwrap()
        )
    });
    let ready: serde_json::Value = serde_json::from_str(&line).unwrap();

    let mut client_config = ClientConfig::new(
        ClientId::new("cloud-token-desktop").unwrap(),
        BuildInfo {
            name: "test".into(),
            version: "1".into(),
            revision: None,
        },
    );
    client_config.local_surface = Some(LocalSurface::Desktop);
    let transport = UnixTransport::connect(ready["socket"].as_str().unwrap())
        .await
        .unwrap();
    let client = WorkbenchClient::connect(transport, client_config)
        .await
        .unwrap();
    let mut events = client
        .subscribe(Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .await
        .unwrap();
    let id = |name: &str| OperationId::new(name).unwrap();

    run(
        &client,
        &mut events,
        &id("refresh"),
        AuthCommand::RefreshCloudCredential(RefreshCloudCredential {
            operation_id: id("refresh"),
            provider: CloudProvider::Fly,
        }),
    )
    .await;
    assert_eq!(state(&client).await, CloudTokenState::Unset);
    run(
        &client,
        &mut events,
        &id("store"),
        AuthCommand::StoreCloudToken(StoreCloudToken {
            operation_id: id("store"),
            provider: CloudProvider::Fly,
            value: SecretValue::new(SENTINEL),
        }),
    )
    .await;
    assert_eq!(state(&client).await, CloudTokenState::Set);
    assert!(status_sees(&config_dir, runtime).await);
    assert!(matches!(
        MaintenanceGuard::acquire(&config_dir),
        Err(InstanceError::AlreadyRunning)
    ));
    run(
        &client,
        &mut events,
        &id("remove"),
        AuthCommand::RemoveCloudToken(RemoveCloudToken {
            operation_id: id("remove"),
            provider: CloudProvider::Fly,
        }),
    )
    .await;
    assert_eq!(state(&client).await, CloudTokenState::Unset);
    assert!(!status_sees(&config_dir, runtime).await);

    drop(events);
    drop(client);
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(child.id().unwrap() as i32).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(child.wait().await.unwrap().success());

    let stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&credentials).unwrap()).unwrap();
    assert_eq!(stored, serde_json::json!({"other-acct": "other-value"}));
    // The store file is left out only for having held the value; it no longer does.
    assert_absent(&config_dir, &credentials);
    assert_absent(runtime, &credentials);
    // The scan above covered the core's own log.
    let logs = std::fs::read_dir(state_home.join("evorch/logs"))
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect::<String>();
    assert!(logs.contains("evorch-core logging started"), "{logs}");
    MaintenanceGuard::acquire(&config_dir).expect("the stopped core released the directory");
}
