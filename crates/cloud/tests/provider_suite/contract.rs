//! The cases C1, C2 and C4 to C12. C3 (upload) is in `upload.rs`.

use std::time::SystemTime;

use cloud::{
    Capability, CheckpointId, CheckpointRef, CloudError, CloudProvider, CreateSpec, EnvState,
    EnvironmentId, EnvironmentName, ExecOutcome, ExecSpec, ExecStream, MachineCheck, Op,
    UsageQuery,
};
use tokio::io::AsyncReadExt;

use crate::{Harness, create, run};

async fn state_of(provider: &dyn CloudProvider, env: &EnvironmentId) -> Option<EnvState> {
    let listed = provider.list().await.unwrap();
    listed
        .iter()
        .find(|info| &info.id == env)
        .map(|info| info.state)
}

/// Starts a command that reports it is up and then runs until it is stopped.
async fn long_running(provider: &dyn CloudProvider, env: &EnvironmentId) -> ExecStream {
    let spec = ExecSpec::new(["sh", "-c", "echo up; exec cat"]).unwrap();
    let mut stream = provider.exec(env, &spec).await.unwrap();
    let mut up = [0; 3];
    stream.stdout.read_exact(&mut up).await.unwrap();
    assert_eq!(&up, b"up\n");
    stream
}

/// The output of a script. Its exit is required only of a provider that proves exits, so a
/// caller confirms what the script did from the output or the state.
async fn script(harness: &dyn Harness, env: &EnvironmentId, text: &str) -> String {
    let (output, outcome) = run(harness.provider(), env, &["sh", "-c", text], b"").await;
    if harness.expect().exits_proven {
        assert_eq!(outcome, ExecOutcome::Exited(0), "{text}");
    } else {
        assert!(
            matches!(
                outcome,
                ExecOutcome::Exited(0) | ExecOutcome::TransportEnded
            ),
            "{text}: {outcome:?}"
        );
    }
    String::from_utf8(output).unwrap()
}

/// C1: a created environment is listed.
pub async fn created_environment_is_listed(harness: &dyn Harness) {
    let provider = harness.provider();
    let env = create(provider, "c1").await;
    let listed = provider.list().await.unwrap();
    let info = listed.iter().find(|info| info.id == env).unwrap();
    assert_eq!(info.id.as_str(), "c1");
    if harness.expect().machine_verified {
        assert_eq!(info.machine, MachineCheck::Verified);
    }
}

/// C2: a reported exit code is the command's own.
pub async fn exit_code_is_the_commands(harness: &dyn Harness) {
    let provider = harness.provider();
    let env = create(provider, "c2").await;
    let (_, outcome) = run(provider, &env, &["sh", "-c", "exit 7"], b"").await;
    if harness.expect().exits_proven {
        assert_eq!(outcome, ExecOutcome::Exited(7));
    } else {
        assert!(matches!(
            outcome,
            ExecOutcome::Exited(7) | ExecOutcome::TransportEnded
        ));
    }
}

/// C4: changes after a checkpoint do not reach a fork of it, nor the fork's the original.
pub async fn fork_is_independent_of_later_changes(harness: &dyn Harness) {
    let provider = harness.provider();
    if !provider.capabilities().fork {
        return;
    }
    let env = create(provider, "c4").await;
    let written = script(harness, &env, "echo one > file; cat file").await;
    assert_eq!(written, "one\n");
    let checkpoint = provider.checkpoint(&env, Some("one")).await.unwrap();
    let written = script(harness, &env, "echo two > file; cat file").await;
    assert_eq!(written, "two\n");

    let fork = provider
        .fork(
            &CheckpointRef {
                environment: env.clone(),
                checkpoint,
            },
            &CreateSpec {
                name: EnvironmentName::new("c4-fork").unwrap(),
            },
        )
        .await
        .unwrap()
        .id;
    assert_eq!(fork.as_str(), "c4-fork");
    assert_eq!(script(harness, &fork, "cat file").await, "one\n");
    let written = script(harness, &fork, "echo three > file; cat file").await;
    assert_eq!(written, "three\n");
    assert_eq!(script(harness, &env, "cat file").await, "two\n");
}

/// C5: sleep and wake are reported by the list, and sleep ends what was running.
pub async fn sleep_and_wake(harness: &dyn Harness) {
    let provider = harness.provider();
    let expect = harness.expect();
    let env = create(provider, "c5").await;
    let mut stream = long_running(provider, &env).await;

    let slept = provider.sleep(&env).await;
    if expect.confirms_stop_and_start {
        slept.as_ref().unwrap();
    }
    if slept.is_ok() {
        assert_eq!(state_of(provider, &env).await, Some(EnvState::Asleep));
        if expect.kills_exec_on_sleep {
            let outcome = stream.control.wait().await.unwrap();
            assert_eq!(outcome, ExecOutcome::TransportEnded);
        }
        if expect.checks_before_exec {
            let spec = ExecSpec::new(["true"]).unwrap();
            let refused = provider.exec(&env, &spec).await.unwrap_err();
            assert!(
                matches!(refused, CloudError::NotAwake { .. }),
                "{refused:?}"
            );
        }
    }
    let woken = provider.wake(&env).await;
    if expect.confirms_stop_and_start {
        woken.as_ref().unwrap();
    }
    if woken.is_ok() {
        assert_eq!(state_of(provider, &env).await, Some(EnvState::Awake));
    }
}

/// Every control operation on `env`, none of which may succeed.
async fn assert_control_operations_fail(harness: &dyn Harness, env: &EnvironmentId) {
    let provider = harness.provider();
    let capabilities = provider.capabilities();
    let mut errors = vec![
        provider.sleep(env).await.unwrap_err(),
        provider.wake(env).await.unwrap_err(),
        provider.destroy(env).await.unwrap_err(),
    ];
    if capabilities.fork {
        errors.push(provider.checkpoint(env, None).await.unwrap_err());
        let from = CheckpointRef {
            environment: env.clone(),
            checkpoint: CheckpointId::new("cp-1"),
        };
        let spec = CreateSpec {
            name: EnvironmentName::new("from-absent").unwrap(),
        };
        errors.push(provider.fork(&from, &spec).await.unwrap_err());
    }
    if capabilities.readable_spend_limit {
        errors.push(provider.spend_limit(env).await.unwrap_err());
    }
    if capabilities.usage_api {
        let query = UsageQuery {
            environment: Some(env.clone()),
            start: SystemTime::UNIX_EPOCH,
        };
        errors.push(provider.usage(&query).await.unwrap_err());
    }
    if harness.expect().reports_not_found {
        for error in errors {
            assert!(matches!(error, CloudError::NotFound { .. }), "{error:?}");
        }
    }
}

/// `exec` on an absent environment fails, or its stream never ends as an exit.
async fn assert_exec_never_exits(harness: &dyn Harness, env: &EnvironmentId) {
    let spec = ExecSpec::new(["true"]).unwrap();
    match harness.provider().exec(env, &spec).await {
        Ok(mut stream) => {
            assert!(!harness.expect().checks_before_exec);
            drop(stream.stdin);
            let outcome = stream.control.wait().await.unwrap();
            assert!(!matches!(outcome, ExecOutcome::Exited(_)), "{outcome:?}");
        }
        Err(error) => {
            if harness.expect().checks_before_exec && harness.expect().reports_not_found {
                assert!(matches!(error, CloudError::NotFound { .. }), "{error:?}");
            }
        }
    }
}

/// C6: a destroyed environment is gone, and destroy ends what was running. A provider that
/// cannot confirm a destroy says so and claims nothing more.
pub async fn destroyed_environment_is_gone(harness: &dyn Harness) {
    let provider = harness.provider();
    let env = create(provider, "c6").await;
    let mut stream = long_running(provider, &env).await;
    let destroyed = provider.destroy(&env).await;
    if !harness.expect().confirms_destroy {
        assert!(
            matches!(destroyed, Err(CloudError::NotConfirmed { op: Op::Destroy })),
            "{destroyed:?}"
        );
        return;
    }
    destroyed.unwrap();
    if harness.expect().kills_exec_on_sleep {
        let outcome = stream.control.wait().await.unwrap();
        assert_eq!(outcome, ExecOutcome::TransportEnded);
    }
    assert_eq!(state_of(provider, &env).await, None);
    assert_control_operations_fail(harness, &env).await;
    assert_exec_never_exits(harness, &env).await;
}

/// C12: destroy returns `Ok` only after a verified absence. A provider that cannot verify
/// it returns `NotConfirmed`, never `Ok`.
pub async fn destroy_ok_is_a_verified_absence(harness: &dyn Harness) {
    let provider = harness.provider();
    let env = create(provider, "c12").await;
    let destroyed = provider.destroy(&env).await;
    if !harness.expect().confirms_destroy {
        assert!(
            matches!(destroyed, Err(CloudError::NotConfirmed { op: Op::Destroy })),
            "{destroyed:?}"
        );
        return;
    }
    destroyed.unwrap();
    assert_eq!(state_of(provider, &env).await, None);
    for refused in [provider.wake(&env).await, provider.sleep(&env).await] {
        assert!(
            matches!(refused, Err(CloudError::NotFound { .. })),
            "{refused:?}"
        );
    }
}

/// C7: an operation the capabilities rule out is refused and has no effect.
pub async fn unsupported_operations_are_refused(harness: &dyn Harness) {
    let provider = harness.provider();
    let capabilities = provider.capabilities();
    let env = create(provider, "c7").await;
    let before = provider.list().await.unwrap();
    let unsupported = |error: CloudError, expected: Capability| match error {
        CloudError::Unsupported { capability } => assert_eq!(capability, expected),
        other => panic!("{other:?}"),
    };
    if !capabilities.fork {
        let error = provider.checkpoint(&env, None).await.unwrap_err();
        unsupported(error, Capability::Fork);
        let from = CheckpointRef {
            environment: env.clone(),
            checkpoint: CheckpointId::new("cp-1"),
        };
        let spec = CreateSpec {
            name: EnvironmentName::new("c7-fork").unwrap(),
        };
        let error = provider.fork(&from, &spec).await.unwrap_err();
        unsupported(error, Capability::Fork);
    }
    if !capabilities.usage_api {
        let query = UsageQuery {
            environment: None,
            start: SystemTime::UNIX_EPOCH,
        };
        let error = provider.usage(&query).await.unwrap_err();
        unsupported(error, Capability::UsageApi);
    }
    if !capabilities.readable_spend_limit {
        let error = provider.spend_limit(&env).await.unwrap_err();
        unsupported(error, Capability::ReadableSpendLimit);
    }
    assert_eq!(provider.list().await.unwrap(), before);
}

/// C8: dropping the stream ends the local transfer process. The command holds the write end
/// of a FIFO, so its end of file is the event that the process is gone.
#[allow(unsafe_code)]
pub async fn dropping_the_stream_ends_the_process(harness: &dyn Harness) {
    if !harness.expect().command_runs_locally {
        return;
    }
    let provider = harness.provider();
    let env = create(provider, "c8").await;
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("alive");
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `name` is a NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);

    let path = fifo.to_str().unwrap();
    let spec = ExecSpec::new([
        "sh",
        "-c",
        r#"exec 3>"$1"; echo up; exec tail -f /dev/null"#,
        "sh",
        path,
    ])
    .unwrap();
    let mut stream = provider.exec(&env, &spec).await.unwrap();
    // Opening for reading returns once the command opens its end.
    let reader = tokio::task::spawn_blocking(move || std::fs::File::open(fifo).unwrap());
    let mut up = [0; 3];
    stream.stdout.read_exact(&mut up).await.unwrap();
    let mut reader = reader.await.unwrap();

    drop(stream);
    tokio::task::spawn_blocking(move || {
        std::io::Read::read_to_end(&mut reader, &mut Vec::new()).unwrap()
    })
    .await
    .unwrap();
}

/// C9: no operation on an environment that never existed succeeds.
pub async fn absent_environment(harness: &dyn Harness) {
    let env = EnvironmentId::new("never-created");
    assert_control_operations_fail(harness, &env).await;
    assert_exec_never_exits(harness, &env).await;
}

/// C10: every byte value and a large stream pass through unchanged in both directions.
pub async fn streams_carry_every_byte(harness: &dyn Harness) {
    let provider = harness.provider();
    let env = create(provider, "c10").await;
    let mut data: Vec<u8> = (0..=255).collect();
    data.extend((0..1 << 20).map(|i| (i % 251) as u8));
    let (output, outcome) = run(provider, &env, &["cat"], &data).await;
    assert_eq!(output.len(), data.len());
    assert!(output == data);
    if harness.expect().exits_proven {
        assert_eq!(outcome, ExecOutcome::Exited(0));
    }
}

/// C11: a cancelled wait loses nothing, and a killed exec is reported as killed.
pub async fn wait_is_cancel_safe_and_kill_is_reported(harness: &dyn Harness) {
    let provider = harness.provider();
    let env = create(provider, "c11").await;
    let mut stream = long_running(provider, &env).await;
    tokio::select! {
        biased;
        outcome = stream.control.wait() => panic!("the command is still running: {outcome:?}"),
        () = std::future::ready(()) => {}
    }
    stream.control.kill().unwrap();
    for _ in 0..2 {
        assert_eq!(stream.control.wait().await.unwrap(), ExecOutcome::Killed);
    }
}
