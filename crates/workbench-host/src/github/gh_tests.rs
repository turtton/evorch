//! The intake's `gh` client over a scripted runner: what it asks for, when it gives up and
//! how a failure is told. No test runs `gh`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use runtime::pull_requests::source::gh_process_spec;
use runtime::pull_requests::{
    FakeProcessRunner, FetchError, ProcessError, ProcessOutput, ProcessRunner, ProcessSpec,
};
use tokio::time::Instant;

use super::gh::{
    GH_MAX_CONCURRENT, GhClient, GhFailure, READ_DEADLINE, READ_STDOUT_LIMIT, gh_failure,
};

async fn call(runner: &FakeProcessRunner, strings: &[(&str, &str)]) -> Result<Vec<u8>, FetchError> {
    let client = GhClient::new(Arc::new(runner.clone()));
    let permit = client.tool_permit().await.unwrap();
    client
        .graphql(
            permit,
            "query{}",
            strings,
            &[("number", 12)],
            READ_DEADLINE,
            READ_STDOUT_LIMIT,
        )
        .await
}

#[tokio::test]
async fn graphql_argv_fixed_names_github_com() {
    let runner = FakeProcessRunner::new();
    runner.push_exit(0, "{}", "");
    runner.push_exit(0, "{}", "");
    let first = [("owner", "octo"), ("name", "app")];
    let next = [("owner", "octo"), ("name", "app"), ("after", "Y3Vyc29y==")];

    assert_eq!(call(&runner, &first).await.unwrap(), b"{}");
    call(&runner, &next).await.unwrap();

    let specs = runner.specs();
    let head = [
        "api",
        "graphql",
        "--hostname",
        "github.com",
        "-f",
        "query=query{}",
        "-f",
        "owner=octo",
        "-f",
        "name=app",
    ];
    assert_eq!(specs[0].args, [&head[..], &["-F", "number=12"]].concat());
    assert_eq!(
        specs[1].args,
        [&head[..], &["-f", "after=Y3Vyc29y==", "-F", "number=12"]].concat()
    );
    let monitor = gh_process_spec("gh", Vec::new(), 0);
    for spec in &specs {
        assert_eq!(spec.program, "gh");
        assert_eq!(spec.env_remove, monitor.env_remove);
        assert_eq!(spec.env_set, monitor.env_set);
        assert!(spec.env_remove.iter().any(|name| name == "GH_HOST"));
        assert!(
            spec.env_set
                .contains(&("GH_PROMPT_DISABLED".into(), "1".into()))
        );
        assert_eq!(spec.stdout_limit, 2 * 1024 * 1024);
        assert_eq!(spec.stderr_limit, 16 * 1024);
    }
}

#[tokio::test]
async fn string_variables_use_raw_fields_only() {
    let runner = FakeProcessRunner::new();
    runner.push_exit(0, "{}", "");

    call(&runner, &[("name", "@/etc/hostname"), ("after", "@-")])
        .await
        .unwrap();

    let args = runner.specs().remove(0).args;
    let typed: Vec<&str> = args
        .windows(2)
        .filter(|pair| pair[0] == "-F")
        .map(|pair| pair[1].as_str())
        .collect();
    assert_eq!(typed, ["number=12"]);
    for value in ["name=@/etc/hostname", "after=@-"] {
        let at = args.iter().position(|arg| arg == value).unwrap();
        assert_eq!(args[at - 1], "-f");
    }
}

/// Never finishes; says when its call was dropped.
struct Hanging(Arc<AtomicBool>);

struct Dropped(Arc<AtomicBool>);

impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl ProcessRunner for Hanging {
    async fn run(&self, _: ProcessSpec) -> Result<ProcessOutput, ProcessError> {
        let _guard = Dropped(self.0.clone());
        std::future::pending().await
    }
}

// The runner's own guard ends the real child; `pull_requests::source` tests that.
#[tokio::test(start_paused = true)]
async fn deadline_drops_the_call() {
    let dropped = Arc::new(AtomicBool::new(false));
    let client = GhClient::new(Arc::new(Hanging(dropped.clone())));
    let permit = client.tool_permit().await.unwrap();
    assert_eq!(client.free_permits(), GH_MAX_CONCURRENT - 1);
    let started = Instant::now();

    let result = client
        .graphql(
            permit,
            "query{}",
            &[],
            &[],
            READ_DEADLINE,
            READ_STDOUT_LIMIT,
        )
        .await;

    assert_eq!(result, Err(FetchError::Timeout(Duration::from_secs(30))));
    // Virtual time: the timer rounds up to its millisecond.
    assert!(started.elapsed() - READ_DEADLINE <= Duration::from_millis(1));
    assert!(dropped.load(Ordering::SeqCst));
    assert_eq!(client.free_permits(), GH_MAX_CONCURRENT);
}

#[tokio::test]
async fn failures_map_to_three_answers() {
    use GhFailure::{GhUnavailable, RateLimited, Unavailable};
    let exit = |code: i32, stdout: &str, stderr: &str| {
        let runner = FakeProcessRunner::new();
        runner.push_exit(code, stdout, stderr);
        runner
    };
    let failed = |error: ProcessError| {
        let runner = FakeProcessRunner::new();
        runner.push_error(error);
        runner
    };
    let over_limit = FakeProcessRunner::new();
    over_limit.push_output(ProcessOutput {
        exit_code: None,
        stdout: b"{".to_vec(),
        stdout_truncated: true,
        ..ProcessOutput::default()
    });
    let cases = [
        ("exit 4", exit(4, "", ""), GhUnavailable),
        (
            "not signed in",
            exit(1, "", "To authenticate, run: gh auth login"),
            GhUnavailable,
        ),
        (
            "rate limit",
            exit(1, "", "gh: API rate limit exceeded"),
            RateLimited,
        ),
        ("no gh", failed(ProcessError::NotFound), GhUnavailable),
        (
            "not run",
            failed(ProcessError::Spawn("denied".into())),
            Unavailable,
        ),
        (
            "no such item",
            exit(
                1,
                "",
                "Could not resolve to an Issue with the number of 12.",
            ),
            Unavailable,
        ),
        (
            "network",
            exit(1, "", "dial tcp: lookup api.github.com"),
            GhUnavailable,
        ),
        ("over the limit", over_limit, Unavailable),
        (
            "data without errors",
            exit(1, r#"{"data":{}}"#, "gh: API rate limit exceeded"),
            RateLimited,
        ),
        (
            "errors beside a rate limit",
            exit(1, r#"{"errors":[{}]}"#, "gh: API rate limit exceeded"),
            Unavailable,
        ),
    ];
    for (name, runner, expected) in cases {
        let error = call(&runner, &[]).await.unwrap_err();
        assert_eq!(gh_failure(&error), expected, "{name}: {error}");
    }
}
