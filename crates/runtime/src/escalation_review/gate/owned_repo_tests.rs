use std::{
    collections::VecDeque,
    ffi::OsString,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use event_bus::{EventBus, EventKind};
use providers::FinishReason;
use sandbox::Sandbox;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
use tokio::sync::Notify;
use tools::tools::shell_escalation::ShellExecutionContext;

use super::*;
use crate::{
    RunId,
    escalation_review::{CONSECUTIVE_DENIAL_LIMIT, QuickModelReviewer, support},
};

#[path = "../../../tests/support/fake_gh.rs"]
mod fake_gh;
#[path = "../../../tests/support/paused_process_clock.rs"]
mod paused_process_clock;

#[cfg(unix)]
use fake_gh::FakeGh;
use fake_gh::{OWN_REPO_JSON, USER_JSON};

fn pinned(command: &str) -> Call {
    match parse(command) {
        Parsed::Pinned(call) => call,
        other => panic!("{command:?} parsed as {other:?}"),
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

const ACCEPTED: &[(&str, &[&str])] = &[
    (
        "gh issue create --repo owner/repo --title T --body B",
        &[
            "issue",
            "create",
            "--repo=github.com/owner/repo",
            "--title=T",
            "--body=B",
        ],
    ),
    (
        "gh issue create -R github.com/owner/repo -t 'Fix it' -b \"Body: a=b\" -l bug -l 'good first'",
        &[
            "issue",
            "create",
            "--repo=github.com/owner/repo",
            "--title=Fix it",
            "--body=Body: a=b",
            "--label=bug",
            "--label=good first",
        ],
    ),
    (
        "gh issue create --repo=Owner/Repo --title=-x --body=a=b",
        &[
            "issue",
            "create",
            "--repo=github.com/Owner/Repo",
            "--title=-x",
            "--body=a=b",
        ],
    ),
    (
        "gh issue comment 12 --repo owner/repo --body hi",
        &[
            "issue",
            "comment",
            "12",
            "--repo=github.com/owner/repo",
            "--body=hi",
        ],
    ),
    (
        "gh issue comment --body hi 12 -R owner/repo",
        &[
            "issue",
            "comment",
            "12",
            "--repo=github.com/owner/repo",
            "--body=hi",
        ],
    ),
    (
        "gh pr comment https://github.com/owner/repo/pull/7 --body hi",
        &[
            "pr",
            "comment",
            "7",
            "--repo=github.com/owner/repo",
            "--body=hi",
        ],
    ),
    (
        "gh issue comment https://github.com/owner/repo/issues/9 -R OWNER/REPO -b hi",
        &[
            "issue",
            "comment",
            "9",
            "--repo=github.com/owner/repo",
            "--body=hi",
        ],
    ),
    (
        "gh issue create --repo owner/repo --title 'a'\"b\"c --body 'multi\nline body'",
        &[
            "issue",
            "create",
            "--repo=github.com/owner/repo",
            "--title=abc",
            "--body=multi\nline body",
        ],
    ),
    (
        "gh pr comment 3 --repo owner/repo --body \"it's fine #1\"",
        &[
            "pr",
            "comment",
            "3",
            "--repo=github.com/owner/repo",
            "--body=it's fine #1",
        ],
    ),
    (
        "gh issue create --repo owner/repo --title a#b --body 'x #y'",
        &[
            "issue",
            "create",
            "--repo=github.com/owner/repo",
            "--title=a#b",
            "--body=x #y",
        ],
    ),
];

#[test]
fn accepted_commands_become_the_fixed_argument_vector() {
    for (command, args) in ACCEPTED {
        assert_eq!(pinned(command).args, strings(args), "{command}");
    }
    let call = pinned("gh issue comment https://github.com/o/r/issues/5 -b x");
    assert_eq!(call.kind, Kind::IssueComment(5));
    assert_eq!(call.repo.owner, "o");
    assert_eq!(
        pinned("gh pr comment 8 -R o/r -b x").kind,
        Kind::PrComment(8)
    );
    assert_eq!(
        pinned("gh issue create -R o/r -t t -b b").kind,
        Kind::IssueCreate
    );
}

#[test]
fn everything_else_takes_the_ordinary_review() {
    let base = "gh issue create --repo o/r --title t --body b";
    let long_body = "x".repeat(MAX_COMMAND_BYTES);
    let other = [
        // Shell syntax beyond words and quotes.
        format!("{base} && echo x"),
        format!("{base} ; echo x"),
        format!("{base} | cat"),
        format!("{base} || true"),
        format!("{base} &"),
        format!("{base}\nrm -rf x"),
        format!("{base} $(id)"),
        format!("{base} `id`"),
        format!("{base} $V"),
        format!("{base} > f"),
        format!("{base} < f"),
        format!("{base} 2>&1"),
        format!("( {base} )"),
        format!("{{ {base}; }}"),
        format!("X=1 {base}"),
        format!("{base} *"),
        format!("{base} ?"),
        format!("{base} [a]"),
        format!("{base} ~"),
        format!("{base} \\n"),
        format!("{base} #comment"),
        format!("{base} 'unclosed"),
        "gh issue create --repo o/r --title t --body \"a $b\"".into(),
        "gh issue create --repo o/r --title t --body \"a `b`\"".into(),
        "gh issue create --repo o/r --title t --body \"a \\\"b\"".into(),
        format!("{base} \u{fc}"),
        // Other commands and options.
        "command gh issue create --repo o/r --title t --body b".into(),
        "/usr/bin/gh issue create --repo o/r --title t --body b".into(),
        "gh pr merge 1 --repo o/r".into(),
        "gh pr comment feature-branch --repo o/r --body b".into(),
        "gh pr comment --repo o/r --body b".into(),
        "gh issue comment 1 2 --repo o/r -b x".into(),
        format!("{base} --body-file f"),
        format!("{base} -F f"),
        format!("{base} --template t"),
        format!("{base} --editor"),
        format!("{base} -e"),
        format!("{base} --web"),
        format!("{base} -w"),
        format!("{base} --attach f"),
        format!("{base} --recover x"),
        format!("{base} --project p"),
        format!("{base} -p p"),
        format!("{base} --assignee a"),
        format!("{base} -a me"),
        format!("{base} --milestone m"),
        format!("{base} --type bug"),
        format!("{base} --yes"),
        format!("{base} --help"),
        format!("{base} -h"),
        format!("{base} --"),
        "gh issue comment 1 --repo o/r --body b --edit-last".into(),
        "gh issue comment 1 --repo o/r --body b --delete-last".into(),
        "gh issue comment 1 --repo o/r --body b --create-if-none".into(),
        "gh issue comment 1 --repo o/r --body b --title t".into(),
        "gh issue comment 1 --repo o/r --body b --label l".into(),
        // Option shapes.
        "gh issue create --repo o/r -tX --body b".into(),
        "gh issue create --repo o/r -t=x --body b".into(),
        "gh issue create --repo o/r --title a --title b --body b".into(),
        "gh issue create --repo o/r --body a -b b --title t".into(),
        "gh issue create --repo o/r --repo o/r --title t --body b".into(),
        "gh issue create --repo o/r --title -x --body b".into(),
        "gh issue create --repo o/r --title t --body b --label ''".into(),
        "gh issue create --repo o/r --title t --body".into(),
        // Repository shapes.
        "gh issue comment https://github.com/o/r/issues/1 -R a/b -b x".into(),
        "gh issue create --repo gitlab.com/o/r --title t --body b".into(),
        "gh issue create --repo o/.. --title t --body b".into(),
        "gh issue create --repo a/b/c --title t --body b".into(),
        "gh issue create --repo o/r.git --title t --body b".into(),
        "gh issue create --repo http://github.com/o/r --title t --body b".into(),
        "gh issue create --repo https://github.com/o/r --title t --body b".into(),
        "gh issue create --repo o/r/files --title t --body b".into(),
        "gh issue create --repo o/r?q --title t --body b".into(),
        "gh issue create --repo o --title t --body b".into(),
        "gh issue create --repo -o/r --title t --body b".into(),
        "gh issue comment https://github.com/o/r/issues/1/files -b x".into(),
        "gh issue comment https://github.com/o/r/issues/1?x -b x".into(),
        "gh issue comment https://github.com/o/r/pull/1 -b x".into(),
        "gh pr comment https://github.com/o/r/issues/1 -b x".into(),
        "gh issue comment http://github.com/o/r/issues/1 -b x".into(),
        "gh issue comment 01 -R o/r -b x".into(),
        "gh issue comment 0 -R o/r -b x".into(),
        "gh issue comment 12345678901 -R o/r -b x".into(),
        // Missing parts.
        "gh issue create --repo o/r --title t".into(),
        "gh issue create --repo o/r --body b".into(),
        "gh issue create --repo o/r --title '' --body b".into(),
        "gh issue create --repo o/r --title t --body ''".into(),
        "gh issue comment 1 --repo o/r".into(),
        "gh issue comment 1 --repo o/r --body ''".into(),
        format!("gh issue create --repo o/r --title t --body {long_body}"),
    ];
    for command in &other {
        assert_eq!(parse(command), Parsed::Other, "{command}");
    }
}

#[test]
fn a_missing_repository_is_told_apart_from_a_malformed_call() {
    for command in [
        "gh issue create --title t --body b",
        "gh issue comment 5 --body b",
        "gh pr comment 5 -b x",
    ] {
        assert_eq!(parse(command), Parsed::MissingRepo, "{command}");
    }
    assert!(matches!(
        parse("gh issue comment https://github.com/o/r/issues/5 -b x"),
        Parsed::Pinned(_)
    ));
    for command in [
        "gh issue create --title t",
        "gh pr comment feature --body b",
        "gh issue create --title t --body b && x",
        "gh pr merge 5",
    ] {
        assert_eq!(parse(command), Parsed::Other, "{command}");
    }
}

#[cfg(unix)]
#[test]
fn the_word_split_agrees_with_sh() {
    let sh = std::fs::canonicalize(
        std::env::split_paths(&std::env::var_os("PATH").expect("search path"))
            .map(|dir| dir.join("sh"))
            .find(|path| path.is_file())
            .expect("sh"),
    )
    .expect("sh path");
    let mut commands: Vec<&str> = ACCEPTED.iter().map(|(command, _)| *command).collect();
    commands.extend([
        "gh a#b 'x y'\"z w\"q  '' \"\"",
        "gh 'a\nb'\tc",
        "gh \"a'b\" 'c\"d'",
    ]);
    for command in commands {
        let tail = command.strip_prefix("gh").expect("starts with gh");
        let output = std::process::Command::new(&sh)
            .arg("-c")
            .arg(format!("printf '%s\\0'{tail}"))
            .output()
            .expect("sh runs");
        assert!(output.status.success(), "{command}");
        let by_sh: Vec<String> = output
            .stdout
            .split(|byte| *byte == 0)
            .map(|word| String::from_utf8(word.to_vec()).expect("utf-8"))
            .collect();
        let mut expected = words(command).expect("words");
        // `printf` has no program word; the trailing empty piece is the last NUL.
        expected.remove(0);
        assert_eq!(by_sh[..by_sh.len() - 1], expected[..], "{command}");
    }
}

#[test]
fn a_secret_assembled_from_quoted_pieces_is_caught_in_every_field() {
    let token = format!("ghp_{}", "a".repeat(36));
    let pieces = format!("'ghp_''{}'", "a".repeat(36));
    for (field, command) in [
        (
            "body",
            format!("gh issue create --repo o/r --title t --body {pieces}"),
        ),
        (
            "title",
            format!("gh issue create --repo o/r --title {pieces} --body b"),
        ),
        (
            "label",
            format!("gh issue create --repo o/r --title t --body b --label {pieces}"),
        ),
        (
            "comment",
            format!("gh issue comment 1 --repo o/r --body {pieces}"),
        ),
        (
            "missing repo",
            format!("gh issue comment 1 --body {pieces}"),
        ),
    ] {
        assert!(
            !leaks_secret(&command, &[]),
            "the raw text hides the token in {field}"
        );
        assert_eq!(parse(&command), Parsed::Other, "{field}");
    }
    let plain = format!("gh issue create --repo o/r --title t --body {token}");
    assert_eq!(parse(&plain), Parsed::Other);
    assert!(matches!(
        parse("gh issue create --repo o/r --title t --body fine"),
        Parsed::Pinned(_)
    ));
}

struct FixedEnv {
    vars: Vec<(OsString, OsString)>,
    captures: AtomicUsize,
}

impl FixedEnv {
    fn new(vars: &[(&str, &str)]) -> Arc<Self> {
        Arc::new(Self {
            vars: vars
                .iter()
                .map(|(name, value)| (OsString::from(name), OsString::from(value)))
                .collect(),
            captures: AtomicUsize::new(0),
        })
    }
}

impl EnvSource for FixedEnv {
    fn capture(&self) -> Vec<(OsString, OsString)> {
        self.captures.fetch_add(1, Ordering::SeqCst);
        self.vars.clone()
    }
}

fn host() -> Arc<dyn Sandbox> {
    sandbox::composition::unsandboxed()
}

async fn pin_with(
    extra: &[(&str, &str)],
    inherited: &FixedEnv,
) -> Result<PinnedLaunch, Unavailable> {
    let extra: Vec<(String, String)> = extra
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let sandbox = host();
    pin(
        PinHost {
            sandbox: &*sandbox,
            extra_env: &extra,
        },
        inherited,
    )
    .await
}

fn entry(launch: &PinnedLaunch, name: &str) -> Option<OsString> {
    launch
        .env
        .entries()
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
}

#[cfg(unix)]
#[tokio::test]
async fn gh_is_taken_from_the_path_that_wins_and_resolved_once() {
    let dir = tempfile::tempdir().expect("dir");
    let real = dir.path().join("real");
    std::fs::create_dir(&real).expect("real dir");
    let tool = real.join("gh-real");
    std::fs::write(&tool, "#!/bin/sh\n").expect("tool");
    std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("mode");
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).expect("bin dir");
    std::os::unix::fs::symlink(&tool, bin.join("gh")).expect("link");
    let inherited = FixedEnv::new(&[("PATH", "relative:/also/not/used"), ("OR_SENT", "sentinel")]);
    // The path the shell adds to its commands wins over the inherited one.
    let launch = pin_with(&[("PATH", bin.to_str().expect("utf-8"))], &inherited)
        .await
        .expect("pinned");
    assert_eq!(
        launch.program,
        std::fs::canonicalize(&tool)
            .expect("canonical")
            .to_str()
            .unwrap()
    );
    assert_eq!(launch.cwd, PathBuf::from("/"));
    assert_eq!(entry(&launch, "OR_SENT"), Some("sentinel".into()));
    assert_eq!(entry(&launch, "GH_TELEMETRY"), Some("0".into()));
    assert_eq!(entry(&launch, "GH_PROMPT_DISABLED"), Some("1".into()));
    assert_eq!(inherited.captures.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn an_unusable_path_or_host_is_left_to_the_ordinary_review() {
    let dir = tempfile::tempdir().expect("dir");
    let abs = dir.path().to_str().expect("utf-8").to_owned();
    let gh = dir.path().join("gh");
    std::fs::write(&gh, "#!/bin/sh\n").expect("gh");
    // Present but not executable: the lookup passes over it.
    assert_eq!(
        pin_with(&[("PATH", &abs)], &FixedEnv::new(&[])).await.err(),
        Some(Unavailable::NoGh)
    );
    std::fs::set_permissions(&gh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("mode");
    for (path, expected) in [
        (format!("relative:{abs}"), Unavailable::BadPath),
        (format!("{abs}:"), Unavailable::BadPath),
        (String::new(), Unavailable::BadPath),
    ] {
        assert_eq!(
            pin_with(&[("PATH", &path)], &FixedEnv::new(&[]))
                .await
                .err(),
            Some(expected),
            "{path:?}"
        );
    }
    assert_eq!(
        pin_with(&[], &FixedEnv::new(&[])).await.err(),
        Some(Unavailable::NoPath)
    );
    assert_eq!(
        pin_with(
            &[("PATH", &abs), ("GH_HOST", "ghe.example.com")],
            &FixedEnv::new(&[])
        )
        .await
        .err(),
        Some(Unavailable::BadHost)
    );
    let foreign = Arc::new(FixedEnv {
        vars: vec![
            (OsString::from("PATH"), OsString::from(&abs)),
            (OsString::from("GH_HOST"), OsString::from_vec(vec![0xff])),
        ],
        captures: AtomicUsize::new(0),
    });
    assert_eq!(
        pin_with(&[], &foreign).await.err(),
        Some(Unavailable::BadHost)
    );
    for allowed in ["github.com", ""] {
        pin_with(&[("PATH", &abs), ("GH_HOST", allowed)], &FixedEnv::new(&[]))
            .await
            .expect("an unset or github.com host is fine");
    }
}

#[tokio::test]
async fn a_host_that_rewrites_the_command_cannot_be_pinned() {
    struct Rewriting;
    impl Sandbox for Rewriting {
        fn wrap(
            &self,
            spec: sandbox::CommandSpec,
        ) -> Result<sandbox::WrappedCommand, sandbox::SandboxError> {
            Ok(sandbox::WrappedCommand {
                fds: Default::default(),
                program: "bwrap".into(),
                args: vec![spec.program],
                cwd: spec.cwd,
                inherit_env: true,
                env: Vec::new(),
            })
        }
    }
    let error = pin(
        PinHost {
            sandbox: &Rewriting,
            extra_env: &[],
        },
        &*FixedEnv::new(&[]),
    )
    .await
    .err();
    assert_eq!(error, Some(Unavailable::HostChanged));
}

type RecordedCall = (Vec<String>, Vec<(OsString, OsString)>);

struct ScriptedRunner {
    answers: Mutex<VecDeque<Result<Vec<u8>, Unavailable>>>,
    calls: Mutex<Vec<RecordedCall>>,
    /// Holds the first call: (entered, release).
    hold: Option<(Arc<Notify>, Arc<Notify>)>,
}

impl ScriptedRunner {
    fn new(answers: Vec<Result<&str, Unavailable>>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(
                answers
                    .into_iter()
                    .map(|answer| answer.map(|text| text.as_bytes().to_vec()))
                    .collect(),
            ),
            calls: Mutex::default(),
            hold: None,
        })
    }

    fn holding(
        answers: Vec<Result<&str, Unavailable>>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    ) -> Arc<Self> {
        let mut runner = Self::new(answers);
        Arc::get_mut(&mut runner).expect("unshared").hold = Some((entered, release));
        runner
    }

    fn owned() -> Arc<Self> {
        Self::new(vec![Ok(USER_JSON), Ok(OWN_REPO_JSON)])
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .expect("calls")
            .iter()
            .map(|(args, _)| args.clone())
            .collect()
    }
}

#[async_trait::async_trait]
impl GhRunner for ScriptedRunner {
    async fn run(
        &self,
        _ledger: Option<&SpawnLedger>,
        launch: &PinnedLaunch,
        args: &[String],
        _deadline: Instant,
    ) -> Result<Vec<u8>, Unavailable> {
        let first = {
            let mut calls = self.calls.lock().expect("calls");
            calls.push((args.to_vec(), launch.env.entries().to_vec()));
            calls.len() == 1
        };
        if let (true, Some((entered, release))) = (first, &self.hold) {
            entered.notify_one();
            release.notified().await;
        }
        self.answers
            .lock()
            .expect("answers")
            .pop_front()
            .expect("an answer for every call")
    }
}

fn launch_stub() -> PinnedLaunch {
    PinnedLaunch {
        program: "/gh".into(),
        cwd: "/".into(),
        env: PinnedEnv::new([]),
    }
}

fn repo(owner: &str, name: &str) -> Repo {
    Repo {
        owner: owner.into(),
        name: name.into(),
    }
}

#[tokio::test]
async fn only_the_accounts_own_or_an_administered_organization_repository_is_owned() {
    let org = |admin: &str| {
        format!(
            r#"{{"full_name":"acme/tool","owner":{{"login":"acme","type":"Organization"}}{admin}}}"#
        )
    };
    let cases: Vec<(&str, String, Repo, Result<(), Unavailable>)> = vec![
        ("own, other case", OWN_REPO_JSON.into(), repo("Owner", "Repo"), Ok(())),
        (
            "moved to another owner",
            r#"{"full_name":"other/repo","owner":{"login":"other","type":"User"}}"#.into(),
            repo("owner", "repo"),
            Err(Unavailable::NotOwned),
        ),
        (
            "owned by someone else",
            r#"{"full_name":"owner/repo","owner":{"login":"someone","type":"User"}}"#.into(),
            repo("owner", "repo"),
            Err(Unavailable::NotOwned),
        ),
        (
            "organization admin",
            org(r#","permissions":{"admin":true}"#),
            repo("acme", "tool"),
            Ok(()),
        ),
        (
            "organization without admin",
            org(r#","permissions":{"admin":false}"#),
            repo("acme", "tool"),
            Err(Unavailable::NotOwned),
        ),
        (
            "organization without permissions",
            org(""),
            repo("acme", "tool"),
            Err(Unavailable::NotOwned),
        ),
        (
            "collaborator with admin",
            r#"{"full_name":"owner/repo","owner":{"login":"someone","type":"User"},"permissions":{"admin":true}}"#.into(),
            repo("owner", "repo"),
            Err(Unavailable::NotOwned),
        ),
        (
            "unreadable answer",
            "not json".into(),
            repo("owner", "repo"),
            Err(Unavailable::InvalidOutput),
        ),
        (
            "missing owner",
            r#"{"full_name":"owner/repo"}"#.into(),
            repo("owner", "repo"),
            Err(Unavailable::InvalidOutput),
        ),
    ];
    for (name, answer, repo, expected) in cases {
        let runner = ScriptedRunner::new(vec![Ok(USER_JSON), Ok(&answer)]);
        let result = confirm(&*runner, None, &launch_stub(), &repo).await;
        assert_eq!(result, expected, "{name}");
        assert_eq!(
            runner.calls(),
            vec![
                strings(&["api", "--hostname", "github.com", "user"]),
                vec![
                    "api".to_owned(),
                    "--hostname".into(),
                    "github.com".into(),
                    format!("repos/{}/{}", repo.owner, repo.name)
                ],
            ],
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_failed_or_unreadable_first_call_ends_the_check() {
    for first in [
        Err(Unavailable::Exit),
        Ok(r#"{"id":1}"#),
        Ok(r#"{"login":""}"#),
        Ok(r#"{"login":" "}"#),
        Ok(r#"{"login":"\t\n"}"#),
    ] {
        let runner = ScriptedRunner::new(vec![first]);
        let result = confirm(&*runner, None, &launch_stub(), &repo("owner", "repo")).await;
        let expected = match first {
            Err(error) => error,
            Ok(_) => Unavailable::InvalidOutput,
        };
        assert_eq!(result, Err(expected), "{first:?}");
        assert_eq!(runner.calls().len(), 1, "{first:?}");
    }
}

#[cfg(unix)]
fn probe_launch(fake: &FakeGh) -> PinnedLaunch {
    PinnedLaunch {
        program: fake.dir().join("gh").to_str().expect("utf-8").to_owned(),
        cwd: "/".into(),
        env: PinnedEnv::new([("PATH".into(), fake.path().into())]),
    }
}

fn far() -> Instant {
    // Only a safety valve for the test itself: nothing waits for it.
    Instant::now() + Duration::from_secs(3600)
}

fn assert_all_reaped(ledger: &SpawnLedger, registered: u64) {
    let stats = ledger.child_stats();
    assert_eq!(stats.registered, registered);
    assert_eq!(stats.reaped, registered);
    assert_eq!(stats.unconfirmed, 0);
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn an_answer_of_exactly_the_limit_is_read_and_one_byte_more_is_refused() {
    for (extra, accepted) in [(0, true), (1, false)] {
        let fake = FakeGh::owned();
        let padding = MAX_ANSWER_BYTES + extra - OWN_REPO_JSON.len();
        fake.set_repo(&format!("{OWN_REPO_JSON}{}", " ".repeat(padding)));
        let ledger = SpawnLedger::default();
        let result = ProbeRunner
            .run(
                Some(&ledger),
                &probe_launch(&fake),
                &api_args("repos/owner/repo"),
                far(),
            )
            .await;
        match (accepted, result) {
            (true, Ok(answer)) => assert_eq!(answer.len(), MAX_ANSWER_BYTES),
            (false, Err(Unavailable::OutputLimit)) => {}
            (_, other) => panic!("{extra}: {other:?}"),
        }
        assert_all_reaped(&ledger, 1);
    }
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn standard_error_is_not_read_and_cannot_stall_or_change_the_answer() {
    let fake = FakeGh::owned();
    fake.set_mode(1, "head -c 300000 /dev/zero >&2");
    let ledger = SpawnLedger::default();
    let answer = ProbeRunner
        .run(
            Some(&ledger),
            &probe_launch(&fake),
            &api_args("user"),
            far(),
        )
        .await
        .expect("answer");
    assert_eq!(answer, USER_JSON.as_bytes());
    assert_all_reaped(&ledger, 1);
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn failures_of_the_probe_are_waited_for_before_they_are_reported() {
    // A failing exit, an answer that is too long after the child is already gone, and a
    // launch that cannot start.
    for (mode, expected) in [
        ("exit 3", Unavailable::Exit),
        (
            "head -c 300000 /dev/zero | tr '\\0' x; exit 0",
            Unavailable::OutputLimit,
        ),
    ] {
        let fake = FakeGh::owned();
        fake.set_mode(1, mode);
        let ledger = SpawnLedger::default();
        let result = ProbeRunner
            .run(
                Some(&ledger),
                &probe_launch(&fake),
                &api_args("user"),
                far(),
            )
            .await;
        assert_eq!(result, Err(expected), "{mode}");
        assert_all_reaped(&ledger, 1);
    }
    let bad = tempfile::tempdir().expect("dir");
    let program = bad.path().join("gh");
    std::fs::write(&program, "#!/nonexistent-interpreter\n").expect("script");
    std::fs::set_permissions(
        &program,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .expect("mode");
    let ledger = SpawnLedger::default();
    let launch = PinnedLaunch {
        program: program.to_str().expect("utf-8").to_owned(),
        cwd: "/".into(),
        env: PinnedEnv::new([]),
    };
    let result = ProbeRunner
        .run(Some(&ledger), &launch, &api_args("user"), far())
        .await;
    assert_eq!(result, Err(Unavailable::Spawn));
    assert_all_reaped(&ledger, 0);
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn no_ledger_a_closed_fence_or_an_expired_deadline_start_nothing() {
    let fake = FakeGh::owned();
    let launch = probe_launch(&fake);
    let args = api_args("user");
    assert_eq!(
        ProbeRunner.run(None, &launch, &args, far()).await,
        Err(Unavailable::NoLedger)
    );
    let ledger = SpawnLedger::default();
    ledger.close_fence();
    assert_eq!(
        ProbeRunner.run(Some(&ledger), &launch, &args, far()).await,
        Err(Unavailable::Spawn)
    );
    let ledger = SpawnLedger::default();
    assert_eq!(
        ProbeRunner
            .run(Some(&ledger), &launch, &args, Instant::now())
            .await,
        Err(Unavailable::NotStarted)
    );
    assert_eq!(fake.call_count(), 0);
}

#[test]
fn a_probe_that_cannot_be_confirmed_reaped_is_never_reported_as_an_ordinary_failure() {
    use std::io::{Error, ErrorKind};
    assert_eq!(
        launch_failure(&Error::from(ErrorKind::TimedOut)),
        Unavailable::TimedOut
    );
    assert_eq!(
        launch_failure(&Error::from(ErrorKind::NotFound)),
        Unavailable::Spawn
    );
    assert_eq!(
        launch_failure(&Error::from(ErrorKind::Interrupted)),
        Unavailable::Spawn
    );
    assert_eq!(settled(Unavailable::TimedOut, true), Unavailable::TimedOut);
    assert_eq!(
        settled(Unavailable::OutputLimit, false),
        Unavailable::ReapUnconfirmed
    );
    assert_eq!(
        settled(Unavailable::ReapUnconfirmed, true),
        Unavailable::ReapUnconfirmed
    );
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn the_deadline_is_shared_by_both_calls_and_is_not_restarted() {
    let _clock = paused_process_clock::hold();
    let fake = FakeGh::owned();
    let (first, second) = (fake.hold(1), fake.hold(2));
    let ledger = SpawnLedger::default();
    let launch = probe_launch(&fake);
    let started = Instant::now();
    let target = repo("owner", "repo");
    let check = confirm(&ProbeRunner, Some(&ledger), &launch, &target);
    let drive = async {
        first.entered().await;
        tokio::time::advance(Duration::from_secs(6)).await;
        first.release().await;
        second.entered().await;
        tokio::time::advance(Duration::from_secs(4)).await;
    };
    let (result, ()) = tokio::join!(check, drive);
    assert_eq!(result, Err(Unavailable::TimedOut));
    assert_eq!(Instant::now() - started, DECISION_DEADLINE);
    assert!(!fake.ran_a_write());
    assert_eq!(fake.call_count(), 2);
    assert_all_reaped(&ledger, 2);
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn a_probe_still_running_at_the_deadline_is_not_used() {
    let _clock = paused_process_clock::hold();
    let fake = FakeGh::owned();
    let held = fake.hold(1);
    let ledger = SpawnLedger::default();
    let launch = probe_launch(&fake);
    let deadline = Instant::now() + DECISION_DEADLINE;
    let args = api_args("user");
    let run = ProbeRunner.run(Some(&ledger), &launch, &args, deadline);
    let drive = async {
        held.entered().await;
        tokio::time::advance(DECISION_DEADLINE).await;
    };
    let (result, ()) = tokio::join!(run, drive);
    assert_eq!(result, Err(Unavailable::TimedOut));
    assert_all_reaped(&ledger, 1);
}

#[tokio::test(start_paused = true)]
async fn a_result_that_is_ready_exactly_at_the_deadline_loses_to_it() {
    let now = Instant::now();
    assert_eq!(
        until(now, async { Ok::<_, Unavailable>(1) }).await,
        Err(Unavailable::TimedOut)
    );
    assert_eq!(
        until(now + Duration::from_secs(1), async {
            Ok::<_, Unavailable>(1)
        })
        .await,
        Ok(Some(1))
    );
}

struct World {
    runtime: crate::AgentRuntime,
    gate: SandboxEscalationGate,
    ctx: ToolExecutionContext,
    model: Arc<support::ScriptedModel>,
    #[cfg(unix)]
    fake: FakeGh,
    host: Arc<dyn Sandbox>,
    env: Arc<FixedEnv>,
    bus: Arc<EventBus>,
}

fn approve() -> Result<providers::ChatResponse, crate::RuntimeError> {
    Ok(support::text_response(
        r#"{"approve":true,"reason":"requested","risk_level":"low","scope_match":"full"}"#,
        FinishReason::Stop,
    ))
}

fn deny() -> Result<providers::ChatResponse, crate::RuntimeError> {
    Ok(support::text_response(
        r#"{"approve":false,"reason":"not requested","risk_level":"high","scope_match":"partial"}"#,
        FinishReason::Stop,
    ))
}

async fn world(
    script: Vec<Result<providers::ChatResponse, crate::RuntimeError>>,
    runner: Arc<dyn GhRunner>,
    vars: &[(&str, &str)],
) -> World {
    world_with_env(script, runner, FixedEnv::new(vars)).await
}

async fn world_with_env(
    script: Vec<Result<providers::ChatResponse, crate::RuntimeError>>,
    runner: Arc<dyn GhRunner>,
    env: Arc<FixedEnv>,
) -> World {
    #[cfg(unix)]
    let fake = FakeGh::owned();
    let bus = Arc::new(EventBus::new(256));
    let model = Arc::new(support::ScriptedModel::new(script));
    let runtime = crate::AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus.clone())),
        model.clone(),
    )
    .with_spawn_ledger(SpawnLedger::default());
    runtime.set_sandbox_escalation(config::EscalationApproval::Auto, false);
    let run = support::review_host_run(&runtime);
    runtime.wait(run).await.expect("host run");
    let settings = runtime.shared.sandbox_escalation.clone();
    let gate = SandboxEscalationGate::new(
        settings.clone(),
        Some(Arc::new(
            QuickModelReviewer::new(model.clone()).with_review_settings(settings),
        )),
        bus.clone(),
    )
    .with_runtime(Arc::downgrade(&runtime.shared))
    .with_owned_repo_seams(runner, env.clone());
    World {
        runtime,
        gate,
        ctx: ToolExecutionContext {
            run_id: run.to_string(),
            thread_id: None,
            call_id: Some("call".into()),
            ..Default::default()
        },
        model,
        #[cfg(unix)]
        fake,
        host: host(),
        env,
        bus,
    }
}

impl World {
    fn extra_env(&self) -> Vec<(String, String)> {
        #[cfg(unix)]
        let path = self.fake.path();
        // No subprocess is expected on this platform. Only exercise decisions
        // with an injected reviewer and a runner that rejects every probe.
        #[cfg(windows)]
        let path = String::new();
        vec![("PATH".into(), path)]
    }

    async fn decide(&self, command: &str) -> PinnedDecision {
        self.decide_with(command, ShellAccess::Host, ShellOperation::Start)
            .await
    }

    async fn decide_with(
        &self,
        command: &str,
        access: ShellAccess,
        operation: ShellOperation,
    ) -> PinnedDecision {
        let extra = self.extra_env();
        self.gate
            .pinned_decision(
                &self.ctx,
                command,
                "file it",
                ShellExecutionContext {
                    cwd: None,
                    workspace_root: None,
                    access,
                    operation,
                },
                PinHost {
                    sandbox: &*self.host,
                    extra_env: &extra,
                },
            )
            .await
    }

    async fn model_calls(&self) -> usize {
        self.model.observed().await.len()
    }

    fn diagnostics(&self, events: &mut event_bus::EventReceiver) -> Vec<String> {
        events
            .drain_pending_snapshot()
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Diagnostic(diagnostic) if diagnostic.code == "escalation_review" => {
                    Some(diagnostic.detail)
                }
                _ => None,
            })
            .collect()
    }
}

const COMMENT: &str = "gh issue comment 12 --repo owner/repo --body hello";

fn expect_run(decision: PinnedDecision) -> (PinnedLaunch, Vec<String>) {
    match decision {
        PinnedDecision::Run { launch, args } => (launch, args),
        PinnedDecision::Gate { decision, hint } => panic!(
            "expected a pinned run, got {:?} (hint {hint:?})",
            decision.denial()
        ),
    }
}

fn expect_gate(decision: PinnedDecision) -> (EscalationDecision, Option<&'static str>) {
    match decision {
        PinnedDecision::Gate { decision, hint } => (decision, hint),
        PinnedDecision::Run { .. } => panic!("expected the ordinary route"),
    }
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn an_owned_repository_runs_the_fixed_argv_without_asking_the_model() {
    let runner = ScriptedRunner::owned();
    let w = world(vec![], runner.clone(), &[("PATH", "/unused")]).await;
    let mut events = w.bus.subscribe();
    let (launch, args) = expect_run(w.decide(COMMENT).await);
    assert_eq!(
        args,
        strings(&[
            "issue",
            "comment",
            "12",
            "--repo=github.com/owner/repo",
            "--body=hello"
        ])
    );
    assert_eq!(launch.cwd, PathBuf::from("/"));
    assert_eq!(runner.calls().len(), 2);
    assert_eq!(w.model_calls().await, 0);
    assert_eq!(
        w.diagnostics(&mut events),
        vec![format!(
            "{ESCALATION_VERDICT_OWNED_REPO}: issue comment 12 github.com/owner/repo"
        )]
    );
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn one_environment_serves_both_checks_and_the_run() {
    let runner = ScriptedRunner::owned();
    let w = world(vec![], runner.clone(), &[("OR_SENT", "sentinel")]).await;
    let (launch, _) = expect_run(w.decide(COMMENT).await);
    assert_eq!(w.env.captures.load(Ordering::SeqCst), 1);
    let calls = runner.calls.lock().expect("calls").clone();
    assert_eq!(calls.len(), 2);
    for (_, env) in &calls {
        assert_eq!(env, launch.env.entries());
    }
    assert!(entry(&launch, "OR_SENT").is_some());
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn environment_values_never_reach_debug_output_or_diagnostics() {
    let sentinel = "OR_SENTINEL_VALUE_7f3a";
    let runner = ScriptedRunner::owned();
    let w = world(vec![], runner, &[("OR_SENT", sentinel)]).await;
    let mut events = w.bus.subscribe();
    let (launch, _) = expect_run(w.decide(COMMENT).await);
    let raw = Arc::new(FixedEnv {
        vars: vec![(
            OsString::from("OR_RAW"),
            OsString::from_vec(vec![0xff, b'x']),
        )],
        captures: AtomicUsize::new(0),
    });
    let with_raw = pin_with(&[("PATH", w.fake.dir().to_str().expect("utf-8"))], &raw)
        .await
        .expect("pinned");
    assert_eq!(
        entry(&with_raw, "OR_RAW"),
        Some(OsString::from_vec(vec![0xff, b'x']))
    );
    for text in [format!("{launch:?}"), format!("{:?}", with_raw.env)] {
        assert!(!text.contains(sentinel), "{text}");
        assert!(!text.contains("OR_RAW"), "{text}");
    }
    for detail in w.diagnostics(&mut events) {
        assert!(!detail.contains(sentinel), "{detail}");
    }
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn a_probe_that_fails_sends_the_call_to_the_normal_review() {
    for answers in [
        vec![Err(Unavailable::Exit)],
        vec![Ok(USER_JSON), Err(Unavailable::TimedOut)],
        vec![
            Ok(USER_JSON),
            Ok(r#"{"full_name":"owner/repo","owner":{"login":"x","type":"User"}}"#),
        ],
    ] {
        let w = world(vec![approve()], ScriptedRunner::new(answers), &[]).await;
        let mut events = w.bus.subscribe();
        let (decision, hint) = expect_gate(w.decide(COMMENT).await);
        assert!(matches!(decision, EscalationDecision::Approve));
        assert_eq!(hint, None);
        assert_eq!(w.model_calls().await, 1);
        let notes = w.diagnostics(&mut events);
        assert!(
            notes
                .iter()
                .any(|note| note.starts_with("owned-repository pass not used: ")),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .all(|note| !note.contains(ESCALATION_VERDICT_OWNED_REPO))
        );
    }
}

#[tokio::test]
async fn only_an_auto_host_start_is_tried() {
    for (mode, access, operation) in [
        (
            config::EscalationApproval::Off,
            ShellAccess::Host,
            ShellOperation::Start,
        ),
        (
            config::EscalationApproval::Yolo,
            ShellAccess::Host,
            ShellOperation::Start,
        ),
        (
            config::EscalationApproval::Auto,
            ShellAccess::Network,
            ShellOperation::Start,
        ),
        (
            config::EscalationApproval::Auto,
            ShellAccess::Host,
            ShellOperation::StdinOrClose,
        ),
    ] {
        // An empty script panics if a probe is attempted.
        let runner = ScriptedRunner::new(vec![]);
        let w = world(vec![deny()], runner.clone(), &[]).await;
        w.runtime.set_sandbox_escalation(mode, false);
        let decided = w.decide_with(COMMENT, access, operation).await;
        assert!(
            matches!(decided, PinnedDecision::Gate { .. }),
            "{mode:?} {access:?}"
        );
        assert!(runner.calls().is_empty(), "{mode:?} {access:?}");
    }
}

#[tokio::test]
async fn a_suspended_run_is_not_probed_and_stays_suspended() {
    let runner = ScriptedRunner::new(vec![]);
    let w = world(vec![], runner.clone(), &[]).await;
    let run_id: RunId = w.ctx.run_id.parse().expect("run id");
    for _ in 0..CONSECUTIVE_DENIAL_LIMIT {
        w.runtime
            .shared
            .escalation_denials
            .record_denial(run_id, 1, "unsafe");
    }
    let (decision, hint) = expect_gate(w.decide(COMMENT).await);
    assert!(matches!(decision, EscalationDecision::Suspended { .. }));
    assert_eq!(hint, None);
    assert!(runner.calls().is_empty());
    assert_eq!(w.model_calls().await, 0);
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn a_suspension_that_begins_during_the_probe_wins() {
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let runner = ScriptedRunner::holding(
        vec![Ok(USER_JSON), Ok(OWN_REPO_JSON)],
        entered.clone(),
        release.clone(),
    );
    let w = world(vec![], runner, &[]).await;
    let run_id: RunId = w.ctx.run_id.parse().expect("run id");
    let decide = w.decide(COMMENT);
    let during = async {
        entered.notified().await;
        for _ in 0..CONSECUTIVE_DENIAL_LIMIT {
            w.runtime
                .shared
                .escalation_denials
                .record_denial(run_id, 1, "unsafe");
        }
        release.notify_one();
    };
    let (decision, ()) = tokio::join!(decide, during);
    let (decision, _) = expect_gate(decision);
    assert!(matches!(decision, EscalationDecision::Suspended { .. }));
    assert_eq!(w.model_calls().await, 0);
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn settings_that_change_during_the_probe_void_the_answer() {
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let runner = ScriptedRunner::holding(
        vec![Ok(USER_JSON), Ok(OWN_REPO_JSON)],
        entered.clone(),
        release.clone(),
    );
    let w = world(vec![], runner, &[]).await;
    let decide = w.decide(COMMENT);
    let during = async {
        entered.notified().await;
        w.runtime
            .set_sandbox_escalation(config::EscalationApproval::Off, false);
        release.notify_one();
    };
    let (decision, ()) = tokio::join!(decide, during);
    let (decision, hint) = expect_gate(decision);
    assert!(matches!(
        decision,
        EscalationDecision::Deny { ref reason } if reason.contains("disabled")
    ));
    assert_eq!(hint, None);
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn a_review_prompt_that_changes_during_the_probe_voids_the_answer() {
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let runner = ScriptedRunner::holding(
        vec![Ok(USER_JSON), Ok(OWN_REPO_JSON)],
        entered.clone(),
        release.clone(),
    );
    let w = world(vec![deny()], runner, &[]).await;
    let decide = w.decide(COMMENT);
    let during = async {
        entered.notified().await;
        // Mode and fallback stay as they were: only the guidance moves.
        w.runtime
            .shared
            .sandbox_escalation
            .set_review_prompt(Some(Arc::from("deny every gh call")));
        release.notify_one();
    };
    let (decision, ()) = tokio::join!(decide, during);
    let (decision, _) = expect_gate(decision);
    assert!(matches!(decision, EscalationDecision::Deny { .. }));
    assert_eq!(w.model_calls().await, 1);
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn a_review_prompt_that_was_already_in_effect_does_not_narrow_the_pass() {
    let w = world(vec![deny()], ScriptedRunner::owned(), &[]).await;
    w.runtime
        .shared
        .sandbox_escalation
        .set_review_prompt(Some(Arc::from("deny every gh call")));
    expect_run(w.decide(COMMENT).await);
    assert_eq!(w.model_calls().await, 0);
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn the_repository_hint_goes_only_with_a_final_refusal_of_an_unnamed_repository() {
    const UNNAMED: &str = "gh issue create --title t --body b";
    // The reviewer refuses, or the review fails (an empty script has no answer to give).
    for (script, name) in [(vec![deny()], "refused"), (vec![], "review error")] {
        let w = world(script, ScriptedRunner::new(vec![]), &[]).await;
        let mut events = w.bus.subscribe();
        let (decision, hint) = expect_gate(w.decide(UNNAMED).await);
        let reason = match &decision {
            EscalationDecision::Deny { reason } => reason.clone(),
            _ => panic!("{name}: not a refusal"),
        };
        assert_eq!(hint, Some(OWNED_REPO_HINT), "{name}");
        assert!(!reason.contains(OWNED_REPO_HINT), "{name}: {reason}");
        for detail in w.diagnostics(&mut events) {
            assert!(!detail.contains(OWNED_REPO_HINT), "{name}: {detail}");
        }
    }
    // Approval, a named repository, suspension and Off carry none.
    let w = world(vec![approve()], ScriptedRunner::new(vec![]), &[]).await;
    let (decision, hint) = expect_gate(w.decide(UNNAMED).await);
    assert!(matches!(decision, EscalationDecision::Approve));
    assert_eq!(hint, None);
    let w = world(
        vec![deny()],
        ScriptedRunner::new(vec![Err(Unavailable::Exit)]),
        &[],
    )
    .await;
    let (decision, hint) = expect_gate(w.decide(COMMENT).await);
    assert!(matches!(decision, EscalationDecision::Deny { .. }));
    assert_eq!(hint, None);
    let w = world(vec![], ScriptedRunner::new(vec![]), &[]).await;
    w.runtime
        .set_sandbox_escalation(config::EscalationApproval::Off, false);
    let (decision, hint) = expect_gate(w.decide(UNNAMED).await);
    assert!(matches!(decision, EscalationDecision::Deny { .. }));
    assert_eq!(hint, None);
    let w = world(vec![], ScriptedRunner::new(vec![]), &[]).await;
    let run_id: RunId = w.ctx.run_id.parse().expect("run id");
    for _ in 0..CONSECUTIVE_DENIAL_LIMIT {
        w.runtime
            .shared
            .escalation_denials
            .record_denial(run_id, 1, "unsafe");
    }
    let (decision, hint) = expect_gate(w.decide(UNNAMED).await);
    assert!(matches!(decision, EscalationDecision::Suspended { .. }));
    assert_eq!(hint, None);
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn the_pass_leaves_the_denial_streak_alone() {
    let w = world(vec![], ScriptedRunner::owned(), &[]).await;
    let run_id: RunId = w.ctx.run_id.parse().expect("run id");
    let streaks = &w.runtime.shared.escalation_denials;
    streaks.record_denial(run_id, 1, "unsafe");
    streaks.record_denial(run_id, 1, "unsafe");
    expect_run(w.decide(COMMENT).await);
    // The pass neither reset the streak nor counted: one more refusal reaches the limit.
    assert_eq!(
        streaks.record_denial(run_id, 1, "unsafe"),
        CONSECUTIVE_DENIAL_LIMIT
    );
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn every_start_of_a_pinned_run_sees_the_same_raw_environment() {
    let raw = OsString::from_vec(vec![b'a', 0xff, b'b']);
    let env = Arc::new(FixedEnv {
        vars: vec![
            (OsString::from("OR_RAW"), raw.clone()),
            (OsString::from("OR_SENT"), OsString::from("sentinel")),
            (
                OsString::from("PATH"),
                OsString::from("/replaced-by-the-shell"),
            ),
        ],
        captures: AtomicUsize::new(0),
    });
    let w = world_with_env(vec![], Arc::new(ProbeRunner), env.clone()).await;
    w.fake.record_environment();
    let bus = w.bus.clone();
    let gate = Arc::new(w.gate);
    let executor = tools::ToolExecutor::with_standard_tools(bus, host());
    executor.set_shell_environment(vec![("PATH".into(), w.fake.path())]);
    executor.set_shell_escalation(gate, host());
    let result = executor
        .execute(
            &w.ctx,
            "shell",
            "call",
            serde_json::json!({
                "command": "gh issue create --repo owner/repo --title t --body b",
                "sandbox_access": "unsandboxed", "justification": "file it",
            }),
        )
        .await
        .expect("tool result");
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(env.captures.load(Ordering::SeqCst), 1);
    // The environment here is the synthetic one above, so it is safe to store and compare whole.
    let calls = w.fake.calls();
    assert_eq!(calls.len(), 3);
    let mut expected = b"OR_RAW=a".to_vec();
    expected.extend([0xff, b'b', 0]);
    for call in &calls {
        assert_eq!(call.env, calls[0].env);
        assert!(
            call.env
                .windows(expected.len())
                .any(|part| part == expected)
        );
        assert!(call.env.windows(15).any(|part| part == b"OR_SENT=sentine"));
    }
}
