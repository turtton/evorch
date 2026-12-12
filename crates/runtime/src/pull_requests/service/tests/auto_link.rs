//! A thread's own `gh pr create` links its pull request, and nothing else does.
//!
//! Every event carries the time the test gives it, so a window is tested at its edges and
//! never waited for. A test waits for what the service publishes: [`settled`] is the one place that
//! waits for the service to have dealt with what was emitted, and it does so by events only.

use std::time::{Duration, UNIX_EPOCH};

use event_bus::{EventMeta, PullRequestCandidateState, PullRequestLinkOrigin, ToolEvent};
use serde_json::{Value, json};
use storage::pull_requests::{CandidateState, LinkOrigin, PullRequestState};

use super::*;
use crate::pull_requests::{CheckoutMiss, CheckoutResolution, FetchError, PullRequestOrigin};

/// The wall clock second the tests count from.
const T0: u64 = 1_000_000;

const NOTICE: &str = tools::tools::shell::LIVE_OUTPUT_OVERSIZED_LINE_NOTICE;

/// What `gh pr create` says of a pull request that is open already.
const EXISTS: &str = r#"a pull request for branch "feat" into branch "main" already exists:"#;

const COMMAND: &str = r#"cd /work/wt && gh pr create --base main --head feat --title "t" --body-file "$TMPDIR/b.md" 2>&1"#;

fn meta(wall: u64, monotonic: u64) -> EventMeta {
    EventMeta {
        schema_version: 1,
        monotonic: Duration::from_secs(monotonic),
        wall_clock: UNIX_EPOCH + Duration::from_secs(wall),
    }
}

fn emit(process: &Process, meta: EventMeta, tool: ToolEvent) {
    process.bus.emit(Event {
        meta,
        kind: tool.into(),
    });
}

fn input(command: &str) -> Value {
    json!({"command": command, "cwd": "/work/cwd", "sandbox_access": "unsandboxed"})
}

fn started_with(process: &Process, call: &str, input: Value, at: u64, parent: Option<&str>) {
    emit(
        process,
        meta(T0 + at, at),
        ToolEvent::ToolStarted {
            tool_name: "shell".into(),
            call_id: call.into(),
            input: Some(input),
            run_id: Some("r1".into()),
            parent_call_id: parent.map(str::to_owned),
        },
    );
}

fn started(process: &Process, call: &str, at: u64) {
    started_with(process, call, input(COMMAND), at, None);
}

fn completed_with(
    process: &Process,
    call: &str,
    output: &str,
    is_error: bool,
    detail: Option<Value>,
    at: u64,
) {
    emit(
        process,
        meta(T0 + at, at),
        ToolEvent::ToolCompleted {
            tool_name: "shell".into(),
            call_id: call.into(),
            is_error,
            output: Some(output.into()),
            detail,
            run_id: Some("r1".into()),
            parent_call_id: None,
        },
    );
}

fn created_output(number: u64) -> String {
    format!("exit_code: 0\nhttps://github.com/{REPOSITORY}/pull/{number}\n")
}

fn completed(process: &Process, call: &str, number: u64, at: u64) {
    completed_with(process, call, &created_output(number), false, None, at);
}

#[allow(clippy::too_many_arguments)]
fn chunk(
    process: &Process,
    call: &str,
    offset: u64,
    text: &str,
    status: &str,
    exit_code: Option<i32>,
    at: (u64, u64),
    ended_at: Option<u64>,
) {
    emit(
        process,
        meta(T0 + at.0, at.1),
        ToolEvent::ShellJobOutput {
            job_uid: None,
            job_id: format!("job-{call}"),
            call_id: Some(call.into()),
            run_id: Some("r1".into()),
            offset,
            chunk: text.into(),
            status: status.into(),
            exit_code,
            ended_at: ended_at.map(Duration::from_secs),
        },
    );
}

fn origin(number: u64, created: i64) -> PullRequestOrigin {
    PullRequestOrigin {
        canonical: key(number),
        viewer_login: "me".into(),
        author_login: "Me".into(),
        state: PullRequestState::Open,
        created_at_ns: (i64::try_from(T0).unwrap() + created) * 1_000_000_000,
        base_branch: "main".into(),
        head_repository: Some(REPOSITORY.into()),
        head_branch: "feat".into(),
    }
}

/// The numbers from which the pull requests of [`settled`] count; they are not the test's own.
const SENTINEL: u64 = 1_000_000;
static NEXT_SENTINEL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(SENTINEL);

/// Waits until the service has dealt with everything emitted so far, and returns the pull request
/// events it published meanwhile.
///
/// The observer takes the tool events one at a time, so once the pull request of a call emitted
/// last is presented as a candidate, every earlier call was decided: linked tasks started or not.
/// The tasks that did start are counted, and the wait ends when each of them has released its
/// place. A marker event then ends the read of the bus. (Blocking work runs inline in tests, so
/// the observer does not yield between presenting a candidate and starting the checks.)
async fn settled(process: &mut Process) -> Vec<PullRequestEvent> {
    let number = NEXT_SENTINEL.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    completed_with(
        process,
        &format!("sentinel-{number}"),
        &created_output(number),
        false,
        None,
        0,
    );
    let mut events = Vec::new();
    loop {
        let event = process.next().await;
        let last = matches!(
            &event,
            PullRequestEvent::CandidateChanged { pull_request, .. } if pull_request.number == number
        );
        events.push(event);
        if last {
            break;
        }
    }
    process
        .service
        .inner()
        .auto_link_tasks
        .subscribe()
        .wait_for(|(started, ended)| started == ended)
        .await
        .unwrap();
    process.marker();
    loop {
        let event = process.next().await;
        if event.thread_id() == MARKER_THREAD {
            return events;
        }
        events.push(event);
    }
}

fn tracked(world: &World) -> Process {
    let process = world.process(enabled());
    process.environment.bind("r1", "t1");
    process
}

fn candidate_state(process: &Process) -> Vec<CandidateState> {
    process
        .storage_handle
        .pull_request_candidates("t1", None)
        .unwrap()
        .into_iter()
        .filter(|candidate| candidate.key.number < SENTINEL)
        .map(|candidate| candidate.state)
        .collect()
}

/// Asserts that nothing was linked and the pull request is a candidate, with `asked` questions
/// to GitHub.
fn assert_candidate_only(process: &Process, asked: usize) {
    assert_eq!(process.source.origin_calls().len(), asked);
    assert!(process.state("t1").active_links.is_empty());
    assert_eq!(candidate_state(process), vec![CandidateState::Presented]);
}

async fn assert_links(process: &mut Process, number: u64) {
    let events = settled(process).await;
    let linked: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            PullRequestEvent::Linked {
                pull_request,
                origin,
                ..
            } => Some((pull_request.number, *origin)),
            _ => None,
        })
        .collect();
    assert_eq!(linked, vec![(number, PullRequestLinkOrigin::Automatic)]);
    let confirmed = events.iter().any(|event| {
        matches!(
            event,
            PullRequestEvent::CandidateChanged {
                state: PullRequestCandidateState::Confirmed,
                ..
            }
        )
    });
    assert!(confirmed, "the candidate is confirmed in the same write");
    let state = process.state("t1");
    let link = state.primary().unwrap();
    assert_eq!(link.origin, LinkOrigin::Automatic);
    let source = link.source.as_ref().unwrap();
    assert_eq!(source.run_id, "r1");
    assert!(!link.source_unreadable);
    assert_eq!(candidate_state(process), vec![CandidateState::Confirmed]);
}

// Given: an accepted `gh pr create` that returned in one piece and a pull request GitHub says the
//        asking account opened while the call ran, from the checkout the call ran in
// When: the call finishes
// Then: the pull request is linked automatically with the call named, the candidate is
//       confirmed, one question went to GitHub, the checkout was looked for in the `cd` directory
//       and the new link is fetched once
#[tokio::test(start_paused = true)]
async fn a_synchronous_create_is_linked_and_names_its_call() {
    let world = World::new();
    let mut process = tracked(&world);
    process.source.push_origin(&key(7), Ok(origin(7, 3)));
    process.source.push_ok(&key(7), open_running(7));
    started(&process, "call-1", 0);
    completed(&process, "call-1", 7, 6);
    assert_links(&mut process, 7).await;
    let state = process.state("t1");
    assert_eq!(
        state.primary().unwrap().source.as_ref().unwrap().call_id,
        "call-1"
    );
    assert_eq!(process.source.origin_calls(), vec![key(7)]);
    assert_eq!(
        process.environment.call_resolutions(),
        vec![(
            PathBuf::from("/work/wt"),
            Some(REPOSITORY.to_owned()),
            "feat".to_owned()
        )]
    );
    assert_eq!(
        process.source.calls().len(),
        1,
        "the first fetch of the link"
    );
}

// Given: the same call that handed back a job, whose output arrives in events
// When: the job ends with code 0
// Then: it is linked the same way, and its end is the job's own end time
#[tokio::test(start_paused = true)]
async fn a_job_is_linked_from_its_whole_output() {
    let world = World::new();
    let mut process = tracked(&world);
    process.source.push_origin(&key(7), Ok(origin(7, 3)));
    process.source.push_ok(&key(7), open_running(7));
    started_with(
        &process,
        "call-1",
        input(&COMMAND.replace("cd /work/wt && ", "")),
        0,
        None,
    );
    completed_with(
        &process,
        "call-1",
        "job started",
        false,
        Some(json!({"shell_job": {"job_id": "job-call-1", "status": "running"}})),
        1,
    );
    let url = format!("https://github.com/{REPOSITORY}/pull/7\n");
    chunk(&process, "call-1", 0, &url, "running", None, (3, 3), None);
    chunk(
        &process,
        "call-1",
        u64::try_from(url.len()).unwrap(),
        "",
        "completed",
        Some(0),
        (4, 4),
        Some(4),
    );
    assert_links(&mut process, 7).await;
    assert_eq!(
        process.environment.call_resolutions()[0].0,
        PathBuf::from("/work/cwd"),
        "without a `cd`, the directory the shell started in"
    );
}

// Given: a created pull request that fails one of the checks against GitHub or the disk
// When: the call finishes
// Then: it stays a candidate: another pull request, another account, a time outside the window,
//       a checkout that is not on the head branch, or a failing `gh`
#[tokio::test(start_paused = true)]
async fn every_check_that_fails_leaves_a_candidate() {
    let wrong_head = |mut origin: PullRequestOrigin| {
        origin.head_branch = "other".into();
        origin
    };
    let cases: Vec<(
        &str,
        Result<PullRequestOrigin, FetchError>,
        Option<CheckoutResolution>,
    )> = vec![
        (
            "another pull request",
            Ok(PullRequestOrigin {
                canonical: key(8),
                ..origin(7, 3)
            }),
            None,
        ),
        (
            "another account",
            Ok(PullRequestOrigin {
                author_login: "someone".into(),
                ..origin(7, 3)
            }),
            None,
        ),
        (
            "no author",
            Ok(PullRequestOrigin {
                author_login: String::new(),
                ..origin(7, 3)
            }),
            None,
        ),
        (
            "a blank account on both sides",
            Ok(PullRequestOrigin {
                viewer_login: "  ".into(),
                author_login: "  ".into(),
                ..origin(7, 3)
            }),
            None,
        ),
        (
            "a blank asking account",
            Ok(PullRequestOrigin {
                viewer_login: " ".into(),
                ..origin(7, 3)
            }),
            None,
        ),
        ("created long before", Ok(origin(7, -61)), None),
        ("created long after", Ok(origin(7, 6 + 61)), None),
        (
            "gh failed",
            Err(FetchError::Unauthenticated("no".into())),
            None,
        ),
        (
            "another checkout",
            Ok(wrong_head(origin(7, 3))),
            Some(CheckoutResolution::Missing(CheckoutMiss::NoCheckout)),
        ),
        (
            "unknown head repository",
            Ok(origin(7, 3)),
            Some(CheckoutResolution::Missing(
                CheckoutMiss::HeadRepositoryUnknown,
            )),
        ),
    ];
    for (name, answer, resolution) in cases {
        let world = World::new();
        let mut process = tracked(&world);
        process.source.push_origin(&key(7), answer);
        if let Some(resolution) = resolution {
            process.environment.set_call_resolution(resolution);
        }
        started(&process, "call-1", 0);
        completed(&process, "call-1", 7, 6);
        settled(&mut process).await;
        assert_candidate_only(&process, 1);
        assert!(process.source.calls().is_empty(), "{name}");
    }
}

// Given: a created pull request whose creation time is near the edge of the window
// When: the call finishes
// Then: 60 seconds before the start and after the end still count, 61 do not
#[tokio::test(start_paused = true)]
async fn the_creation_window_is_the_events_own_time_plus_or_minus_a_minute() {
    for (created, linked) in [(-60, true), (-61, false), (6 + 60, true), (6 + 61, false)] {
        let world = World::new();
        let mut process = tracked(&world);
        process.source.push_origin(&key(7), Ok(origin(7, created)));
        process.source.push_ok(&key(7), open_running(7));
        started(&process, "call-1", 0);
        completed(&process, "call-1", 7, 6);
        settled(&mut process).await;
        assert_eq!(
            !process.state("t1").active_links.is_empty(),
            linked,
            "{created}"
        );
    }
}

// Given: a job whose terminal event is seen long after the job ended, and an event of the
//        job's time far from the wall clock the service itself reads
// When: it finishes
// Then: its end is taken from the event's clocks and the job's end time, not from when it was seen
#[tokio::test(start_paused = true)]
async fn a_job_ends_when_it_ended_not_when_it_was_seen() {
    for (created, linked) in [(5 + 59, true), (5 + 61, false)] {
        let world = World::new();
        let mut process = tracked(&world);
        process.source.push_origin(&key(7), Ok(origin(7, created)));
        process.source.push_ok(&key(7), open_running(7));
        started(&process, "call-1", 0);
        let url = format!("https://github.com/{REPOSITORY}/pull/7\n");
        // Seen at wall second T0 + 100 and monotonic second 500, for a job that ended at
        // monotonic second 405: 95 seconds earlier, which is T0 + 5.
        chunk(
            &process,
            "call-1",
            0,
            &url,
            "completed",
            Some(0),
            (5 + 95, 500),
            Some(405),
        );
        settled(&mut process).await;
        assert_eq!(
            !process.state("t1").active_links.is_empty(),
            linked,
            "{created}"
        );
    }
}

// Given: "already exists" output of an open pull request that GitHub says is the one the message
//        names, created long before the call
// When: the call finishes
// Then: the old creation time is accepted; with another base, head, owner or state, or an
//       author that is not the account, it is not
#[tokio::test(start_paused = true)]
async fn an_existing_pull_request_named_by_github_is_linked_only_when_github_agrees() {
    let output = format!(
        "exit_code: 1\na pull request for branch \"feat\" into branch \"main\" already exists:\nhttps://github.com/{REPOSITORY}/pull/7\n"
    );
    let cases: Vec<(&str, PullRequestOrigin, bool)> = vec![
        ("agrees", origin(7, -86_400), true),
        (
            "another base",
            PullRequestOrigin {
                base_branch: "release".into(),
                ..origin(7, -86_400)
            },
            false,
        ),
        (
            "another head",
            PullRequestOrigin {
                head_branch: "other".into(),
                ..origin(7, -86_400)
            },
            false,
        ),
        (
            "another head repository",
            PullRequestOrigin {
                head_repository: Some("alice/evorch".into()),
                ..origin(7, -86_400)
            },
            false,
        ),
        (
            "merged",
            PullRequestOrigin {
                state: PullRequestState::Merged,
                ..origin(7, -86_400)
            },
            false,
        ),
        (
            "closed",
            PullRequestOrigin {
                state: PullRequestState::Closed,
                ..origin(7, -86_400)
            },
            false,
        ),
        (
            "another author",
            PullRequestOrigin {
                author_login: "alice".into(),
                ..origin(7, -86_400)
            },
            false,
        ),
        ("created in the future", origin(7, 6 + 61), false),
    ];
    for (name, answer, linked) in cases {
        let world = World::new();
        let mut process = tracked(&world);
        process.source.push_origin(&key(7), Ok(answer));
        process.source.push_ok(&key(7), open_running(7));
        started(&process, "call-1", 0);
        completed_with(&process, "call-1", &output, true, None, 6);
        settled(&mut process).await;
        assert_eq!(
            !process.state("t1").active_links.is_empty(),
            linked,
            "{name}"
        );
    }

    let fork = output.replace("branch \"feat\"", "branch \"alice:feat\"");
    let world = World::new();
    let mut process = tracked(&world);
    process.source.push_origin(
        &key(7),
        Ok(PullRequestOrigin {
            head_repository: Some("alice/evorch".into()),
            ..origin(7, -86_400)
        }),
    );
    process.source.push_ok(&key(7), open_running(7));
    started(&process, "call-1", 0);
    completed_with(&process, "call-1", &fork, true, None, 6);
    settled(&mut process).await;
    assert!(
        !process.state("t1").active_links.is_empty(),
        "a fork's `owner:branch`"
    );

    // A job that ended with the code `gh` has for an existing pull request.
    let world = World::new();
    let mut process = tracked(&world);
    process.source.push_origin(&key(7), Ok(origin(7, -86_400)));
    process.source.push_ok(&key(7), open_running(7));
    started(&process, "call-1", 0);
    chunk(
        &process,
        "call-1",
        0,
        &format!("{EXISTS}\nhttps://github.com/{REPOSITORY}/pull/7\n"),
        "failed",
        Some(1),
        (6, 6),
        Some(5),
    );
    settled(&mut process).await;
    assert!(
        !process.state("t1").active_links.is_empty(),
        "a job that said the pull request exists"
    );
}

// Given: calls that are not an accepted `gh pr create`, or whose output is not the whole of one
// When: they finish with a pull request in the output
// Then: GitHub is not asked, and the pull request is a candidate
#[tokio::test(start_paused = true)]
async fn what_is_not_exactly_a_create_with_its_whole_output_is_never_asked_about() {
    let piped = format!("{COMMAND} | tail -3");
    let sandboxed = |access: Option<&str>| {
        let mut value = input(COMMAND);
        match access {
            Some(access) => value["sandbox_access"] = json!(access),
            None => {
                value.as_object_mut().unwrap().remove("sandbox_access");
            }
        }
        value
    };
    let mut with_args = input("gh pr create");
    with_args["args"] = json!(["--help;", "cd /b && gh pr create --title t --body b"]);
    let mut interactive = input(COMMAND);
    interactive["interactive"] = json!(true);
    let mut no_cwd = input(&COMMAND.replace("cd /work/wt && ", ""));
    no_cwd.as_object_mut().unwrap().remove("cwd");
    let mut relative_cwd = input(&COMMAND.replace("cd /work/wt && ", ""));
    relative_cwd["cwd"] = json!("relative/dir");
    let inputs: Vec<(&str, Value)> = vec![
        ("a pipe", input(&piped)),
        ("isolated", sandboxed(Some("isolated"))),
        ("network", sandboxed(Some("network"))),
        ("unspecified", sandboxed(None)),
        ("args", with_args),
        ("interactive", interactive),
        ("no directory", no_cwd),
        ("a relative directory", relative_cwd),
        (
            "a relative cd",
            input("cd wt && gh pr create --title t --body b"),
        ),
        (
            "another command first",
            input("git push && gh pr create --title t --body b"),
        ),
        (
            "a copied notice",
            input("echo x && gh pr create --title t --body b"),
        ),
        (
            "a redirect",
            input("gh pr create --base release >create.log 2>&1; cat old-create.log"),
        ),
        (
            "an assignment",
            input("GH_TOKEN=x gh pr create --title t --body b"),
        ),
        (
            "a heredoc",
            input("gh pr create --title t --body \"$(cat <<'EOF'\nb\nEOF\n)\""),
        ),
    ];
    for (name, input) in inputs {
        let world = World::new();
        let mut process = tracked(&world);
        started_with(&process, "call-1", input, 0, None);
        completed(&process, "call-1", 7, 6);
        settled(&mut process).await;
        assert_candidate_only(&process, 0);
        assert!(process.environment.call_resolutions().is_empty(), "{name}");
    }

    // A call nobody saw start, and one that a call of run_js made.
    let world = World::new();
    let mut process = tracked(&world);
    completed(&process, "unseen", 7, 6);
    started_with(&process, "nested", input(COMMAND), 0, Some("outer"));
    completed(&process, "nested", 8, 6);
    settled(&mut process).await;
    assert_eq!(process.source.origin_calls().len(), 0);

    // The shell's `gh` and the core's differ in context.
    let world = World::new();
    let mut process = tracked(&world);
    process.environment.differ_in_gh_context();
    started(&process, "call-1", 0);
    completed(&process, "call-1", 7, 6);
    settled(&mut process).await;
    assert_candidate_only(&process, 0);
}

// Given: synchronous results that are not what `gh` printed when it ran to its end
// When: the call finishes with a pull request in the text
// Then: GitHub is not asked
#[tokio::test(start_paused = true)]
async fn a_result_that_is_not_gh_to_its_end_is_not_trusted() {
    let url = format!("https://github.com/{REPOSITORY}/pull/7");
    let cases: Vec<(&str, String, bool, Option<Value>)> = vec![
        (
            "a refusal",
            format!("the command was refused: {url}"),
            true,
            None,
        ),
        (
            "a start that failed",
            format!("spawn failed: {url}"),
            true,
            None,
        ),
        (
            "a detail",
            format!("exit_code: 0\n{url}\n"),
            false,
            Some(json!({"shell": {}})),
        ),
        (
            "a timeout",
            format!("exit_code: -1\ntimed out after 5 ms; partial output follows\n{url}\n"),
            true,
            Some(json!({})),
        ),
        (
            "a killed command",
            format!("exit_code: -1\n{url}\n"),
            true,
            None,
        ),
        (
            "an error flag that disagrees",
            format!("exit_code: 0\n{url}\n"),
            true,
            None,
        ),
        (
            "a code that disagrees",
            format!("exit_code: 1\n{url}\n"),
            false,
            None,
        ),
        (
            "a signal after the address was printed",
            format!("exit_code: 143\n{url}\n"),
            true,
            None,
        ),
        (
            "a failure with no notice of an existing pull request",
            format!("exit_code: 1\n{url}\n"),
            true,
            None,
        ),
        (
            "a success that says the pull request exists",
            format!("exit_code: 0\n{EXISTS}\n{url}\n"),
            false,
            None,
        ),
        (
            "a signal after an existing pull request was named",
            format!("exit_code: 143\n{EXISTS}\n{url}\n"),
            true,
            None,
        ),
        (
            "a replaced line",
            format!("exit_code: 0\n{NOTICE}\n{url}\n"),
            false,
            None,
        ),
        (
            "a redaction",
            format!("exit_code: 0\n[REDACTED:token]\n{url}\n"),
            false,
            None,
        ),
        (
            "a lossy byte",
            format!("exit_code: 0\n\u{fffd}\n{url}\n"),
            false,
            None,
        ),
        (
            "two pull requests",
            format!("exit_code: 0\n{url}\nhttps://github.com/{REPOSITORY}/pull/8\n"),
            false,
            None,
        ),
    ];
    for (name, output, is_error, detail) in cases {
        let world = World::new();
        let mut process = tracked(&world);
        started(&process, "call-1", 0);
        completed_with(&process, "call-1", &output, is_error, detail, 6);
        settled(&mut process).await;
        let asked = process.source.origin_calls().len();
        assert_eq!(asked, 0, "{name}");
        assert!(process.state("t1").active_links.is_empty(), "{name}");
    }
}

// Given: jobs whose output is cut, scattered or whose end is not a plain exit of `gh`
// When: they end
// Then: GitHub is not asked
#[tokio::test(start_paused = true)]
async fn a_job_output_that_may_not_be_whole_is_not_trusted() {
    let url = format!("https://github.com/{REPOSITORY}/pull/7\n");
    let long = format!("{url}{}", "x".repeat(33_000));
    #[allow(clippy::type_complexity)]
    let cases: Vec<(&str, Vec<(u64, String, &str, Option<i32>, Option<u64>)>)> = vec![
        (
            "a gap",
            vec![(10, url.clone(), "completed", Some(0), Some(4))],
        ),
        (
            "a missing middle",
            vec![
                (0, url.clone(), "running", None, None),
                (
                    u64::try_from(url.len()).unwrap() + 5,
                    String::new(),
                    "completed",
                    Some(0),
                    Some(4),
                ),
            ],
        ),
        (
            "longer than one event",
            vec![(0, long, "completed", Some(0), Some(4))],
        ),
        (
            "no exit code",
            vec![(0, url.clone(), "failed", None, Some(4))],
        ),
        (
            "a signal",
            vec![(0, url.clone(), "failed", Some(-1), Some(4))],
        ),
        (
            "a failure with no notice of an existing pull request",
            vec![(0, url.clone(), "failed", Some(1), Some(4))],
        ),
        (
            "a termination after the address was printed",
            vec![(0, url.clone(), "failed", Some(143), Some(4))],
        ),
        (
            "a success that says the pull request exists",
            vec![(0, format!("{EXISTS}\n{url}"), "completed", Some(0), Some(4))],
        ),
        (
            "a termination after an existing pull request was named",
            vec![(0, format!("{EXISTS}\n{url}"), "failed", Some(143), Some(4))],
        ),
        (
            "a timeout",
            vec![(0, url.clone(), "timed_out", None, Some(4))],
        ),
        (
            "a cancel",
            vec![(0, url.clone(), "cancelled", None, Some(4))],
        ),
        (
            "no end time",
            vec![(0, url.clone(), "completed", Some(0), None)],
        ),
        (
            "a replaced line",
            vec![(0, format!("{NOTICE}\n{url}"), "completed", Some(0), Some(4))],
        ),
        (
            "two pull requests",
            vec![(
                0,
                format!("{url}https://github.com/{REPOSITORY}/pull/8\n"),
                "completed",
                Some(0),
                Some(4),
            )],
        ),
    ];
    for (name, events) in cases {
        let world = World::new();
        let mut process = tracked(&world);
        started(&process, "call-1", 0);
        for (offset, text, status, code, ended) in events {
            chunk(
                &process,
                "call-1",
                offset,
                &text,
                status,
                code,
                (5, 5),
                ended,
            );
        }
        settled(&mut process).await;
        assert_eq!(process.source.origin_calls().len(), 0, "{name}");
        assert!(process.state("t1").active_links.is_empty(), "{name}");
    }
}

// Given: a pull request the thread already decided about, and a presented candidate that was
//        ignored
// When: its `gh pr create` finishes
// Then: GitHub is not asked: ignored, linked and unlinked pull requests are not linked again
#[tokio::test(start_paused = true)]
async fn what_the_thread_decided_is_not_linked_again() {
    let world = World::new();
    let mut process = tracked(&world);
    // Ignored.
    completed_with(&process, "seen", &created_output(7), false, None, 1);
    settled(&mut process).await;
    let candidate = process
        .storage_handle
        .pull_request_candidates("t1", None)
        .unwrap()[0]
        .candidate_id;
    process
        .storage_handle
        .dismiss_pull_request_candidate("t1", candidate, 5)
        .unwrap();
    started(&process, "call-1", 0);
    completed(&process, "call-1", 7, 6);
    // Linked already, then unlinked.
    process.link_directly("t1", 8);
    started(&process, "call-2", 0);
    completed(&process, "call-2", 8, 6);
    let revision = process.state("t1").lifecycle_revision;
    process
        .storage_handle
        .unlink_pull_request("t1", revision, None, 9)
        .unwrap();
    started(&process, "call-3", 0);
    completed(&process, "call-3", 8, 6);
    settled(&mut process).await;
    assert_eq!(process.source.origin_calls().len(), 0);
    assert!(process.state("t1").active_links.is_empty());
}

// Given: a link asked for, and the thread, the candidate or the settings changing while GitHub
//        is asked, the checkout is looked for, or the write is queued
// When: the check reaches that point
// Then: nothing is linked, `git` is not started once tracking is off, and the candidate keeps
//       whatever the change made of it
#[tokio::test(start_paused = true)]
async fn a_change_while_the_checks_run_stops_the_link() {
    let off = || PullRequestsConfig {
        enabled: false,
        ..enabled()
    };

    // Ignored while GitHub was asked.
    let world = World::new();
    let mut process = tracked(&world);
    process.source.push_origin(&key(7), Ok(origin(7, 3)));
    let storage = process.storage_handle.clone();
    process.at_stage(Stage::AutoLinkCheckout, move || {
        let id = storage.pull_request_candidates("t1", None).unwrap()[0].candidate_id;
        storage.dismiss_pull_request_candidate("t1", id, 5).unwrap();
    });
    started(&process, "call-1", 0);
    completed(&process, "call-1", 7, 6);
    settled(&mut process).await;
    assert!(process.state("t1").active_links.is_empty());
    assert_eq!(candidate_state(&process), vec![CandidateState::Dismissed]);

    // A person linked it meanwhile.
    let world = World::new();
    let mut process = tracked(&world);
    process.source.push_origin(&key(7), Ok(origin(7, 3)));
    let storage = process.storage_handle.clone();
    process.at_stage(Stage::AutoLinkCheckout, move || {
        storage
            .link_pull_request(storage::pull_requests::LinkPullRequest {
                thread_id: "t1".into(),
                key: key(7),
                expected_revision: 0,
                at_ns: 5,
            })
            .unwrap();
    });
    started(&process, "call-1", 0);
    completed(&process, "call-1", 7, 6);
    settled(&mut process).await;
    let state = process.state("t1");
    assert_eq!(state.active_links.len(), 1);
    assert_eq!(state.primary().unwrap().origin, LinkOrigin::Explicit);

    // Tracking turned off before `git`.
    let world = World::new();
    let mut process = tracked(&world);
    process.source.push_origin(&key(7), Ok(origin(7, 3)));
    let service = process.service.clone();
    process.at_stage(Stage::AutoLinkCheckout, move || {
        service.update_settings(off()).unwrap();
    });
    started(&process, "call-1", 0);
    completed(&process, "call-1", 7, 6);
    settled(&mut process).await;
    assert!(
        process.environment.call_resolutions().is_empty(),
        "git was not started"
    );
    assert!(process.state("t1").active_links.is_empty());

    // Tracking turned off between the queueing and the application of the write, on the
    // writer's own thread.
    let world = World::new();
    let mut process = tracked(&world);
    process.source.push_origin(&key(7), Ok(origin(7, 3)));
    let service = process.service.clone();
    process.at_stage(Stage::AutoLinkApply, move || {
        service.update_settings(off()).unwrap();
    });
    started(&process, "call-1", 0);
    completed(&process, "call-1", 7, 6);
    settled(&mut process).await;
    assert_eq!(
        process.state("t1").lifecycle_revision,
        0,
        "no revision moved"
    );
    assert!(process.state("t1").active_links.is_empty());
    assert_eq!(candidate_state(&process), vec![CandidateState::Presented]);

    // The service stopped.
    let world = World::new();
    let mut process = tracked(&world);
    process.source.push_origin(&key(7), Ok(origin(7, 3)));
    let service = process.service.clone();
    process.at_stage(Stage::AutoLinkApply, move || service.shutdown());
    started(&process, "call-1", 0);
    completed(&process, "call-1", 7, 6);
    settled(&mut process).await;
    assert!(process.state("t1").active_links.is_empty());
}

// Given: two checks that have decided and still hold their places, and a third call
// When: the third finishes, then one of the two ends and a fourth call finishes
// Then: GitHub is not asked about the third; once a place is free, it is asked about the fourth
#[tokio::test(start_paused = true)]
async fn only_two_checks_run_at_once() {
    use crate::pull_requests::service::StageGate;
    use tokio::sync::oneshot;

    let world = World::new();
    let mut process = tracked(&world);
    for number in [7, 8, 9, 10] {
        process
            .source
            .push_origin(&key(number), Ok(origin(number, 3)));
        process.source.push_ok(&key(number), open_running(number));
    }
    let inner = process.service.inner().clone();

    // Two real checks, each held once it has decided.
    let mut held = Vec::new();
    for (call, number) in [("call-1", 7), ("call-2", 8)] {
        let (arrived, arrival) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        inner
            .stage_gates
            .lock()
            .unwrap()
            .insert(Stage::AutoLinkHeld, StageGate { arrived, release });
        started(&process, call, 0);
        completed(&process, call, number, 6);
        arrival.await.unwrap();
        held.push(resume);
    }

    // The observer takes events in turn and blocking work runs inline in tests, so it has
    // decided about the third call once the candidate of the third pull request is presented.
    started(&process, "call-3", 0);
    completed(&process, "call-3", 9, 6);
    loop {
        if matches!(
            process.next().await,
            PullRequestEvent::CandidateChanged { pull_request, .. } if pull_request.number == 9
        ) {
            break;
        }
    }
    assert_eq!(process.source.origin_calls().len(), 2);

    // One check ends, which frees its place, and the fourth call is asked about.
    held.remove(0).send(()).unwrap();
    inner
        .auto_link_tasks
        .subscribe()
        .wait_for(|(_, ended)| *ended >= 1)
        .await
        .unwrap();
    started(&process, "call-4", 0);
    completed(&process, "call-4", 10, 6);
    held.remove(0).send(()).unwrap();
    settled(&mut process).await;

    let asked: Vec<_> = process
        .source
        .origin_calls()
        .iter()
        .map(|asked| asked.number)
        .collect();
    assert_eq!(asked, vec![7, 8, 10]);
    let linked: Vec<_> = process
        .state("t1")
        .active_links
        .iter()
        .map(|link| link.key.number)
        .collect();
    assert_eq!(linked.len(), 3);
    assert!(!linked.contains(&9), "the third stays a candidate");
}

// Given: a thread of one run and a pull request created by a run of another thread
// When: both finish
// Then: each pull request is linked to the thread that ran the call, and to no other
#[tokio::test(start_paused = true)]
async fn the_pull_request_is_linked_to_the_thread_that_ran_the_call() {
    let world = World::new();
    let mut process = tracked(&world);
    process.environment.bind("r2", "t2");
    process.source.push_origin(&key(7), Ok(origin(7, 3)));
    process.source.push_ok(&key(7), open_running(7));
    started(&process, "call-1", 0);
    completed(&process, "call-1", 7, 6);
    settled(&mut process).await;
    assert_eq!(process.state("t1").active_links.len(), 1);
    assert!(process.state("t2").active_links.is_empty());
}
