//! The Fly provider's harness over the fake, and what is asked of it alone.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use cloud::{
    Capabilities, CheckpointId, CheckpointRef, CloudError, CloudProvider, CreateSpec, EnvState,
    EnvironmentId, EnvironmentInfo, ExecOutcome, ExecSpec, ExecStream, FlyOptions, FlyProvider, Op,
    ProbeEvent, ProviderKind, RelPath, SessionKind, SpendLimit, UsageQuery, UsageReport, WsConnect,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

use crate::contract;
use crate::support::fly_fake::scripted::rig;
use crate::support::fly_fake::ws::FakeWs;
use crate::support::fly_fake::{
    Fake, FixtureOptions, FlyFixture, TOKEN, credentials, exit, fixture, frame, http_answer, lock,
    stream_message,
};
use crate::{Expect, Harness, create, run};

/// The harness wakes what it creates: the contract's exec cases need an awake environment,
/// and no provider wakes one by itself.
pub struct AwakeAfterCreate<P>(pub P);

#[async_trait]
impl<P: CloudProvider> CloudProvider for AwakeAfterCreate<P> {
    fn kind(&self) -> ProviderKind {
        self.0.kind()
    }
    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
    async fn create(&self, spec: &CreateSpec) -> Result<EnvironmentInfo, CloudError> {
        let info = self.0.create(spec).await?;
        self.0.wake(&info.id).await?;
        Ok(info)
    }
    async fn fork(
        &self,
        from: &CheckpointRef,
        spec: &CreateSpec,
    ) -> Result<EnvironmentInfo, CloudError> {
        let info = self.0.fork(from, spec).await?;
        self.0.wake(&info.id).await?;
        Ok(info)
    }
    async fn checkpoint(
        &self,
        env: &EnvironmentId,
        comment: Option<&str>,
    ) -> Result<CheckpointId, CloudError> {
        self.0.checkpoint(env, comment).await
    }
    async fn sleep(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.0.sleep(env).await
    }
    async fn wake(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.0.wake(env).await
    }
    async fn destroy(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.0.destroy(env).await
    }
    async fn list(&self) -> Result<Vec<EnvironmentInfo>, CloudError> {
        self.0.list().await
    }
    async fn usage(&self, query: &UsageQuery) -> Result<UsageReport, CloudError> {
        self.0.usage(query).await
    }
    async fn spend_limit(&self, env: &EnvironmentId) -> Result<SpendLimit, CloudError> {
        self.0.spend_limit(env).await
    }
    async fn exec(&self, env: &EnvironmentId, spec: &ExecSpec) -> Result<ExecStream, CloudError> {
        self.0.exec(env, spec).await
    }
}

pub struct Fly {
    pub provider: AwakeAfterCreate<FlyProvider>,
    pub fake: Arc<Fake>,
    pub rest: wiremock::MockServer,
    _store: tempfile::TempDir,
}

pub async fn fly_with(options: FixtureOptions) -> Fly {
    let FlyFixture {
        provider,
        fake,
        rest,
        store,
    } = fixture(options).await;
    Fly {
        provider: AwakeAfterCreate(provider),
        fake,
        rest,
        _store: store,
    }
}

pub async fn fly() -> Fly {
    fly_with(FixtureOptions::default()).await
}

impl Harness for Fly {
    fn provider(&self) -> &dyn CloudProvider {
        &self.provider
    }

    fn expect(&self) -> Expect {
        Expect {
            exits_proven: true,
            machine_verified: true,
            confirms_stop_and_start: true,
            checks_before_exec: false,
            reports_not_found: true,
            kills_exec_on_sleep: false,
            command_runs_locally: true,
            confirms_destroy: false,
        }
    }
}

#[cfg(target_os = "linux")]
mod upload {
    use std::path::PathBuf;

    use cloud::EnvironmentId;

    use super::{FixtureOptions, Fly, fly_with};
    use crate::upload::{UploadFixture, UploadHarness, upload_cases};

    impl UploadHarness for Fly {
        fn file(&self, env: &EnvironmentId, rel: &str) -> PathBuf {
            self.fake.workspace(env.as_str()).join(rel)
        }
    }

    async fn harness(fixture: UploadFixture) -> Fly {
        fly_with(FixtureOptions {
            path_prefix: fixture.path_prefix,
            ..FixtureOptions::default()
        })
        .await
    }

    upload_cases!(harness);
}

macro_rules! contract_cases {
    ($($name:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                contract::$name(&fly().await).await;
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
    unsupported_operations_are_refused,
    dropping_the_stream_ends_the_process,
    absent_environment,
    streams_carry_every_byte,
    wait_is_cancel_safe_and_kill_is_reported,
);

#[test]
fn a_region_cannot_be_chosen() {
    let (credentials, _store) = credentials(TOKEN);
    let options = FlyOptions {
        region: Some("nrt".to_owned()),
    };
    let refused = FlyProvider::new(options, Arc::clone(&credentials), "identity")
        .err()
        .unwrap();
    assert!(
        matches!(refused, CloudError::InvalidInput { what: "region" }),
        "{refused:?}"
    );
    let provider = FlyProvider::new(FlyOptions::default(), credentials, "identity").unwrap();
    assert_eq!(provider.kind(), ProviderKind::Fly);
}

/// The text of a command's output, which must exit 0.
async fn output(fly: &Fly, env: &EnvironmentId, spec: &ExecSpec) -> String {
    let mut stream = fly.provider.exec(env, spec).await.unwrap();
    drop(stream.stdin);
    let mut output = String::new();
    stream.stdout.read_to_string(&mut output).await.unwrap();
    assert_eq!(stream.control.wait().await.unwrap(), ExecOutcome::Exited(0));
    output
}

#[tokio::test]
async fn special_characters_reach_the_command_unchanged() {
    let fly = fly().await;
    let env = create(&fly.provider, "quoting").await;
    let arguments = ["a&id=1", "b=c", "d+e", "f%20g", "h i", "#j", "?k", "\u{fc}"];
    let value = "v&output_offset=5";
    let mut argv = vec!["sh", "-c", r#"printf '%s\n' "$K" "$@""#, "sh"];
    argv.extend(arguments);
    let spec = ExecSpec::new(argv.clone())
        .unwrap()
        .env("K", value)
        .unwrap();
    let printed = output(&fly, &env, &spec).await;
    let expected: Vec<&str> = std::iter::once(value).chain(arguments).collect();
    assert_eq!(printed.lines().collect::<Vec<_>>(), expected);

    let execs = lock(&fly.fake.execs);
    let command = execs.last().unwrap();
    assert_eq!(command.argv, argv);
    let query = command.target.split_once('?').unwrap().1;
    for (key, _) in url::form_urlencoded::parse(query.as_bytes()) {
        assert!(
            ["cmd", "env", "dir", "tty"].contains(&key.as_ref()),
            "{key}"
        );
    }
}

#[tokio::test]
async fn the_directory_is_made_or_tested_before_the_command() {
    let fly = fly().await;
    let env = create(&fly.provider, "dirs").await;
    let root = fly.fake.workspace("dirs");

    // The root is made, and nothing of the command goes into the check.
    let spec = ExecSpec::new(["sh", "-c", "pwd"])
        .unwrap()
        .env("CDPATH", "/")
        .unwrap()
        .env("HOME", "/nonexistent")
        .unwrap();
    let printed = output(&fly, &env, &spec).await;
    assert!(printed.trim_end().ends_with("/dirs/workspace"), "{printed}");
    {
        let execs = lock(&fly.fake.execs);
        assert_eq!(execs[0].argv, ["mkdir", "-p", "--", root.to_str().unwrap()]);
        let query = execs[0].target.split_once('?').unwrap().1;
        for (key, _) in url::form_urlencoded::parse(query.as_bytes()) {
            assert!(["cmd", "tty"].contains(&key.as_ref()), "{key}");
        }
    }

    // A directory named like an option is a directory.
    std::fs::create_dir(root.join("-")).unwrap();
    let spec = ExecSpec::new(["sh", "-c", "pwd"])
        .unwrap()
        .current_dir(RelPath::new("-").unwrap())
        .env("CDPATH", "/")
        .unwrap();
    let printed = output(&fly, &env, &spec).await;
    assert!(
        printed.trim_end().ends_with("/dirs/workspace/-"),
        "{printed}"
    );
    assert_eq!(
        lock(&fly.fake.execs)[2].argv,
        ["test", "-d", root.join("-").to_str().unwrap()]
    );

    // A missing directory is refused and the command is not sent.
    let spec = ExecSpec::new(["true"])
        .unwrap()
        .current_dir(RelPath::new("missing").unwrap());
    let refused = fly.provider.exec(&env, &spec).await.unwrap_err();
    assert!(
        matches!(
            refused,
            CloudError::InvalidInput {
                what: "working directory"
            }
        ),
        "{refused:?}"
    );
    assert_eq!(fly.fake.count_execs(|argv| argv == ["true"]), 0);
}

#[tokio::test]
async fn destroy_is_asked_once_and_never_confirmed() {
    let fly = fly().await;
    let deleted = create(&fly.provider, "deleted").await;
    let refused = fly.provider.destroy(&deleted).await.unwrap_err();
    assert!(
        matches!(refused, CloudError::NotConfirmed { op: Op::Destroy }),
        "{refused:?}"
    );
    let deletes = fly
        .rest
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.method.as_str() == "DELETE")
        .count();
    assert_eq!(deletes, 1);

    fly.fake.deleting_mode.store(true, Ordering::SeqCst);
    let kept = create(&fly.provider, "kept").await;
    let refused = fly.provider.destroy(&kept).await.unwrap_err();
    assert!(
        matches!(refused, CloudError::NotConfirmed { op: Op::Destroy }),
        "{refused:?}"
    );
    let listed = fly.provider.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, EnvState::Transitioning);
}

/// The status of the fake's answer to a raw upgrade request.
async fn answered(fake: &Arc<Fake>, target: &str, headers: &[(&str, &str)]) -> u16 {
    let mut socket = FakeWs(Arc::clone(fake)).connect().await.unwrap();
    let mut request = format!("GET {target} HTTP/1.1\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut status = [0; 12];
    socket.read_exact(&mut status).await.unwrap();
    std::str::from_utf8(&status[9..]).unwrap().parse().unwrap()
}

#[tokio::test]
async fn the_fake_starts_nothing_it_has_not_checked() {
    let fly = fly().await;
    create(&fly.provider, "box").await;
    create(&fly.provider, "other").await;
    fly.provider
        .0
        .create(&CreateSpec {
            name: cloud::EnvironmentName::new("cold").unwrap(),
        })
        .await
        .unwrap();
    let fake = &fly.fake;
    let root = fake.workspace("box").to_string_lossy().into_owned();
    let other = fake.workspace("other").to_string_lossy().into_owned();
    let bearer = format!("Bearer {TOKEN}");
    let accepted = [
        ("Authorization", bearer.as_str()),
        ("Sprites-Api-Version", "2026-12-01"),
    ];
    let encoded = |name: &str, argv: &[&str], directory: Option<&str>, extra: &str| {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        for argument in argv {
            query.append_pair("cmd", argument);
        }
        if let Some(directory) = directory {
            query.append_pair("dir", directory);
        }
        format!("/v1/sprites/{name}/exec?{}{extra}", query.finish())
    };
    let target = |name: &str, argv: &[&str], directory: Option<&str>| {
        encoded(name, argv, directory, "&tty=false")
    };
    let valid = target("box", &["true"], Some(&root));

    let wrong_token = [("Authorization", "Bearer other-token"), accepted[1]];
    assert_eq!(answered(fake, &valid, &wrong_token).await, 401);
    assert_eq!(answered(fake, &valid, &accepted[..1]).await, 400);

    let temporary = "./.evorch-upload.AAAAAAAAAA";
    let refused = [
        ("/v1/sprites/box/execute?cmd=true&tty=false".to_owned(), 404),
        (target("absent", &["true"], Some(&root)), 404),
        (target("cold", &["true"], Some(&root)), 409),
        (
            encoded("box", &["true"], Some(&root), "&tty=false&id=1"),
            400,
        ),
        (
            encoded("box", &["true"], Some(&root), "&tty=false&output_offset=1"),
            400,
        ),
        (encoded("box", &["true"], Some(&root), "&tty=true"), 400),
        (target("box", &["bash"], Some(&root)), 400),
        (target("box", &["true"], Some("/")), 400),
        (target("box", &["true"], Some(&format!("{root}/.."))), 400),
        (
            target("box", &["rm", "-rf", "--", temporary], Some(&root)),
            400,
        ),
        (
            target(
                "box",
                &["rm", "-f", "--", "./../.evorch-upload.AAAAAAAAAA"],
                Some(&root),
            ),
            400,
        ),
        (
            target("box", &["rm", "-f", "--", "./file"], Some(&root)),
            400,
        ),
        (target("box", &["rm", "-f", temporary], Some(&root)), 400),
        (target("box", &["mkdir", "-p", "--", &other], None), 400),
        (target("box", &["test", "-d", "/etc"], None), 400),
    ];
    let spawned = fake.spawns.load(Ordering::SeqCst);
    for (target, status) in refused {
        assert_eq!(answered(fake, &target, &accepted).await, status, "{target}");
    }
    assert_eq!(fake.spawns.load(Ordering::SeqCst), spawned);
    // The control: the accepted form does start.
    assert_eq!(answered(fake, &valid, &accepted).await, 101);
}

/// An exec of `true` in `cwd`, whose directory check the caller then plays.
fn checked_in(cwd: Option<&str>) -> ExecSpec {
    let spec = ExecSpec::new(["true"]).unwrap();
    match cwd {
        Some(cwd) => spec.current_dir(RelPath::new(cwd).unwrap()),
        None => spec,
    }
}

#[tokio::test]
async fn only_an_exit_0_of_the_check_lets_the_command_be_sent() {
    for (cwd, code, invalid) in [
        (Some("sub"), 1, true),
        (None, 1, false),
        (Some("sub"), 2, false),
    ] {
        let mut rig = rig(false);
        let exec = rig.start(checked_in(cwd));
        let mut check = rig.sessions.recv().await.unwrap();
        assert!(check.request.values("dir").is_empty());
        check.open().await;
        check.send(&exit(code)).await;
        let error = exec.await.unwrap().unwrap_err();
        if invalid {
            assert!(matches!(
                error,
                CloudError::InvalidInput {
                    what: "working directory"
                }
            ));
        } else {
            assert!(
                matches!(error, CloudError::NotConfirmed { op: Op::Exec }),
                "{cwd:?} {code}: {error:?}"
            );
        }
        assert_eq!(rig.connects(), 1);
    }
}

#[tokio::test]
async fn a_check_without_an_exit_is_not_confirmed_and_a_refusal_is_passed_on() {
    // The stream ends, and the session never opens.
    for open in [true, false] {
        let mut rig = rig(false);
        let exec = rig.start(checked_in(None));
        let mut check = rig.sessions.recv().await.unwrap();
        if open {
            check.open().await;
        }
        drop(check);
        let error = exec.await.unwrap().unwrap_err();
        assert!(
            matches!(error, CloudError::NotConfirmed { op: Op::Exec }),
            "{open}: {error:?}"
        );
        assert_eq!(rig.connects(), 1);
    }

    let mut rig = rig(false);
    let exec = rig.start(checked_in(None));
    let mut check = rig.sessions.recv().await.unwrap();
    check.send(&http_answer(401, "", "{}")).await;
    let error = exec.await.unwrap().unwrap_err();
    assert!(
        matches!(error, CloudError::Unauthorized { op: Op::Exec }),
        "{error:?}"
    );
    assert_eq!(rig.connects(), 1);
}

#[tokio::test]
async fn a_check_that_prints_too_much_is_cut_off() {
    let mut rig = rig(false);
    let exec = rig.start(checked_in(None));
    let mut check = rig.sessions.recv().await.unwrap();
    check.open().await;
    // Far over the check's limit, in messages within the socket's.
    for _ in 0..64 {
        check.send(&stream_message(1, &[b'x'; 16 * 1024])).await;
    }
    let error = exec.await.unwrap().unwrap_err();
    assert!(
        matches!(error, CloudError::NotConfirmed { op: Op::Exec }),
        "{error:?}"
    );
    rig.until(SessionKind::Prepare, |event| event == ProbeEvent::TaskEnded)
        .await;
    assert_eq!(rig.connects(), 1);
}

#[tokio::test]
async fn a_check_that_stays_alive_without_ending_runs_out_of_time() {
    let mut rig = rig(false);
    let exec = rig.start(checked_in(None));
    let mut check = rig.sessions.recv().await.unwrap();
    check.open().await;
    rig.until(SessionKind::Prepare, |event| {
        event == ProbeEvent::AwaitingSocket
    })
    .await;
    tokio::time::pause();
    let started = Instant::now();
    // Pings keep the socket alive past every limit on silence.
    for _ in 0..2 {
        tokio::time::advance(Duration::from_secs(20)).await;
        check.send(&frame(9, b"alive")).await;
        while check.frame().await.unwrap().0 != 10 {}
    }
    let error = exec.await.unwrap().unwrap_err();
    assert!(
        matches!(error, CloudError::NotConfirmed { op: Op::Exec }),
        "{error:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(90));
    rig.until(SessionKind::Prepare, |event| event == ProbeEvent::TaskEnded)
        .await;
    assert_eq!(rig.connects(), 1);
}

#[cfg(target_os = "linux")]
mod publish {
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    use cloud::UploadReject;

    use super::*;
    use crate::support::fly_fake::{Action, FakeEvent};

    fn publishing(argv: &[String]) -> bool {
        argv.get(2)
            .is_some_and(|script| script.contains("published"))
    }

    fn staging(argv: &[String]) -> bool {
        argv.get(2).is_some_and(|script| script.contains("mktemp"))
    }

    async fn upload(fly: &Fly, env: &EnvironmentId, data: &str) -> Result<(), CloudError> {
        let data = Box::new(Cursor::new(data.as_bytes().to_vec()));
        fly.provider
            .upload(env, &RelPath::new("file").unwrap(), 0o640, data)
            .await
    }

    async fn holding_old() -> (Fly, EnvironmentId) {
        let fly = fly().await;
        let env = create(&fly.provider, "box").await;
        upload(&fly, &env, "old").await.unwrap();
        lock(&fly.fake.execs).clear();
        (fly, env)
    }

    fn content(fly: &Fly) -> String {
        std::fs::read_to_string(fly.fake.workspace("box").join("file")).unwrap()
    }

    fn temporaries(fly: &Fly) -> usize {
        std::fs::read_dir(fly.fake.workspace("box"))
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_string_lossy().starts_with(".evorch-upload.")
            })
            .count()
    }

    fn removes(fly: &Fly) -> usize {
        fly.fake.count_execs(|argv| argv[0] == "rm")
    }

    /// The publication runs and the connection breaks before `session_info`, so `exec`
    /// itself fails.
    #[tokio::test]
    async fn a_publication_cut_before_session_info_after_it_ran_is_unknown() {
        let (fly, env) = holding_old().await;
        let mut events = fly.fake.events();
        fly.fake.on_request(|_, argv| {
            if publishing(argv) {
                Action::CutAfterRequest {
                    run_child: true,
                    send_101: true,
                }
            } else {
                Action::Normal
            }
        });
        let result = upload(&fly, &env, "new").await;
        assert!(
            matches!(result, Err(CloudError::OutcomeUnknown { op: Op::Upload })),
            "{result:?}"
        );
        loop {
            if let FakeEvent::ChildExited { argv, code } = events.recv().await.unwrap()
                && publishing(&argv)
            {
                assert_eq!(code, Some(0));
                break;
            }
        }
        assert_eq!(content(&fly), "new");
        assert_eq!(fly.fake.count_execs(publishing), 1);
        assert_eq!(removes(&fly), 0);
        assert_eq!(temporaries(&fly), 0);
    }

    #[tokio::test]
    async fn a_publication_cut_before_it_ran_is_unknown_too() {
        for send_101 in [true, false] {
            let (fly, env) = holding_old().await;
            fly.fake.on_request(move |_, argv| {
                if publishing(argv) {
                    Action::CutAfterRequest {
                        run_child: false,
                        send_101,
                    }
                } else {
                    Action::Normal
                }
            });
            let result = upload(&fly, &env, "new").await;
            assert!(
                matches!(result, Err(CloudError::OutcomeUnknown { op: Op::Upload })),
                "{send_101}: {result:?}"
            );
            assert_eq!(content(&fly), "old");
            assert_eq!(fly.fake.count_execs(publishing), 1);
        }
    }

    #[tokio::test]
    async fn a_publication_that_cannot_connect_is_not_sent() {
        let (fly, env) = holding_old().await;
        // Stage: check, command. Publication: check, command.
        fly.fake.fail_connect_at(4);
        let result = upload(&fly, &env, "new").await;
        assert!(
            matches!(result, Err(CloudError::Unreachable { op: Op::Exec })),
            "{result:?}"
        );
        assert_eq!(fly.fake.count_execs(publishing), 0);
        assert_eq!(lock(&fly.fake.execs).len(), 3);
        assert_eq!(content(&fly), "old");
    }

    #[tokio::test]
    async fn a_failed_check_of_the_publication_is_not_confirmed() {
        let tools = tempfile::tempdir().unwrap();
        let flag = tools.path().join("fail");
        // `mkdir` fails once the flag is there. It is raised for the second directory check,
        // which is the publication's.
        let script = format!(
            "#!/bin/sh\n[ -e '{}' ] && exit 1\nPATH=${{PATH#*:}} exec mkdir \"$@\"\n",
            flag.display()
        );
        let mkdir = tools.path().join("mkdir");
        std::fs::write(&mkdir, script).unwrap();
        std::fs::set_permissions(&mkdir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fly = fly_with(FixtureOptions {
            path_prefix: Some(tools.path().to_owned()),
            ..FixtureOptions::default()
        })
        .await;
        let env = create(&fly.provider, "box").await;
        upload(&fly, &env, "old").await.unwrap();
        lock(&fly.fake.execs).clear();

        let checks = Mutex::new(0);
        fly.fake.on_request(move |_, argv| {
            if argv[0] == "mkdir" {
                let mut checks = lock(&checks);
                *checks += 1;
                if *checks == 2 {
                    std::fs::write(&flag, "").unwrap();
                }
            }
            Action::Normal
        });
        let result = upload(&fly, &env, "new").await;
        assert!(
            matches!(result, Err(CloudError::NotConfirmed { op: Op::Exec })),
            "{result:?}"
        );
        assert_eq!(fly.fake.count_execs(publishing), 0);
        assert_eq!(content(&fly), "old");
    }

    #[tokio::test]
    async fn a_cut_transfer_rejects_the_upload() {
        let (fly, env) = holding_old().await;
        fly.fake.on_request(|_, argv| {
            if staging(argv) {
                Action::CutAfterRequest {
                    run_child: false,
                    send_101: true,
                }
            } else {
                Action::Normal
            }
        });
        let result = upload(&fly, &env, "new").await;
        assert!(
            matches!(
                result,
                Err(CloudError::UploadRejected {
                    reason: UploadReject::TransferFailed
                })
            ),
            "{result:?}"
        );
        assert_eq!(fly.fake.count_execs(publishing), 0);
        assert_eq!(content(&fly), "old");
    }
}

/// An exec reads its input and ends as the command did.
#[tokio::test]
async fn a_command_that_reads_nothing_still_ends() {
    let fly = fly().await;
    let env = create(&fly.provider, "unread").await;
    let (printed, outcome) = run(&fly.provider, &env, &["true"], &[0; 256 * 1024]).await;
    assert!(printed.is_empty());
    assert_eq!(outcome, ExecOutcome::Exited(0));
}
