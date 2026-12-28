//! The local provider's harness, and what is asked of it alone.

use cloud::local::{LocalOptions, LocalProvider};
use cloud::{
    Capabilities, CheckpointId, CheckpointRef, CloudError, CloudProvider, CreateSpec,
    EnvironmentId, EnvironmentName, ExecSpec, RelPath, SpendLimit, UsageEntry, UsageQuery,
    UsageReport,
};
use std::time::SystemTime;

use crate::contract;
use crate::{Expect, Harness, create, run, shell};

pub struct Local {
    pub provider: LocalProvider,
    _root: tempfile::TempDir,
}

pub fn local_with(options: LocalOptions) -> Local {
    let root = tempfile::tempdir().unwrap();
    Local {
        provider: LocalProvider::new(root.path(), options),
        _root: root,
    }
}

pub fn local() -> Local {
    local_with(LocalOptions::default())
}

impl Harness for Local {
    fn provider(&self) -> &dyn CloudProvider {
        &self.provider
    }

    fn expect(&self) -> Expect {
        Expect {
            exits_proven: true,
            machine_verified: true,
            confirms_stop_and_start: true,
            checks_before_exec: true,
            reports_not_found: true,
            kills_exec_on_sleep: true,
            command_runs_locally: true,
            confirms_destroy: true,
        }
    }
}

#[cfg(target_os = "linux")]
mod upload {
    use cloud::EnvironmentId;

    use super::{Local, LocalOptions, local_with};
    use crate::upload::{UploadFixture, UploadHarness, upload_cases};

    impl UploadHarness for Local {
        fn file(&self, env: &EnvironmentId, rel: &str) -> std::path::PathBuf {
            self.provider.workspace(env).join(rel)
        }
    }

    async fn harness(fixture: UploadFixture) -> Local {
        local_with(LocalOptions {
            path_prefix: fixture.path_prefix,
            ..LocalOptions::default()
        })
    }

    upload_cases!(harness);
}

macro_rules! contract_cases {
    ($($name:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                contract::$name(&local()).await;
            }
        )+
    };
}

contract_cases!(
    created_environment_is_listed,
    exit_code_is_the_commands,
    fork_is_independent_of_later_changes,
    sleep_and_wake,
    destroyed_environment_is_gone,
    destroy_ok_is_a_verified_absence,
    dropping_the_stream_ends_the_process,
    absent_environment,
    streams_carry_every_byte,
    wait_is_cancel_safe_and_kill_is_reported,
);

#[tokio::test]
async fn unsupported_operations_are_refused() {
    let none = Capabilities {
        fork: false,
        readable_spend_limit: false,
        usage_api: false,
        egress_control: false,
    };
    contract::unsupported_operations_are_refused(&local_with(LocalOptions {
        capabilities: none,
        ..LocalOptions::default()
    }))
    .await;
}

#[tokio::test]
async fn configured_usage_and_spend_limit_are_reported() {
    let entry = |name: &str| UsageEntry {
        environment: cloud::EnvironmentId::new(name),
        awake_seconds: Some(60),
        cost_usd_micros: None,
    };
    let harness = local_with(LocalOptions {
        spend_limit: SpendLimit::Limit { usd_cents: 500 },
        usage: UsageReport {
            entries: vec![entry("first"), entry("second")],
            partial: true,
        },
        ..LocalOptions::default()
    });
    let env = create(&harness.provider, "first").await;
    assert_eq!(
        harness.provider.spend_limit(&env).await.unwrap(),
        SpendLimit::Limit { usd_cents: 500 }
    );
    let report = harness
        .provider
        .usage(&UsageQuery {
            environment: Some(env),
            start: SystemTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    assert_eq!(report.entries, [entry("first")]);
    assert!(report.partial);
}

#[tokio::test]
async fn a_command_gets_only_the_stated_environment() {
    let harness = local();
    let env = create(&harness.provider, "env").await;
    std::fs::create_dir(harness.provider.workspace(&env).join("sub")).unwrap();
    let spec = ExecSpec::new(["sh", "-c", "pwd; echo \"$HOME|$GIVEN|${USER-unset}\""])
        .unwrap()
        .current_dir(RelPath::new("sub").unwrap())
        .env("GIVEN", "value")
        .unwrap();
    let mut stream = harness.provider.exec(&env, &spec).await.unwrap();
    let mut output = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stream.stdout, &mut output)
        .await
        .unwrap();
    let mut lines = output.lines();
    assert!(lines.next().unwrap().ends_with("/workspace/sub"));
    let values = lines.next().unwrap();
    assert!(values.ends_with("/home|value|unset"), "{values}");
}

#[tokio::test]
async fn creating_an_existing_name_is_refused() {
    let harness = local();
    let env = create(&harness.provider, "same").await;
    run(&harness.provider, &env, &["true"], b"").await;
    let spec = cloud::CreateSpec {
        name: cloud::EnvironmentName::new("same").unwrap(),
    };
    let error = harness.provider.create(&spec).await.unwrap_err();
    assert!(
        matches!(error, CloudError::AlreadyExists { .. }),
        "{error:?}"
    );
}

fn spec(name: &str) -> CreateSpec {
    CreateSpec {
        name: EnvironmentName::new(name).unwrap(),
    }
}

fn first_checkpoint(env: &EnvironmentId) -> CheckpointRef {
    CheckpointRef {
        environment: env.clone(),
        checkpoint: CheckpointId::new("cp-1"),
    }
}

#[tokio::test]
async fn a_reused_root_adopts_nothing_from_an_earlier_instance() {
    let root = tempfile::tempdir().unwrap();
    let earlier = LocalProvider::new(root.path(), LocalOptions::default());
    let env = create(&earlier, "a").await;
    shell(&earlier, &env, "echo earlier > file").await;
    earlier.checkpoint(&env, None).await.unwrap();
    drop(earlier);

    let later = LocalProvider::new(root.path(), LocalOptions::default());
    let refused = later.create(&spec("a")).await.unwrap_err();
    assert!(
        matches!(refused, CloudError::AlreadyExists { .. }),
        "{refused:?}"
    );
    let refused = later
        .fork(&first_checkpoint(&env), &spec("fork"))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, CloudError::NotFound { .. }),
        "{refused:?}"
    );
    // Leftover checkpoints alone keep the name taken too.
    std::fs::remove_dir_all(root.path().join("envs/a")).unwrap();
    let refused = later.create(&spec("a")).await.unwrap_err();
    assert!(
        matches!(refused, CloudError::AlreadyExists { .. }),
        "{refused:?}"
    );
    assert!(later.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_copy_leaves_no_checkpoint_or_environment() {
    let root = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(root.path(), LocalOptions::default());
    let env = create(&provider, "a").await;
    std::fs::write(provider.workspace(&env).join("file"), "content").unwrap();
    // A directory where the copy has to write a file stops it part way.
    let checkpoint = root.path().join("checkpoints/a/cp-1");
    std::fs::create_dir_all(checkpoint.join("workspace/file")).unwrap();
    let failed = provider.checkpoint(&env, None).await.unwrap_err();
    assert!(matches!(failed, CloudError::Io { .. }), "{failed:?}");
    let refused = provider
        .fork(&first_checkpoint(&env), &spec("fork"))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, CloudError::NotFound { .. }),
        "{refused:?}"
    );

    // A fork whose copy fails gives its name back.
    let completed = provider.checkpoint(&env, None).await.unwrap();
    std::fs::remove_dir_all(root.path().join("checkpoints/a").join(completed.as_str())).unwrap();
    let from = CheckpointRef {
        environment: env.clone(),
        checkpoint: completed,
    };
    let failed = provider.fork(&from, &spec("fork")).await.unwrap_err();
    assert!(matches!(failed, CloudError::Io { .. }), "{failed:?}");
    create(&provider, "fork").await;
}

#[test]
fn names_paths_and_commands_are_validated() {
    for name in ["", "1a", "-a", "A", "a_b", "a/b", &"a".repeat(64)] {
        assert!(cloud::EnvironmentName::new(name).is_err(), "{name}");
    }
    assert!(cloud::EnvironmentName::new("a".repeat(63)).is_ok());
    for path in ["", "/a", "..", "a/../b", "a//b", "a/", "./a", "a\0"] {
        assert!(
            matches!(RelPath::new(path), Err(CloudError::InvalidInput { .. })),
            "{path:?}"
        );
    }
    assert!(RelPath::new("a/..b/-c").is_ok());
    assert!(ExecSpec::new(Vec::<String>::new()).is_err());
    assert!(ExecSpec::new([""]).is_err());
    for name in ["", "a", "1A", "A-B", "A=B"] {
        assert!(
            ExecSpec::new(["true"]).unwrap().env(name, "v").is_err(),
            "{name}"
        );
    }
    assert!(ExecSpec::new(["true"]).unwrap().env("_A1", "v").is_ok());
}
