#![cfg(target_os = "linux")]
//! #1521: the end of a run's SDK session directory against the deletion of its thread. The SDK
//! client runs against the pinned (MCP-observing) bundle in the product sandbox and the offline
//! loopback mock; nothing leaves the machine.
//!
//! No test here waits on a clock.
mod claude_agent_sdk_support;

use std::sync::{Arc, Mutex};

use claude_agent_sdk_support::held::Held;
use claude_agent_sdk_support::mock::Mock;
use claude_agent_sdk_support::{observed_bundle_dir, tree};
use providers::{
    ChatRequest, ContentBlock, Message, ObservationContext, ProviderAuth, ProviderClient, Role,
    provider::claude_agent_sdk::{
        ClaudeAgentSdkClient, OFFLINE_ACCOUNT_ID, ProcSource, ProcStat, SdkLaunch, SdkSettings,
        end_pending_for_tests, finish_run, forget_run, install_host_services, live_sessions,
        max_resident_sessions, release_run, resident_trees, retire_with_proc_source_for_tests,
        run_copy_dir, set_max_resident_sessions, suspend_all, wait_retired,
    },
};
use sandbox::SpawnLedger;

const MODEL: &str = "claude-sonnet-5-5";

struct Rig {
    mock: Mock,
    client: Arc<ClaudeAgentSdkClient>,
    ledger: SpawnLedger,
    auth: ProviderAuth,
    /// What the sessions' scratch directories and the runs' copies live under.
    base: std::path::PathBuf,
    _dir: test_socket_dir::SplitDir,
}

impl Rig {
    async fn new() -> Self {
        let mock = Mock::start().await;
        let dir = test_socket_dir::SplitDir::new();
        let ca = dir.sockets().join("mock-ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let ledger = SpawnLedger::new();
        let base = dir.sockets().join("sdk");
        install_host_services(ledger.clone(), &base).unwrap();
        let client = Arc::new(ClaudeAgentSdkClient::new(
            SdkSettings {
                profile: "claude".into(),
                account_id: OFFLINE_ACCOUNT_ID.into(),
                models: vec![MODEL.into()],
                bundle_dir: observed_bundle_dir(),
                launch: SdkLaunch::Offline {
                    addr: mock.addr,
                    ca,
                },
            },
            None,
        ));
        Self {
            mock,
            client,
            ledger,
            auth: ProviderAuth::new(OFFLINE_ACCOUNT_ID),
            base,
            _dir: dir,
        }
    }

    fn request(run: &str, text: &str) -> ChatRequest {
        let message = |role, text: &str| Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        };
        ChatRequest {
            sdk_boundary: None,
            responses_replay: None,
            model: MODEL.into(),
            messages: vec![
                message(Role::System, "instructions"),
                message(Role::User, text),
            ],
            tools: vec![providers::ToolSpec {
                name: "read".into(),
                description: "A host tool of the deletion test".into(),
                description_overridden: false,
                codex_nullable_closed_v1: false,
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"],
                }),
            }],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            service_tier: None,
            access_program: None,
            output_schema: None,
            tool_choice: None,
            observation: Some(ObservationContext {
                run_id: run.into(),
                ..Default::default()
            }),
        }
    }

    /// Every live member of every tree the ledger has a leader for.
    fn live_members(&self) -> Vec<u32> {
        self.ledger
            .children()
            .iter()
            .filter_map(|child| child.leader)
            .flat_map(|leader| tree::tree(u32::try_from(leader).unwrap()))
            .map(|proc| proc.pid)
            .collect()
    }

    /// What is left under the base: the runs' copies and the sessions' scratch directories.
    fn leftovers(&self) -> Vec<std::path::PathBuf> {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                out.push(path.clone());
                if path.is_dir() {
                    walk(&path, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.base, &mut out);
        out.retain(|path| {
            // The two roots themselves stay; what a run or a session made under them must not.
            path.parent() != Some(self.base.as_path())
        });
        out
    }
}

// Given: a run that holds an idle SDK session, with its transcript copy and its scratch
//        directory, whose thread is deleted by a thread that is on no runtime (as the thread
//        retention worker does)
// When: the deletion returns, and the run is then asked for a new request
// Then: when the deletion returned, the session's processes were gone and neither its copy nor
//       its scratch directory was left (no wait for the retirements was needed); and the new
//       request is refused: nothing reached the model, no process was spawned and nothing was
//       written again
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_deleted_on_no_runtime_leaves_nothing_and_nothing_starts_after() {
    const RUN: &str = "delete-no-runtime";
    let rig = Rig::new().await;
    rig.client
        .send(&rig.auth, &Rig::request(RUN, "hello"))
        .await
        .unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    assert!(run_dir.exists());
    assert_eq!(live_sessions(), 1);
    assert!(
        !rig.leftovers().is_empty(),
        "the session's directories exist"
    );
    let spawned = rig.ledger.child_stats().registered;
    assert_eq!(rig.mock.requests().len(), 1);

    let (done, deleted) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        forget_run(RUN);
        let _ = done.send(());
    });
    deleted.await.unwrap();

    assert!(!run_dir.exists(), "the run's copy is gone");
    assert_eq!(live_sessions(), 0);
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
    assert!(rig.leftovers().is_empty(), "{:?}", rig.leftovers());

    let refused = rig
        .client
        .send(&rig.auth, &Rig::request(RUN, "after the deletion"))
        .await
        .expect_err("a deleted run is not sent for");
    assert!(refused.to_string().contains("was deleted"), "{refused}");
    assert_eq!(rig.mock.requests().len(), 1, "nothing reached the model");
    assert_eq!(
        rig.ledger.child_stats().registered,
        spawned,
        "nothing was spawned"
    );
    assert!(rig.leftovers().is_empty(), "{:?}", rig.leftovers());
    wait_retired().await;
}

// Given: a run that holds an idle SDK session, ended as a terminal run while its session's
//        retirement is held (the drop task that purges the run's copy has not finished)
// When: the run is continued before the purge is done, and the purge is then let go
// Then: the end of the run is pending while the retirement is held, so the request does not
//       overtake the purge; the continued run is served by a new session whose record the
//       purge did not remove
#[tokio::test(flavor = "multi_thread")]
async fn a_run_continued_while_its_session_is_being_purged_is_served_after_the_purge() {
    const RUN: &str = "continue-while-purging";
    let rig = Rig::new().await;
    rig.client
        .send(&rig.auth, &Rig::request(RUN, "hello"))
        .await
        .unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    let reached = Arc::new(tokio::sync::Notify::new());
    let (release, released) = std::sync::mpsc::channel();
    retire_with_proc_source_for_tests(Some((
        RUN.into(),
        Arc::new(Held {
            reached: Arc::clone(&reached),
            release: Mutex::new(released),
        }),
    )));

    release_run(RUN);
    reached.notified().await;
    assert!(
        end_pending_for_tests(RUN),
        "the purge of the ended session is a pending end of the run"
    );
    let continued = {
        let (client, auth) = (Arc::clone(&rig.client), rig.auth.clone());
        let request = Rig::request(RUN, "continued");
        tokio::spawn(async move { client.send(&auth, &request).await })
    };
    drop(release);
    continued.await.unwrap().unwrap();
    retire_with_proc_source_for_tests(None);

    assert_eq!(rig.mock.requests().len(), 2);
    assert_eq!(live_sessions(), 1);
    assert!(
        run_dir.join("binding.json").exists(),
        "the new session's record was not removed by the purge"
    );
    forget_run(RUN);
    wait_retired().await;
    assert!(!run_dir.exists());
}

fn binding_json(run_dir: &std::path::Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(run_dir.join("binding.json")).unwrap()).unwrap()
}

/// What a finished run whose copy is not kept leaves: its dir holds nothing but its launch
/// record, a regular file (a continuation of the finished run reads the stop evidence there).
fn assert_only_launch_record(run_dir: &std::path::Path, why: &str) {
    let names: Vec<String> = std::fs::read_dir(run_dir)
        .unwrap_or_else(|error| panic!("{why}: the dir is gone: {error}"))
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["launch.json"], "{why}");
    assert!(run_dir.join("launch.json").is_file(), "{why}");
}

impl Rig {
    /// The request that continues `RUN` after `answer`, the answer to `Rig::request(run, first)`.
    fn continuation(run: &str, first: &str, answer: Message, next: &str) -> ChatRequest {
        let mut request = Self::request(run, first);
        request.messages.push(answer);
        request.messages.push(Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: next.into() }],
        });
        request
    }

    /// The scratch directories of the live core's sessions (not the runs' copies).
    fn scratch_dirs(&self) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(self.base.join(std::process::id().to_string()))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect()
    }
}

/// A process table that cannot be read: the stop of a session is never confirmed.
struct Blind;

impl ProcSource for Blind {
    fn pids(&self) -> Result<Vec<u32>, String> {
        Err("the process table cannot be read".into())
    }
    fn stat(&self, _: u32) -> Result<Option<ProcStat>, String> {
        Err("the process table cannot be read".into())
    }
    fn ns_pids(&self, _: u32) -> Result<Option<Vec<u32>>, String> {
        Err("the process table cannot be read".into())
    }
}

// Given: a run whose idle session finished naturally (`finish_run`)
// When: its retirement is done, and then the run is asked again
// Then: only the transcript copy and the record that releases it stay (the record is the one the
//       session wrote, but for its holder), with no process, resident slot or scratch directory;
//       the next request resumes the same SDK session; and a later deletion leaves nothing
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_run_keeps_only_its_copy_and_the_next_request_resumes_the_same_session() {
    const RUN: &str = "finish-keep";
    let rig = Rig::new().await;
    let answered = rig
        .client
        .send(&rig.auth, &Rig::request(RUN, "hello"))
        .await
        .unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    let mut expected = binding_json(&run_dir);
    assert_eq!(expected["holder"], std::process::id());

    finish_run(RUN);
    wait_retired().await;

    expected["holder"] = 0.into();
    assert_eq!(
        binding_json(&run_dir),
        expected,
        "released, and otherwise as written"
    );
    assert_eq!(live_sessions(), 0);
    assert_eq!(resident_trees(), 0);
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
    assert!(rig.scratch_dirs().is_empty(), "{:?}", rig.scratch_dirs());
    assert!(
        rig.leftovers()
            .iter()
            .all(|path| path.starts_with(&run_dir)),
        "{:?}",
        rig.leftovers()
    );

    let spawned = rig.ledger.child_stats().registered;
    rig.client
        .send(
            &rig.auth,
            &Rig::continuation(RUN, "hello", answered.message, "and again"),
        )
        .await
        .unwrap();
    assert_eq!(rig.mock.requests().len(), 2);
    assert!(
        rig.ledger.child_stats().registered > spawned,
        "a new session was started to resume it"
    );
    let resumed = binding_json(&run_dir);
    assert_eq!(
        resumed["session_id"], expected["session_id"],
        "the same SDK session"
    );
    assert_eq!(resumed["holder"], std::process::id());

    forget_run(RUN);
    wait_retired().await;
    assert!(!run_dir.exists());
    assert_eq!(live_sessions(), 0);
    assert_eq!(resident_trees(), 0);
    assert!(rig.leftovers().is_empty(), "{:?}", rig.leftovers());
}

// Given: a finished run whose retirement is held (the keep decision has not been made)
// When: its thread is deleted, from the runtime or from a thread that is on no runtime, and the
//       retirement is let go
// Then: nothing of the run stays whichever came first, and nothing is started for it again
async fn delete_a_finished_run_while_it_is_retiring(outside_runtime: bool, run: &'static str) {
    let rig = Rig::new().await;
    rig.client
        .send(&rig.auth, &Rig::request(run, "hello"))
        .await
        .unwrap();
    let run_dir = run_copy_dir(run).unwrap();
    let spawned = rig.ledger.child_stats().registered;
    let reached = Arc::new(tokio::sync::Notify::new());
    let (release, released) = std::sync::mpsc::channel();
    retire_with_proc_source_for_tests(Some((
        run.into(),
        Arc::new(Held {
            reached: Arc::clone(&reached),
            release: Mutex::new(released),
        }),
    )));

    finish_run(run);
    reached.notified().await;
    assert!(
        end_pending_for_tests(run),
        "the keep decision is a pending end of the run"
    );
    let deleted = outside_runtime.then(|| {
        let (done, deleted) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            forget_run(run);
            let _ = done.send(());
        });
        deleted
    });
    if deleted.is_none() {
        forget_run(run);
    }
    drop(release);
    if let Some(deleted) = deleted {
        deleted.await.unwrap();
    }
    wait_retired().await;
    retire_with_proc_source_for_tests(None);

    assert!(!run_dir.exists(), "the run's copy is gone");
    assert_eq!(live_sessions(), 0);
    assert_eq!(resident_trees(), 0);
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
    assert!(rig.leftovers().is_empty(), "{:?}", rig.leftovers());
    let refused = rig
        .client
        .send(&rig.auth, &Rig::request(run, "after the deletion"))
        .await
        .expect_err("a deleted run is not sent for");
    assert!(refused.to_string().contains("was deleted"), "{refused}");
    assert_eq!(rig.mock.requests().len(), 1, "nothing reached the model");
    assert_eq!(
        rig.ledger.child_stats().registered,
        spawned,
        "nothing was spawned"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_deleted_while_a_finished_run_retires_leaves_nothing() {
    delete_a_finished_run_while_it_is_retiring(false, "finish-delete").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_deleted_on_no_runtime_while_a_finished_run_retires_leaves_nothing() {
    delete_a_finished_run_while_it_is_retiring(true, "finish-delete-outside").await;
}

// Given: a finished run whose session cannot be confirmed stopped / has no session left / whose
//        record on disk is not the one the session wrote
// When: the run is finished
// Then: it is ended as a release does: nothing of its copy stays but its launch record (the
//       evidence of its last tree's stop, which is all a continuation of the finished run reads)
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_run_whose_stop_is_not_confirmed_keeps_only_its_launch_record() {
    const RUN: &str = "finish-blind";
    let rig = Rig::new().await;
    rig.client
        .send(&rig.auth, &Rig::request(RUN, "hello"))
        .await
        .unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    retire_with_proc_source_for_tests(Some((RUN.into(), Arc::new(Blind))));
    finish_run(RUN);
    wait_retired().await;
    retire_with_proc_source_for_tests(None);
    assert_only_launch_record(&run_dir, "an unconfirmed stop keeps no copy");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finished_run_without_a_session_keeps_only_its_launch_record() {
    const RUN: &str = "finish-no-session";
    let rig = Rig::new().await;
    rig.client
        .send(&rig.auth, &Rig::request(RUN, "hello"))
        .await
        .unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    suspend_all().await;
    assert_eq!(
        binding_json(&run_dir)["holder"],
        0,
        "a planned stop keeps the copy"
    );
    finish_run(RUN);
    wait_retired().await;
    assert_only_launch_record(&run_dir, "no session of the run was there to keep it");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finished_run_whose_record_is_not_the_sessions_keeps_only_its_launch_record() {
    const RUN: &str = "finish-changed";
    let rig = Rig::new().await;
    rig.client
        .send(&rig.auth, &Rig::request(RUN, "hello"))
        .await
        .unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    let mut binding = binding_json(&run_dir);
    binding["turns"] = 99.into();
    std::fs::write(
        run_dir.join("binding.json"),
        serde_json::to_vec_pretty(&binding).unwrap(),
    )
    .unwrap();
    finish_run(RUN);
    wait_retired().await;
    assert_only_launch_record(&run_dir, "a record the session did not write is not kept");
}

// Given: the resident limit is 1 and a finished run's retirement is held, so its end is pending
// When: the run is asked again
// Then: the request waits for the end (it is not refused, and nothing is spawned or sent while
//       it waits); after the end, the old session's resident slot, relay socket and scratch
//       directory are free: the request resumes the same session within the limit of 1, and
//       leaves one scratch directory, the new session's
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_waits_for_a_finished_run_finds_its_slot_and_scratch_free() {
    const RUN: &str = "finish-order";
    let rig = Rig::new().await;
    let limit = max_resident_sessions();
    set_max_resident_sessions(1);
    let answered = rig
        .client
        .send(&rig.auth, &Rig::request(RUN, "hello"))
        .await
        .unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    let session = binding_json(&run_dir)["session_id"].clone();
    let spawned = rig.ledger.child_stats().registered;
    let reached = Arc::new(tokio::sync::Notify::new());
    let (release, released) = std::sync::mpsc::channel();
    retire_with_proc_source_for_tests(Some((
        RUN.into(),
        Arc::new(Held {
            reached: Arc::clone(&reached),
            release: Mutex::new(released),
        }),
    )));
    finish_run(RUN);
    reached.notified().await;
    assert!(end_pending_for_tests(RUN));

    let request = Rig::continuation(RUN, "hello", answered.message, "and again");
    let mut pending = std::pin::pin!(rig.client.stream(&rig.auth, &request));
    assert!(
        futures_util::poll!(pending.as_mut()).is_pending(),
        "the request waits for the end of the run"
    );
    assert_eq!(rig.mock.requests().len(), 1);
    assert_eq!(rig.ledger.child_stats().registered, spawned);

    drop(release);
    let mut stream = pending.await.expect("the request is served, not refused");
    while let Some(event) = futures_util::StreamExt::next(&mut stream).await {
        if matches!(event.unwrap(), providers::StreamEvent::Completed { .. }) {
            break;
        }
    }
    retire_with_proc_source_for_tests(None);
    assert_eq!(rig.mock.requests().len(), 2);
    assert_eq!(
        binding_json(&run_dir)["session_id"],
        session,
        "the same session"
    );
    assert_eq!(live_sessions(), 1);
    assert_eq!(resident_trees(), 1);
    assert_eq!(rig.scratch_dirs().len(), 1, "{:?}", rig.scratch_dirs());

    set_max_resident_sessions(limit);
    forget_run(RUN);
    wait_retired().await;
}

// Given: a finished run whose transcript copy holds a credential-shaped value (assembled here,
//        never a real one), or a link, or cannot be read
// When: the run is finished
// Then: the copy is not kept (only the launch record stays), though the record and the stop are
//       as a kept copy needs: the copy
//       was written before the host redacted its own saved history
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_run_whose_copy_shows_a_credential_or_a_link_keeps_only_its_launch_record() {
    let rig = Rig::new().await;
    let credential = format!("{}_{}", "ghp", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
    for (run, plant) in [
        ("finish-secret", 0),
        ("finish-link", 1),
        ("finish-clean", 2),
    ] {
        rig.client
            .send(&rig.auth, &Rig::request(run, "hello"))
            .await
            .unwrap();
        let run_dir = run_copy_dir(run).unwrap();
        let config = run_dir.join("config");
        match plant {
            0 => std::fs::write(config.join("planted.txt"), format!("said {credential}")).unwrap(),
            1 => std::os::unix::fs::symlink("planted.txt", config.join("planted-link")).unwrap(),
            _ => {}
        }
        finish_run(run);
        wait_retired().await;
        if plant == 2 {
            assert!(
                run_dir.join("binding.json").is_file(),
                "{run}: a copy that shows nothing and can be read whole is kept"
            );
        } else {
            assert_only_launch_record(&run_dir, &format!("{run}: the copy is not kept"));
        }
        forget_run(run);
        wait_retired().await;
        assert!(!run_dir.exists());
    }
}

// Given: a finished run whose copy was kept (its retirement is done)
// When: its thread is deleted from a thread that is on no runtime
// Then: the kept copy goes with the deletion, whichever way the runs' end marks were left
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_deleted_on_no_runtime_after_a_run_kept_its_copy_removes_it() {
    const RUN: &str = "finish-keep-delete-outside";
    let rig = Rig::new().await;
    rig.client
        .send(&rig.auth, &Rig::request(RUN, "hello"))
        .await
        .unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    finish_run(RUN);
    wait_retired().await;
    assert_eq!(binding_json(&run_dir)["holder"], 0, "the copy was kept");

    let (done, deleted) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        forget_run(RUN);
        let _ = done.send(());
    });
    deleted.await.unwrap();
    assert!(!run_dir.exists(), "the kept copy is gone");
    assert!(rig.leftovers().is_empty(), "{:?}", rig.leftovers());
    assert_eq!(resident_trees(), 0);
    wait_retired().await;
}

/// Opens `run`, takes it over at a summary boundary (its copy then lives in `stage/<home>` and
/// the first session's `config/` stays behind) and answers the first request of the new session.
/// Returns the new session's directory name and the answer.
async fn run_after_a_summary_boundary(rig: &Rig, run: &str) -> (String, Message) {
    rig.client
        .send(&rig.auth, &Rig::request(run, "hello"))
        .await
        .unwrap();
    let request = Rig::request(run, "a summary stands here");
    let staged = rig.client.stage_candidate(&request).await.unwrap();
    let home = staged.session_id().to_owned();
    staged.adopt("boundary-1", "ckpt-1").unwrap();
    let answered = rig.client.send(&rig.auth, &request).await.unwrap();
    (home, answered.message)
}

// Given: a run that was taken over at a summary boundary and whose first session's `config/`
//        (the only place a credential-shaped value, assembled here, is planted) is still there
//        with the new session's clean copy in `stage/`
// When: the run is finished and its retirement is done, and then it is asked again
// Then: the earlier copy is gone though the new one is kept (released, `holder` 0), and the same
//       new session resumes
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_run_after_a_summary_boundary_keeps_only_the_copy_its_record_names() {
    const RUN: &str = "finish-after-boundary";
    let rig = Rig::new().await;
    let (home, answer) = run_after_a_summary_boundary(&rig, RUN).await;
    let run_dir = run_copy_dir(RUN).unwrap();
    let earlier = run_dir.join("config");
    assert!(earlier.is_dir(), "the first session's copy is still there");
    let credential = format!("{}_{}", "ghp", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
    std::fs::write(earlier.join("planted.txt"), format!("said {credential}")).unwrap();
    std::fs::create_dir_all(run_dir.join("stage").join("old-stage/config")).unwrap();
    std::fs::write(
        run_dir.join("stage/old-stage/config/planted.txt"),
        format!("said {credential}"),
    )
    .unwrap();

    finish_run(RUN);
    wait_retired().await;

    let record = binding_json(&run_dir);
    assert_eq!(record["holder"], 0, "the copy was kept");
    assert_eq!(record["home"], home.as_str());
    assert!(!earlier.exists(), "the earlier copy was removed");
    assert!(run_dir.join("stage").join(&home).join("config").is_dir());
    let staged: Vec<_> = std::fs::read_dir(run_dir.join("stage"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(staged, std::slice::from_ref(&home));
    assert_eq!(live_sessions(), 0);
    assert_eq!(resident_trees(), 0);

    let mut next = Rig::request(RUN, "a summary stands here");
    next.messages.push(answer);
    next.messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: "and again".into(),
        }],
    });
    rig.client.send(&rig.auth, &next).await.unwrap();
    assert_eq!(binding_json(&run_dir)["session_id"], record["session_id"]);
    forget_run(RUN);
    wait_retired().await;
    assert!(!run_dir.exists());
}

// Given: a run taken over at a summary boundary whose `stage/` is a link (the earlier sessions'
//        copies cannot be told apart from what lies behind it, and a link is not followed)
// When: the run is finished
// Then: it is ended as a release does: nothing of it stays but its launch record, and what the
//       link points at is
//       untouched
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_run_after_a_boundary_with_a_linked_stage_keeps_only_its_launch_record() {
    const RUN: &str = "finish-after-boundary-link";
    let rig = Rig::new().await;
    run_after_a_summary_boundary(&rig, RUN).await;
    let run_dir = run_copy_dir(RUN).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::create_dir(elsewhere.path().join("other")).unwrap();
    // Moved aside rather than removed: the live session is still writing into it.
    std::fs::rename(run_dir.join("stage"), run_dir.join("stage-aside")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), run_dir.join("stage")).unwrap();

    finish_run(RUN);
    wait_retired().await;

    assert_only_launch_record(&run_dir, "nothing but its launch record stays");
    assert_eq!(
        rig.leftovers(),
        [run_dir.clone(), run_dir.join("launch.json")],
        "only the run dir and its launch record are left"
    );
    assert!(
        elsewhere.path().join("other").is_dir(),
        "the link was not followed"
    );
    forget_run(RUN);
    wait_retired().await;
}
