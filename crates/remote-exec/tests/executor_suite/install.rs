//! T3 (installation), T4 (the environment's own guard bundle) and T5 (the launcher and
//! activation).

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cloud::{CloudError, ExecSpec, Op};
use remote_exec::connect::{ConnectError, ConnectOptions, connect};
use remote_exec::install::{BundleError, ExecutorBundle, InstallError, install};
use remote_exec::protocol::{Activation, RefusedReason};
use remote_exec::testing::Interference;
use serde_json::{Value, json};

use crate::support::{
    Client, EXECUTOR, Env, Fifo, bundle, bundle_with, development_manifest, guard,
};

/// What an exec of the install or the launch is, from its script.
fn step(spec: &ExecSpec) -> &'static str {
    let script = spec.argv()[..]
        .iter()
        .find(|arg| arg.len() > 40)
        .map_or("", String::as_str);
    [
        ("refuse()", "probe"),
        ("sha256sum < \"$f\"", "inventory"),
        ("mktemp", "stage"),
        ("published", "publish"),
        ("__evorch_bid", "launch"),
    ]
    .into_iter()
    .find(|(marker, _)| script.contains(marker))
    .map_or("other", |(_, step)| step)
}

fn steps(env: &Env) -> Vec<&'static str> {
    env.provider.execs().iter().map(step).collect()
}

/// The destinations that were published to.
fn published(env: &Env) -> Vec<String> {
    env.provider
        .execs()
        .iter()
        .filter(|spec| step(spec) == "publish")
        .map(|spec| {
            let dest = spec.argv().last().unwrap();
            dest.rsplit('/').next().unwrap().to_owned()
        })
        .collect()
}

async fn install_bundle(env: &Env) -> Result<(), InstallError> {
    install(&*env.provider, &env.id, bundle()).await
}

#[tokio::test]
async fn t03_install_publishes_then_verifies_then_marks_ready_and_runs_at_the_root() {
    let env = Env::new().await;
    install_bundle(&env).await.unwrap();
    assert_eq!(
        steps(&env),
        [
            "probe",
            "inventory",
            "stage",
            "publish",
            "stage",
            "publish",
            "stage",
            "publish",
            "inventory",
            "stage",
            "publish",
            "probe"
        ]
    );
    assert_eq!(
        published(&env),
        [
            "evorch-tool-executor",
            "evorch-process-guard",
            "guard-bundle.json",
            "ready"
        ]
    );
    for spec in env.provider.execs() {
        assert!(spec.cwd().is_none(), "{:?}", spec.cwd());
        assert!(spec.envs().is_empty());
    }
    let dir = env.bundle_dir(bundle());
    let mode = |name: &str| dir.join(name).metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode("evorch-tool-executor"), 0o555);
    assert_eq!(mode("evorch-process-guard"), 0o555);
    assert_eq!(mode("guard-bundle.json"), 0o444);
    assert_eq!(
        fs::read_to_string(dir.join("ready")).unwrap(),
        format!("{}\n", bundle().bid())
    );

    env.provider.clear();
    install_bundle(&env).await.unwrap();
    assert_eq!(steps(&env), ["probe"]);
}

#[tokio::test]
async fn t03_a_symlink_or_a_missing_checkout_stops_before_any_upload() {
    for case in ["project", "state", "bundle", "file-project", "executor"] {
        let env = Env::new().await;
        let root = env.root();
        let sibling = root.join("sibling");
        fs::create_dir(&sibling).unwrap();
        match case {
            "project" => {
                fs::remove_dir(env.checkout()).unwrap();
                symlink(&sibling, env.checkout()).unwrap();
            }
            "state" => symlink(&sibling, root.join(".evorch")).unwrap(),
            "bundle" => {
                fs::create_dir_all(root.join(".evorch/bin")).unwrap();
                symlink(&sibling, env.bundle_dir(bundle())).unwrap();
            }
            "file-project" => {
                fs::remove_dir(env.checkout()).unwrap();
                fs::write(env.checkout(), "").unwrap();
            }
            _ => {
                env.preinstall(bundle(), &guard().manifest);
                let executor = env.bundle_dir(bundle()).join("evorch-tool-executor");
                fs::remove_file(&executor).unwrap();
                symlink(EXECUTOR, executor).unwrap();
            }
        }
        let error = install_bundle(&env).await.unwrap_err();
        assert!(
            matches!(error, InstallError::Layout { code: 95 }),
            "{case}: {error:?}"
        );
        assert_eq!(steps(&env), ["probe"], "{case}");
        assert!(fs::read_dir(&sibling).unwrap().next().is_none(), "{case}");
    }
}

#[tokio::test]
async fn t03_a_file_that_changed_after_publication_is_not_marked_ready() {
    let env = Env::new().await;
    let manifest = env
        .provider
        .inner()
        .workspace(&env.id)
        .join(".evorch/bin")
        .join(bundle().bid())
        .join("guard-bundle.json");
    let target = manifest.clone();
    env.provider.interfere(
        &["published", "/guard-bundle.json"],
        Interference::Then(Arc::new(move || {
            fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
            fs::write(&target, "{}").unwrap();
        })),
    );
    let error = install_bundle(&env).await.unwrap_err();
    assert!(matches!(error, InstallError::Verify), "{error:?}");
    assert!(!manifest.with_file_name("ready").exists());
}

#[tokio::test]
async fn t03_an_unknown_upload_is_read_back_and_never_sent_again() {
    // The publishing exec's own unknown outcome, and the upload's.
    let applied = [
        Interference::LostAnswer,
        Interference::Garbled { run: true },
    ];
    let lost = [Interference::Unsent, Interference::Garbled { run: false }];
    for (interference, published_it) in applied
        .into_iter()
        .map(|i| (i, true))
        .chain(lost.into_iter().map(|i| (i, false)))
    {
        let env = Env::new().await;
        env.provider
            .interfere(&["published", "/evorch-tool-executor"], interference);
        let installed = install_bundle(&env).await;
        let executor = published(&env)
            .into_iter()
            .filter(|name| name == "evorch-tool-executor")
            .count();
        assert_eq!(executor, 1);
        if published_it {
            installed.unwrap();
        } else {
            let error = installed.unwrap_err();
            assert!(
                matches!(error, InstallError::DestinationUnknown),
                "{error:?}"
            );
            assert!(!env.bundle_dir(bundle()).join("ready").exists());
        }
    }
    // The marker itself.
    for (run, expected) in [(true, true), (false, false)] {
        let env = Env::new().await;
        env.provider
            .interfere(&["published", "/ready"], Interference::Garbled { run });
        match install_bundle(&env).await {
            Ok(()) => assert!(expected),
            Err(error) => {
                assert!(!expected);
                assert!(
                    matches!(error, InstallError::DestinationUnknown),
                    "{error:?}"
                );
            }
        }
        assert_eq!(published(&env).iter().filter(|n| *n == "ready").count(), 1);
    }
}

#[tokio::test]
async fn t03_an_exec_error_of_the_install_is_not_repeated() {
    let env = Env::new().await;
    env.provider.interfere(&["refuse()"], Interference::Unsent);
    let error = install_bundle(&env).await.unwrap_err();
    assert!(
        matches!(
            error,
            InstallError::Exec(CloudError::OutcomeUnknown { op: Op::Exec })
        ),
        "{error:?}"
    );
    assert_eq!(steps(&env), ["probe"]);
}

#[test]
fn t03_a_noncanonical_helper_path_is_refused_before_it_is_opened() {
    let digest = guard().manifest["helper"]["sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    let development = format!(".evorch-guard/{digest}/evorch-process-guard");
    let mut manifest = guard().manifest;
    manifest["purpose"] = "test-helper".into();
    for path in ["../x", "/abs/evorch-process-guard", development.as_str()] {
        manifest["helper"]["file"] = path.into();
        let dir = tempfile::tempdir().unwrap();
        // Nothing else is there: opening the helper would fail differently.
        fs::write(
            dir.path().join("guard-bundle.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let error = ExecutorBundle::load(dir.path()).unwrap_err();
        assert!(matches!(error, BundleError::HelperPath), "{path}: {error}");
    }
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("guard-bundle.json"),
        serde_json::to_vec(&guard().manifest).unwrap(),
    )
    .unwrap();
    fs::write(dir.path().join("evorch-process-guard"), guard().helper).unwrap();
    fs::copy(EXECUTOR, dir.path().join("evorch-tool-executor")).unwrap();
    assert_eq!(
        ExecutorBundle::load(dir.path()).unwrap().bid(),
        bundle().bid()
    );
    assert!(matches!(
        ExecutorBundle::from_parts(
            b"#!/bin/sh\n".to_vec(),
            guard().helper,
            serde_json::to_vec(&guard().manifest).unwrap()
        ),
        Err(BundleError::Executor)
    ));
}

#[tokio::test]
async fn t03_a_symlinked_helper_directory_and_a_broken_ready_layout_are_caught() {
    let development = development_manifest();
    let dev = bundle_with(&development);
    let env = Env::new().await;
    let dir = env.bundle_dir(&dev);
    fs::create_dir_all(&dir).unwrap();
    let elsewhere = env.root().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    symlink(&elsewhere, dir.join(".evorch-guard")).unwrap();
    let error = install(&*env.provider, &env.id, &dev).await.unwrap_err();
    assert!(
        matches!(error, InstallError::Layout { code: 95 }),
        "{error:?}"
    );

    // Ready, but without its executor: put in place again.
    let env = Env::new().await;
    install_bundle(&env).await.unwrap();
    let executor = env.bundle_dir(bundle()).join("evorch-tool-executor");
    fs::remove_file(&executor).unwrap();
    env.provider.clear();
    install_bundle(&env).await.unwrap();
    assert!(executor.is_file());
    assert_eq!(published(&env), ["evorch-tool-executor", "ready"]);
}

async fn shell(client: &mut Client, command: &str) -> String {
    client
        .ok("shell", json!({ "command": command }))
        .await
        .content
}

fn git_repository(checkout: &Path) {
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "add",
            "file",
        ],
    ] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(checkout)
            .status()
            .unwrap();
        assert!(status.success());
    }
}

#[tokio::test]
async fn t04_shell_pipe_and_pty_and_git_diff_use_the_bundle_of_the_environment() {
    for development in [false, true] {
        let manifest: Value = if development {
            development_manifest()
        } else {
            guard().manifest
        };
        let bundle = bundle_with(&manifest);
        let env = Env::new().await;
        install(&*env.provider, &env.id, &bundle).await.unwrap();
        fs::write(env.checkout().join("file"), "before\n").unwrap();
        git_repository(&env.checkout());
        let connection = connect(&*env.provider, &env.id, &bundle, ConnectOptions::default())
            .await
            .unwrap();
        let expected = env.bundle_dir(&bundle).join("guard-bundle.json");
        assert_eq!(
            PathBuf::from(&connection.welcome().guard.manifest),
            expected
        );
        let mut client = Client::new(connection);
        assert!(shell(&mut client, "echo piped").await.contains("piped"));
        let pty = client
            .ok(
                "shell",
                json!({"command": "echo terminal", "interactive": true}),
            )
            .await;
        assert!(pty.content.contains("terminal"), "{}", pty.content);
        fs::write(env.checkout().join("file"), "after\n").unwrap();
        let diff = client.ok("git_diff", json!({})).await;
        assert!(diff.content.contains("+after"), "{}", diff.content);
    }
}

#[tokio::test]
async fn t04_a_broken_helper_is_refused_and_no_other_bundle_is_used() {
    let env = Env::new().await;
    env.preinstall(bundle(), &guard().manifest);
    let helper = env.bundle_dir(bundle()).join("evorch-process-guard");
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(&helper, "broken").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o555)).unwrap();
    let error = env.connect().await.unwrap_err();
    assert!(
        matches!(
            error,
            ConnectError::Refused {
                reason: RefusedReason::GuardUnavailable,
                ..
            }
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn t05_the_activated_environment_reaches_the_shell_and_cannot_break_the_protocol() {
    let env = Env::new().await;
    env.activation(
        "echo '{\"t\":\"reboot\"}'\n\
         export ACTIVATED=yes CDPATH=/somewhere TMPDIR=/nowhere EVORCH_SECRET=no\n\
         mkdir -p ../.evorch/tmp/other/project\n\
         export CDPATH=../.evorch/tmp/other\n\
         cd /\n",
    );
    let mut client = env.client().await;
    assert_eq!(client.conn.welcome().activation, Activation::Ok);
    assert_eq!(
        client.conn.welcome().checkout,
        env.root().join("project").to_str().unwrap()
    );
    let output = shell(
        &mut client,
        "echo \"$ACTIVATED|$TMPDIR|${EVORCH_SECRET:-unset}|${CDPATH:-unset}|$(pwd -P)\"",
    )
    .await;
    let root = env.root();
    let expected = format!(
        "yes|{}|unset|unset|{}",
        root.join(".evorch/tmp").display(),
        root.join("project").display()
    );
    assert!(output.contains(&expected), "{output}");
}

#[tokio::test]
async fn t05_a_failing_activation_is_recorded_and_the_executor_still_starts() {
    let env = Env::new().await;
    env.activation("return 3\n");
    let mut client = env.client().await;
    assert_eq!(
        client.conn.welcome().activation,
        Activation::Nonzero { code: 3 }
    );
    assert!(shell(&mut client, "echo base").await.contains("base"));
    let plain = Env::new().await;
    let connection = plain.connect().await.unwrap();
    assert_eq!(connection.welcome().activation, Activation::Absent);
}

#[tokio::test]
async fn t05_an_activation_that_turns_errexit_on_and_fails_is_still_only_recorded() {
    for (script, code) in [
        ("set -e\nexport ACTIVATED=yes\nreturn 3\n", 3),
        ("set -euo pipefail\nexport ACTIVATED=yes\nfalse\n", 1),
        // Nothing after the failed command runs, inside a function too.
        (
            "set -e\nexport ACTIVATED=yes\nf() { false; export ACTIVATED=ran-on; }\nf\n",
            1,
        ),
    ] {
        let env = Env::new().await;
        env.activation(script);
        let mut client = env.client().await;
        assert_eq!(
            client.conn.welcome().activation,
            Activation::Nonzero { code },
            "{script}"
        );
        let output = shell(&mut client, "echo \"activated=$ACTIVATED\"").await;
        assert!(output.contains("activated=yes"), "{script}: {output}");
    }
}

/// A refused launch is diagnosed from the logs, without reading what made it refused. A tail
/// of the pipe would never return.
#[tokio::test]
async fn t05_the_log_tail_reads_only_regular_files_below_real_directories() {
    for linked_directory in [false, true] {
        let env = Env::new().await;
        env.preinstall(bundle(), &guard().manifest);
        let outside = env.root().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("activation.log"), "not-a-log").unwrap();
        fs::write(outside.join("executor.log"), "not-a-log").unwrap();
        let log = env.root().join(".evorch/log");
        if linked_directory {
            symlink(&outside, &log).unwrap();
        } else {
            fs::create_dir(&log).unwrap();
            symlink(outside.join("executor.log"), log.join("executor.log")).unwrap();
            let fifo = Fifo::new();
            fs::rename(fifo.path(), log.join("activation.log")).unwrap();
        }
        let error = connect(&*env.provider, &env.id, bundle(), ConnectOptions::default())
            .await
            .unwrap_err();
        let ConnectError::Launch {
            launch_failed,
            log_tail,
            ..
        } = &error
        else {
            panic!("{error:?}");
        };
        assert_eq!(*launch_failed, Some(95));
        assert_eq!(log_tail, "");
    }
}

#[tokio::test]
async fn t05_an_activation_that_exits_or_hangs_is_reported_with_the_log() {
    // An explicit exit ends the launch under errexit too, after failures it did not see.
    for script in [
        "echo about-to-leave\nexit 7\n",
        "set -e\necho about-to-leave\nfalse || exit 7\n",
        "false\necho about-to-leave\nset -e\nexit 7\n",
    ] {
        let env = Env::new().await;
        env.activation(script);
        let error = env.connect().await.unwrap_err();
        let ConnectError::Launch { exit, log_tail, .. } = &error else {
            panic!("{script}: {error:?}");
        };
        assert_eq!(*exit, Some(7), "{script}");
        assert!(log_tail.contains("about-to-leave"), "{log_tail}");
        assert!(log_tail.contains("activation exit 7"), "{log_tail}");
    }

    // Nothing but the welcome deadline ends this launch.
    let env = Env::new().await;
    env.preinstall(bundle(), &guard().manifest);
    env.activation("sleep infinity\n");
    let options = ConnectOptions {
        welcome_timeout: Duration::from_millis(100),
    };
    let error = connect(&*env.provider, &env.id, bundle(), options)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            ConnectError::Launch {
                launch_failed: None,
                exit: None,
                ..
            }
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn t05_launcher_failures_arrive_as_codes_even_without_a_proven_exit() {
    for (code, lose) in [(94, false), (95, false), (97, false), (95, true)] {
        let env = Env::new().await;
        env.preinstall(bundle(), &guard().manifest);
        let state = env.root().join(".evorch");
        match code {
            94 => {
                fs::set_permissions(&state, fs::Permissions::from_mode(0o555)).unwrap();
            }
            95 => {
                fs::create_dir(env.root().join("sibling")).unwrap();
                symlink(env.root().join("sibling"), state.join("tmp")).unwrap();
            }
            _ => fs::set_permissions(env.checkout(), fs::Permissions::from_mode(0o000)).unwrap(),
        }
        if lose {
            env.provider.lose_exits();
        }
        let error = connect(&*env.provider, &env.id, bundle(), ConnectOptions::default())
            .await
            .unwrap_err();
        // Before the environment is removed.
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(env.checkout(), fs::Permissions::from_mode(0o755)).ok();
        let ConnectError::Launch {
            launch_failed,
            exit,
            ..
        } = &error
        else {
            panic!("{code}: {error:?}");
        };
        assert_eq!(*launch_failed, Some(code));
        assert_eq!(*exit, (!lose).then_some(code));
        assert_eq!(
            steps(&env),
            ["launch", "other"],
            "the launch is not repeated"
        );
    }
}
