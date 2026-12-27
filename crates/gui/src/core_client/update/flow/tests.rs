use super::*;
use crate::core_client::{
    clean_stop::actor_core::OnRequest,
    update::tests::{
        Answer, Rig, TestOps, gui_exits, gui_reports, gui_reports_other, gui_silent, quick,
    },
};
use workbench_protocol::{
    ErrorCode, RetryAdvice, WorkbenchError,
    namespaces::lifecycle::{
        restart::{StopFact, StopRejection},
        update::SchemaUpgrade,
    },
};

fn alive(pid: u32) -> bool {
    rustix::process::Pid::from_raw(i32::try_from(pid).unwrap())
        .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
}

fn has_choices(view: &FlowView) -> bool {
    !view.choices.is_empty()
}

fn labels(view: &FlowView) -> Vec<&str> {
    view.choices.iter().map(|b| b.label.as_str()).collect()
}

fn text(view: &FlowView) -> String {
    view.lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Let the stop be accepted and sealed, as a core that stops cleanly does.
async fn sealed(rig: &Rig) {
    let (conn, request) = rig.stop_request().await;
    rig.accept(conn, &request);
    rig.seal(conn, &request);
}

// Given: a stop the core accepts and seals
// When: the update runs with a new core that answers and a new window that reports
// Then: one core and one window are started, the record is written, and this window closes
#[tokio::test]
async fn a_sealed_stop_starts_one_core_and_one_window_and_this_window_closes() {
    let rig = Rig::new().await;
    let prepared = rig.output("new", &gui_reports(rig.path()));
    let gui = prepared.gui.path.clone();
    let ops = TestOps::new(&rig.launcher, &[Answer::Ready], &[true]);
    let (task, _choices) = rig.run(prepared, ops.clone(), quick());
    let (conn, request) = rig.stop_request().await;
    assert_eq!(
        ops.new_cores(),
        0,
        "nothing starts before the stop is decided"
    );
    rig.accept(conn, &request);
    rig.seal(conn, &request);
    assert_eq!(task.await.unwrap(), End::Done);

    assert_eq!(ops.new_cores(), 1);
    assert_eq!(ops.current_cores(), 0);
    let pid = ops.pid(0);
    assert_eq!(
        *ops.after_clean_stop.lock().unwrap(),
        [true],
        "the new core follows a confirmed clean stop, so the sockets it left are no crash"
    );
    let args = std::fs::read_to_string(rig.path().join("gui-args")).unwrap();
    assert!(args.contains("--update-handoff-fd"), "{args}");
    assert!(args.contains(&format!("--expect-core-pid {pid}")), "{args}");
    assert!(
        args.contains(&format!("--config-dir {}", rig.path().display())),
        "{args}"
    );
    let record = record::read(rig.path()).expect("the update left a record");
    assert_eq!(record.gui, gui);
    assert_eq!(rig.view().steps, [StepState::Done; 3]);
    assert!(
        rig.shared.lock().unwrap().update.close_window,
        "this window is closed by the screen, past its close question"
    );
    assert!(
        !rig.guard_is_free(),
        "the guard is held until this window is gone"
    );
}

// Given: a stop whose connection ends before the core says what happened
// When: no Seal was recorded, or a Seal was recorded but the reply never came
// Then: only the Seal starts the new core
#[tokio::test]
async fn an_accepted_seal_starts_the_new_core_even_when_the_reply_never_came() {
    // The control: accepted, never sealed, the connection ends.
    let rig = Rig::new().await;
    rig.core.state().on_request = OnRequest::Silent;
    let prepared = rig.output("new", &gui_silent(rig.path()));
    let ops = TestOps::new(&rig.launcher, &[], &[true]);
    let (task, choices) = rig.run(prepared, ops.clone(), quick());
    let (conn, request) = rig.stop_request().await;
    rig.accept(conn, &request);
    rig.core.stop_after_flush();
    let view = rig.flow_view(has_choices).await;
    assert!(
        text(&view).contains("seal was not confirmed"),
        "{}",
        text(&view)
    );
    assert_eq!(ops.new_cores(), 0);
    choices.send(Choice::EndUpdate).unwrap();
    assert_eq!(task.await.unwrap(), End::Paused);

    // The same, with the Seal recorded before the connection ends.
    let rig = Rig::new().await;
    rig.core.state().on_request = OnRequest::Silent;
    let prepared = rig.output("new", &gui_silent(rig.path()));
    let ops = TestOps::new(&rig.launcher, &[Answer::NotAnswering], &[true]);
    let (task, choices) = rig.run(prepared, ops.clone(), quick());
    let (conn, request) = rig.stop_request().await;
    rig.accept(conn, &request);
    rig.seal(conn, &request);
    rig.core.stop_after_flush();
    let view = rig.flow_view(has_choices).await;
    assert!(text(&view).contains("not answering"), "{}", text(&view));
    assert_eq!(ops.new_cores(), 1, "started exactly once");
    choices.send(Choice::EndUpdate).unwrap();
    assert_eq!(task.await.unwrap(), End::Paused);
}

// Given: a stop that was refused, or never sent
// When: the update runs
// Then: the guard is released at once, nothing is started and the core keeps running
#[tokio::test]
async fn a_refused_or_unsent_stop_releases_the_guard_and_starts_nothing() {
    type Refusal = Box<dyn Fn(&Rig)>;
    let refusals: [Refusal; 2] = [
        Box::new(|rig| {
            rig.core.state().on_request = OnRequest::Reject(WorkbenchError::new(
                ErrorCode::Internal,
                "the stop owner is busy",
                RetryAdvice::Never,
            ));
        }),
        Box::new(|rig| rig.core.state().on_request = OnRequest::Accept),
    ];
    for (index, refuse) in refusals.iter().enumerate() {
        let rig = Rig::new().await;
        refuse(&rig);
        let prepared = rig.output("new", &gui_silent(rig.path()));
        let ops = TestOps::new(&rig.launcher, &[], &[true]);
        let (task, _choices) = rig.run(prepared, ops.clone(), quick());
        let (conn, request) = rig.stop_request().await;
        if index == 1 {
            rig.notice(
                conn,
                &request,
                StopFact::OwnerRejected {
                    reason: StopRejection::Busy,
                },
            );
        }
        assert_eq!(task.await.unwrap(), End::Resume);
        assert!(rig.guard_is_free());
        assert_eq!(ops.new_cores(), 0);
        let view = rig.view();
        assert!(view.rebuild && !view.busy);
        assert!(text(&view).contains("Stop was refused"), "{}", text(&view));
    }

    let rig = Rig::new().await;
    rig.core.stop_by_ref();
    rig.client.closed().await;
    let prepared = rig.output("new", &gui_silent(rig.path()));
    let ops = TestOps::new(&rig.launcher, &[], &[true]);
    let (task, _choices) = rig.run(prepared, ops.clone(), quick());
    assert_eq!(task.await.unwrap(), End::Resume);
    assert!(rig.guard_is_free());
    assert!(
        text(&rig.view()).contains("Stop was not sent"),
        "{}",
        text(&rig.view())
    );
}

// Given: a core that was told to stop and has not exited
// When: the wait runs out, and the person waits again
// Then: nothing is started meanwhile, and the next wait goes on to the new core
#[tokio::test]
async fn a_core_that_does_not_exit_is_waited_for_again() {
    let rig = Rig::new().await;
    let prepared = rig.output("new", &gui_silent(rig.path()));
    let ops = TestOps::new(&rig.launcher, &[Answer::NotAnswering], &[false, true]);
    let (task, choices) = rig.run(prepared, ops.clone(), quick());
    sealed(&rig).await;
    let view = rig.flow_view(has_choices).await;
    assert_eq!(labels(&view), ["Wait 90 s more", "End update"]);
    assert!(view.hold_until.is_some());
    assert_eq!(ops.new_cores(), 0);
    choices.send(Choice::WaitMore).unwrap();
    rig.flow_view(|v| text(v).contains("not answering")).await;
    assert_eq!(ops.new_cores(), 1);
    choices.send(Choice::EndUpdate).unwrap();
    assert_eq!(task.await.unwrap(), End::Paused);
}

// Given: a core that exited but whose Seal was not confirmed
// When: the person starts the current build
// Then: the current build is the one started, once, and this window connects to it
#[tokio::test]
async fn the_current_build_is_started_when_the_seal_is_missing() {
    let rig = Rig::new().await;
    rig.core.state().on_request = OnRequest::DropConnection;
    let prepared = rig.output("new", &gui_silent(rig.path()));
    let ops = TestOps::new(&rig.launcher, &[Answer::Ready], &[true]);
    let (task, choices) = rig.run(prepared, ops.clone(), quick());
    let view = rig.flow_view(has_choices).await;
    assert_eq!(labels(&view), ["Start current build", "End update"]);
    assert!(view.primary);
    assert_eq!(ops.new_cores(), 0);
    choices.send(Choice::StartCurrent).unwrap();
    assert_eq!(task.await.unwrap(), End::Connect);
    assert_eq!(ops.current_cores(), 1);
    assert_eq!(
        *ops.after_clean_stop.lock().unwrap(),
        [false],
        "a death nobody confirmed is still counted"
    );
    assert_eq!(ops.new_cores(), 0);
    assert!(
        !rig.slot().holds_guard(),
        "the guard is let go once the core answered"
    );
}

// Given: a new core that exits before it answers, and a current build that does too
// When: the person starts the current build, then retries the new one
// Then: each failure is told with its exit code (and the database note), and the retry
// starts the prepared core again
#[tokio::test]
async fn a_core_that_exits_before_it_answers_is_told_and_can_be_tried_again() {
    let rig = Rig::new().await;
    let mut prepared = rig.output("new", &gui_reports(rig.path()));
    prepared.schema_upgrade = Some(SchemaUpgrade { from: 1, to: 2 });
    let ops = TestOps::new(
        &rig.launcher,
        &[Answer::Exit(101), Answer::Exit(1), Answer::Ready],
        &[true],
    );
    let (task, choices) = rig.run(prepared, ops.clone(), quick());
    sealed(&rig).await;
    let view = rig.flow_view(has_choices).await;
    assert!(
        text(&view).contains("New core failed to start (exit 101)."),
        "{}",
        text(&view)
    );
    assert_eq!(
        labels(&view),
        ["Start current build", "Retry", "End update"]
    );
    choices.send(Choice::StartCurrent).unwrap();
    let view = rig
        .flow_view(|v| has_choices(v) && text(v).contains("Current build"))
        .await;
    assert!(text(&view).contains("New core failed to start (exit 101)."));
    assert!(text(&view).contains("Current build failed to start (exit 1)."));
    assert_eq!(
        view.lines.last().unwrap().sub.as_deref(),
        Some("The new build may have upgraded the database.")
    );
    assert_eq!(ops.current_cores(), 1);
    choices.send(Choice::Retry).unwrap();
    assert_eq!(task.await.unwrap(), End::Done);
    assert_eq!(
        ops.new_cores(),
        2,
        "the retry starts the prepared core again"
    );
}

// Given: failures that hold the guard
// When: the person does not act and the hold runs out
// Then: the guard is released, a core that has not answered is ended first, and nothing starts
#[tokio::test]
async fn a_hold_that_runs_out_releases_the_guard_and_starts_nothing() {
    // The core stopped but its Seal is not confirmed.
    let rig = Rig::new().await;
    rig.core.state().on_request = OnRequest::DropConnection;
    let mut prepared = rig.output("new", &gui_silent(rig.path()));
    prepared.hold = Duration::from_millis(100);
    let ops = TestOps::new(&rig.launcher, &[], &[true]);
    let (task, _choices) = rig.run(prepared, ops.clone(), quick());
    assert_eq!(task.await.unwrap(), End::Paused);
    assert!(rig.guard_is_free());
    assert_eq!(ops.new_cores() + ops.current_cores(), 0);
    let view = rig.view();
    assert!(view.reconnect && view.choices.is_empty());
    assert!(text(&view).contains("allowed again"));

    // The new core is alive and does not answer: it is ended before the guard is let go.
    let rig = Rig::new().await;
    let mut prepared = rig.output("new", &gui_silent(rig.path()));
    prepared.hold = Duration::from_millis(100);
    let ops = TestOps::new(&rig.launcher, &[Answer::NotAnswering], &[true]);
    let (task, _choices) = rig.run(prepared, ops.clone(), quick());
    sealed(&rig).await;
    assert_eq!(task.await.unwrap(), End::Paused);
    let pid = ops.pid(0);
    assert!(!alive(pid), "the core that did not answer was ended");
    assert!(rig.guard_is_free());
    assert_eq!(ops.new_cores(), 1);
}

// Given: a new core that answered and a new window that does not report
// When: the window exits, reports another core, or says nothing
// Then: this window stays, the guard is kept, the core is not restarted, and a retry
// starts one more window
#[tokio::test]
async fn a_window_that_does_not_report_is_a_window_failure_and_the_core_stays() {
    for (name, wanted) in [
        ("exits", "exited before it was ready"),
        ("other", "different core"),
        ("silent", "was not ready within"),
    ] {
        let rig = Rig::new().await;
        let body = match name {
            "exits" => gui_exits(rig.path(), 1),
            "other" => gui_reports_other(rig.path()),
            _ => gui_silent(rig.path()),
        };
        let prepared = rig.output("new", &body);
        let ops = TestOps::new(&rig.launcher, &[Answer::Ready], &[true]);
        let mut timing = quick();
        if name == "silent" {
            timing.report = Duration::from_millis(300);
        }
        let (task, choices) = rig.run(prepared, ops.clone(), timing);
        sealed(&rig).await;
        let view = rig.flow_view(has_choices).await;
        assert!(text(&view).contains(wanted), "{name}: {}", text(&view));
        assert_eq!(labels(&view), ["Retry", "End update"]);
        assert_eq!(
            view.steps,
            [StepState::Done, StepState::Done, StepState::Failed]
        );
        assert!(!rig.guard_is_free(), "{name}: the guard is kept");
        let pid = ops.pid(0);
        assert!(alive(pid), "{name}: the new core keeps running");
        assert_eq!(ops.new_cores(), 1);
        assert_eq!(rig.slot().spawns().1, 1, "{name}");
        // A retry starts exactly one more window and never another core.
        choices.send(Choice::Retry).unwrap();
        {
            let slot = rig.slot();
            rig.until(|_| slot.spawns().1 == 2).await;
        }
        rig.flow_view(has_choices).await;
        assert_eq!(rig.slot().spawns().1, 2, "{name}");
        assert_eq!(ops.new_cores(), 1, "{name}");
        choices.send(Choice::EndUpdate).unwrap();
        assert_eq!(task.await.unwrap(), End::Paused);
        assert!(!rig.slot().holds_guard());
    }
}

// Given: a new core that answered and files that changed after the build was inspected
// When: the new window's file changed, or the core's
// Then: a changed window is a window failure (the core stays, a retry never restarts it); a
// changed core is a core failure and nothing is started
#[tokio::test]
async fn files_that_changed_after_prepare_are_not_started() {
    let rig = Rig::new().await;
    let prepared = rig.output("new", &gui_silent(rig.path()));
    std::fs::write(&prepared.gui.path, "#!/bin/sh\nexit 0\n").unwrap();
    let ops = TestOps::new(&rig.launcher, &[Answer::Ready], &[true]);
    let (task, choices) = rig.run(prepared, ops.clone(), quick());
    sealed(&rig).await;
    let view = rig.flow_view(has_choices).await;
    assert!(
        text(&view).contains("The new window cannot be started"),
        "{}",
        text(&view)
    );
    assert_eq!(view.steps[2], StepState::Failed);
    assert_eq!(rig.slot().spawns().1, 0);
    choices.send(Choice::Retry).unwrap();
    rig.flow_view(has_choices).await;
    assert_eq!(
        ops.new_cores(),
        1,
        "a retry of the window never restarts the core"
    );
    choices.send(Choice::EndUpdate).unwrap();
    assert_eq!(task.await.unwrap(), End::Paused);

    let rig = Rig::new().await;
    let prepared = rig.output("new", &gui_silent(rig.path()));
    std::fs::write(&prepared.core.path, "#!/bin/sh\nexit 0\n").unwrap();
    let ops = TestOps::new(&rig.launcher, &[], &[true]);
    let (task, choices) = rig.run(prepared, ops.clone(), quick());
    sealed(&rig).await;
    let view = rig.flow_view(has_choices).await;
    assert!(text(&view).contains("cannot be started"), "{}", text(&view));
    assert_eq!(ops.new_cores(), 0);
    assert!(!rig.guard_is_free());
    choices.send(Choice::EndUpdate).unwrap();
    assert_eq!(task.await.unwrap(), End::Paused);
}

// Given: a new window that is waited for
// When: the new core is gone
// Then: the update is a core failure, the new window is ended, and a retry starts a core
#[tokio::test]
async fn a_new_core_that_is_gone_while_its_window_is_awaited_is_a_core_failure() {
    let rig = Rig::new().await;
    let prepared = rig.output("new", &gui_silent(rig.path()));
    let ops = TestOps::new(
        &rig.launcher,
        &[Answer::Ready, Answer::NotAnswering],
        &[true],
    );
    let (task, choices) = rig.run(prepared, ops.clone(), quick());
    sealed(&rig).await;
    {
        let slot = rig.slot();
        rig.until(|_| slot.spawns().1 == 1).await;
    }
    rig.children.signal_cores(rustix::process::Signal::KILL);
    let view = rig.flow_view(has_choices).await;
    assert!(text(&view).contains("New core exited"), "{}", text(&view));
    assert_eq!(view.steps[1], StepState::Failed);
    choices.send(Choice::Retry).unwrap();
    rig.flow_view(|v| text(v).contains("not answering")).await;
    assert_eq!(
        ops.new_cores(),
        2,
        "a new core, not a window for the dead one"
    );
    assert_eq!(rig.slot().spawns().1, 1);
    choices.send(Choice::EndUpdate).unwrap();
    assert_eq!(task.await.unwrap(), End::Paused);
    // Only the first core follows the stop whose Seal was confirmed; the retry finds what a core of
    // this update left, and counts it as usual.
    assert_eq!(*ops.after_clean_stop.lock().unwrap(), [true, false]);
    // Both cores, the dead one and the one the retry started, are the update's to end.
    assert_eq!(rig.children.cores(), 2);
    rig.children.end(rustix::process::Signal::KILL);
    assert!(rig.children.core_exited(0) && rig.children.core_exited(1));
}

// Given: a report that arrives right before one of the new processes ends
// When: the new window ended, or the new core did
// Then: neither is a success: a window failure, or a core failure that ends the window
#[tokio::test]
async fn a_report_is_not_a_success_when_a_new_process_is_already_gone() {
    let rig = Rig::new().await;
    let prepared = rig.output("new", &gui_silent(rig.path()));
    let ops = TestOps::new(&rig.launcher, &[], &[true]);
    let (mut flow, _choices) = rig.flow(prepared, ops, quick());
    let binary = CoreBinary::explicit(&flow.prepared.core.path).unwrap();
    let (ops, env) = (flow.ops.clone(), flow.env.clone());
    flow.successor = Some(
        flow.slot
            .spawn_core(|g| ops.spawn_core(g, &binary, &env, true))
            .unwrap(),
    );
    flow.core_ready = true;

    let exited = GuiChild::new(std::process::Command::new("true").spawn().unwrap());
    while exited.alive() {
        tokio::task::yield_now().await;
    }
    assert!(matches!(
        flow.confirm(&exited).await,
        Next::Stage(Stage::Held(Failure::WindowFailed(_)))
    ));
    assert!(record::read(rig.path()).is_none());

    let silent = std::process::Command::new("sleep")
        .arg("3600")
        .spawn()
        .unwrap();
    let silent_pid = silent.id();
    let window = GuiChild::new(silent);
    flow.gui = Some(window.clone());
    flow.successor.as_ref().unwrap().handle().kill_now();
    while flow.successor_alive() {
        tokio::task::yield_now().await;
    }
    assert!(matches!(
        flow.confirm(&window).await,
        Next::Stage(Stage::Held(Failure::CoreFailed { .. }))
    ));
    assert!(!alive(silent_pid), "the new window was ended");
    assert!(record::read(rig.path()).is_none());
}

// Given: an out-link the update owns
// When: the update ends without success, or succeeds
// Then: the link is removed in the first case and kept (and recorded) in the second
#[tokio::test]
async fn the_link_of_an_update_that_did_not_succeed_is_removed_and_a_success_keeps_it() {
    let rig = Rig::new().await;
    let links = record::links_dir(rig.path());
    std::fs::create_dir_all(&links).unwrap();
    let target = rig.path().join("somewhere");
    std::fs::create_dir(&target).unwrap();
    let link = links.join("t-1");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    rig.core.state().on_request = OnRequest::DropConnection;
    let mut prepared = rig.output("new", &gui_silent(rig.path()));
    prepared.link = Some(link.clone());
    prepared.hold = Duration::from_millis(50);
    let ops = TestOps::new(&rig.launcher, &[], &[true]);
    let (task, _choices) = rig.run(prepared, ops.clone(), quick());
    assert_eq!(task.await.unwrap(), End::Paused);
    assert!(
        std::fs::symlink_metadata(&link).is_err(),
        "an update that ended removes its link"
    );

    let rig = Rig::new().await;
    let links = record::links_dir(rig.path());
    std::fs::create_dir_all(&links).unwrap();
    let link = links.join("t-2");
    std::os::unix::fs::symlink(rig.path(), &link).unwrap();
    let mut prepared = rig.output("new", &gui_reports(rig.path()));
    prepared.link = Some(link.clone());
    let ops = TestOps::new(&rig.launcher, &[Answer::Ready], &[true]);
    let (task, _choices) = rig.run(prepared, ops.clone(), quick());
    sealed(&rig).await;
    assert_eq!(task.await.unwrap(), End::Done);
    assert!(
        std::fs::symlink_metadata(&link).is_ok(),
        "a success keeps its link"
    );
    assert_eq!(record::read(rig.path()).unwrap().link, Some(link));
}

// Given: a core that is not the one that was started answers on the socket
// When: the new core is waited for
// Then: it is a core failure and the core that did not answer is ended
#[tokio::test]
async fn another_core_answering_is_a_core_failure() {
    let rig = Rig::new().await;
    let prepared = rig.output("new", &gui_silent(rig.path()));
    let ops = TestOps::new(&rig.launcher, &[Answer::OtherCore], &[true]);
    let (task, choices) = rig.run(prepared, ops.clone(), quick());
    sealed(&rig).await;
    let view = rig.flow_view(has_choices).await;
    assert!(
        text(&view).contains("Another core answered"),
        "{}",
        text(&view)
    );
    assert!(!alive(ops.pid(0)));
    assert_eq!(rig.slot().spawns(), (1, 0));
    choices.send(Choice::EndUpdate).unwrap();
    assert_eq!(task.await.unwrap(), End::Paused);
}

// Given: the failures that hold the guard and are not about a new core that does not answer
// When: the person does not act and the hold runs out
// Then: the guard is released and nothing more is started; a new core that is up is not touched
#[tokio::test]
async fn the_other_failures_that_hold_the_guard_let_go_when_the_hold_runs_out() {
    // The old core does not exit.
    let rig = Rig::new().await;
    let mut prepared = rig.output("new", &gui_silent(rig.path()));
    prepared.hold = Duration::from_millis(100);
    let ops = TestOps::new(&rig.launcher, &[], &[false]);
    let (task, _choices) = rig.run(prepared, ops.clone(), quick());
    sealed(&rig).await;
    assert_eq!(task.await.unwrap(), End::Paused);
    assert!(rig.guard_is_free());
    assert_eq!(ops.new_cores() + ops.current_cores(), 0);

    // The new core exits before it answers.
    let rig = Rig::new().await;
    let mut prepared = rig.output("new", &gui_silent(rig.path()));
    prepared.hold = Duration::from_millis(100);
    let ops = TestOps::new(&rig.launcher, &[Answer::Exit(1)], &[true]);
    let (task, _choices) = rig.run(prepared, ops.clone(), quick());
    sealed(&rig).await;
    assert_eq!(task.await.unwrap(), End::Paused);
    assert!(rig.guard_is_free());
    assert_eq!(ops.new_cores(), 1);

    // The new core is up and its window failed: the core is left running.
    let rig = Rig::new().await;
    let mut prepared = rig.output("new", &gui_exits(rig.path(), 1));
    prepared.hold = Duration::from_millis(100);
    let ops = TestOps::new(&rig.launcher, &[Answer::Ready], &[true]);
    let (task, _choices) = rig.run(prepared, ops.clone(), quick());
    sealed(&rig).await;
    assert_eq!(task.await.unwrap(), End::Paused);
    // The lock is not free to test for: the core that is up inherited it, as a real one does until
    // it has closed its copy.
    let core = ops.pid(0);
    assert!(
        alive(core),
        "the core that answered is not this window's to end"
    );
}

// Given: a core whose stop left no confirmed Seal, and a current build that then fails to start
// When: the person asks to retry the new build anyway
// Then: it is not offered, and not started: a failed start of the current build is no Seal
#[tokio::test]
async fn the_new_build_is_never_started_without_a_confirmed_seal() {
    let rig = Rig::new().await;
    rig.core.state().on_request = OnRequest::DropConnection;
    let prepared = rig.output("new", &gui_reports(rig.path()));
    let ops = TestOps::new(&rig.launcher, &[Answer::Exit(1)], &[true]);
    let (task, choices) = rig.run(prepared, ops.clone(), quick());
    rig.flow_view(has_choices).await;
    choices.send(Choice::StartCurrent).unwrap();
    let view = rig
        .flow_view(|v| text(v).contains("Current build failed to start"))
        .await;
    assert_eq!(labels(&view), ["Start current build", "End update"]);
    // Choices are taken in order: once the update has ended, the retry was answered.
    choices.send(Choice::Retry).unwrap();
    choices.send(Choice::EndUpdate).unwrap();
    assert_eq!(task.await.unwrap(), End::Paused);
    assert_eq!((ops.new_cores(), ops.current_cores()), (0, 1));
}
