//! A real successor, its launch lock and the pipe peer seen by the GUI.
//! The process fixture uses the same synchronization points as Unix.
#![cfg(windows)]

use core_instance::{ConfigIdentity, InstanceError, LaunchGuard, bind_private_socket};
use core_launcher::{
    CoreBinary, CrashBudget, Launcher,
    successor::{CoreChild, EnvPolicy, Readiness, Reaped, wait_lifetime_free},
};
use std::{fs, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::windows::named_pipe::NamedPipeServer,
    time::timeout,
};
use workbench_client::ClientConfig;
use workbench_protocol::{handshake::*, ids::ClientId};

const WAIT: Duration = Duration::from_secs(20);
struct Cleanup(CoreChild);
impl Drop for Cleanup {
    fn drop(&mut self) {
        self.0.kill_now();
    }
}

type Control = BufReader<NamedPipeServer>;
async fn receive(control: &mut Control, stage: &str) -> u32 {
    let mut line = String::new();
    assert_ne!(control.read_line(&mut line).await.unwrap(), 0, "{stage}");
    let point: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(point["stage"], stage);
    point["pid"].as_u64().unwrap().try_into().unwrap()
}

async fn release(control: &mut Control) {
    control.get_mut().write_all(b"go\n").await.unwrap();
}

async fn version_refusal(mut other: core_instance::PipeListener) {
    let mut pipe = other.accept().await.unwrap();
    let len = pipe.read_u32().await.unwrap();
    assert!(len <= 1024 * 1024);
    let mut data = vec![0; len as usize];
    pipe.read_exact(&mut data).await.unwrap();
    let _: ClientHello = serde_json::from_slice(&data).unwrap();
    let response = HandshakeReply::Rejected(HandshakeRejected {
        reason: RejectReason::UnsupportedVersion,
        message: "another process".into(),
        supported_versions: vec![ProtocolVersion::CURRENT],
        missing_capabilities: vec![],
        recommended_action: RecommendedAction::UpgradeClient,
    });
    pipe.write_all(&workbench_protocol::framing::encode_frame(&response, 1024 * 1024).unwrap())
        .await
        .unwrap();
    // Keep the write end open until the client has consumed the answer.
    let _ = pipe.read_u8().await;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Accept,
    Reject,
    WrongPeer,
    Fail,
}

async fn run(mode: Mode) {
    let temp = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
    let config = ConfigIdentity::new(&temp.path().join("設定")).unwrap();
    let dir = config.config_dir();
    let control = ConfigIdentity::new(&temp.path().join("control"))
        .unwrap()
        .default_socket()
        .unwrap();
    let mut listener = bind_private_socket(&control).unwrap();
    fs::write(dir.join("control"), control.to_str().unwrap()).unwrap();
    fs::write(dir.join("runtime"), temp.path().to_str().unwrap()).unwrap();
    match mode {
        Mode::Reject => fs::write(dir.join("reject-hello"), "").unwrap(),
        Mode::Fail => fs::write(dir.join("fail-before-ready"), "").unwrap(),
        _ => {}
    }
    let image = dir.join("test successor.exe");
    fs::copy(env!("CARGO_BIN_EXE_core-launch-harness"), &image).unwrap();
    let binary = CoreBinary::explicit(&image).unwrap();
    let client = ClientConfig::new(
        ClientId::new("successor-check").unwrap(),
        BuildInfo {
            name: "test".into(),
            version: "1".into(),
            revision: None,
        },
    );
    let launcher = Launcher::new(config.clone(), binary, client).unwrap();
    let guard = LaunchGuard::acquire(&config).unwrap();
    let mut successor = launcher
        .spawn_after_clean_stop(&guard, launcher.binary(), &EnvPolicy::current())
        .unwrap();
    let _cleanup = Cleanup(successor.handle());
    let mut peer = Control::new(listener.accept().await.unwrap());
    for name in ["inherited", "adopted"] {
        assert_eq!(receive(&mut peer, name).await, successor.pid());
        assert!(matches!(
            LaunchGuard::acquire(&config),
            Err(InstanceError::AlreadyRunning)
        ));
        release(&mut peer).await;
    }
    if mode == Mode::Fail {
        for _ in 0..2 {
            let Readiness::Exited(status) =
                successor.wait_ready(&launcher, &guard, WAIT).await.unwrap()
            else {
                panic!("failed successor reported ready")
            };
            assert_eq!(status.code(), Some(1));
        }
        assert_eq!(CrashBudget::recent_crashes(dir).unwrap(), 1);
    } else {
        let mut scan = Control::new(listener.accept().await.unwrap());
        assert_ne!(receive(&mut scan, "scan-clean").await, successor.pid());
        release(&mut scan).await;
        assert_eq!(receive(&mut peer, "before-ready").await, successor.pid());
        assert!(!guard.lifetime_available().unwrap());
        if mode == Mode::WrongPeer {
            let other = bind_private_socket(&config.default_socket().unwrap()).unwrap();
            let (answer, ()) = tokio::join!(
                successor.wait_ready(&launcher, &guard, WAIT),
                version_refusal(other)
            );
            assert_eq!(answer.unwrap(), Readiness::OtherCore);
        } else {
            release(&mut peer).await;
            assert_eq!(receive(&mut peer, "ready").await, successor.pid());
            release(&mut peer).await;
            assert_eq!(
                successor.wait_ready(&launcher, &guard, WAIT).await.unwrap(),
                Readiness::Ready
            );
        }
        assert!(successor.try_alive());
        assert!(matches!(
            LaunchGuard::acquire(&config),
            Err(InstanceError::AlreadyRunning)
        ));
    }
    assert_eq!(
        successor.reap_within(Duration::from_secs(2), WAIT).await,
        Reaped::Reaped
    );
    assert!(successor.handle().has_exited());
    assert!(!successor.try_alive());
    assert!(wait_lifetime_free(&guard, WAIT).await.unwrap());
    assert!(matches!(
        LaunchGuard::acquire(&config),
        Err(InstanceError::AlreadyRunning)
    ));
    drop(guard);
    drop(LaunchGuard::acquire(&config).unwrap());
}

#[tokio::test]
async fn only_the_live_child_can_answer_and_the_original_guard_excludes_another_starter() {
    for mode in [Mode::Accept, Mode::Reject, Mode::WrongPeer, Mode::Fail] {
        timeout(Duration::from_secs(40), run(mode))
            .await
            .unwrap_or_else(|_| panic!("stuck in {mode:?}"));
    }
}
