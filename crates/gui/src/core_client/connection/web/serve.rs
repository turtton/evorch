//! The browser's connection loop (plan v3 §2.2): one actor that owns the health check, the
//! event source, the snapshot read and the pauses between attempts.
//!
//! # States
//!
//! An attempt is: health, then the subscription, then the snapshot, then receiving events.
//! Between attempts the actor waits (a backoff after a loss, the re-read pace after the stream
//! ended). At most one attempt and one event source exist at any time, because this loop is the
//! only code that starts either and it starts the next only after the last was dropped.
//! `visibilitychange` and `online` reach it as [`Wake`] messages and cut a wait short; in any
//! other state they are not read at all.
//!
//! # Every stream starts with a health check
//!
//! Whatever ended a stream (the core's `ResyncRequired`, its `SubscriptionClosed` or
//! `CoreShuttingDown`, a failed snapshot page, a buffer that overflowed, the browser's own
//! `error`), the next stream is opened only after `/api/v1/health` has been read again and its
//! hello checked: the core on the other end may not be the one that ended the stream. The hello
//! of an attempt makes the link of the attempt and of nothing else. A core that speaks another
//! protocol version than this page gets the health check and nothing more; what the person does
//! meanwhile is refused with the input kept, and the page says to reload. A core that is not the
//! one the page first met (another build, identity or epoch) is served, and the page says so.
//!
//! # Re-reading and reconnecting
//!
//! When the stream ended with `ResyncRequired`, or a snapshot could not be completed, the cut on
//! screen stays as it was until the new one is installed, and the next attempt waits the re-read
//! pace (immediate once, then 200 ms doubling to 5 s). Any other end is a loss: the screen is
//! disconnected and the next attempt waits the backoff. The browser's `EventSource` never
//! reconnects by itself (a source is closed the moment it fails or ends), never carries `after`
//! or `Last-Event-ID`, and is never reopened for the same snapshot.

use super::super::*;
use super::{
    HealthFailure,
    link::{HttpLink, WebCore},
    sends,
    store::KvStore,
    transport::HttpTransport,
};
use crate::core_client::ReloadNotice;
use std::collections::VecDeque;
use workbench_protocol::handshake::{ProtocolVersion, ServerHello};
use workbench_protocol::namespaces::{WorkspaceQuery, diagnostics::DiagnosticsEvent};

/// What the page tells the actor: it became visible, or the network came back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    Visible,
    Online,
}

/// The pause after a loss grows from this to [`BACKOFF_MAX`].
const BACKOFF_BASE: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A session that lasted this long was a working one: the backoff starts over after it.
const STABLE_AFTER: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Backoff {
    losses: u32,
}

impl Backoff {
    fn next(&mut self) -> Duration {
        let delay = BACKOFF_BASE
            .saturating_mul(1u32.checked_shl(self.losses).unwrap_or(u32::MAX))
            .min(BACKOFF_MAX);
        self.losses = self.losses.saturating_add(1);
        delay
    }

    fn reset(&mut self) {
        self.losses = 0;
    }
}

enum Waited {
    /// The pause is over, or the page asked to cut it short.
    Done,
    Stop,
}

/// Wait out a pause. The page's wake-ups and a Reconnect cut it short; what the person does
/// meanwhile is refused with the input kept.
async fn wait(
    delay: Duration,
    actions: &mut mpsc::Receiver<Action>,
    wake: &mut mpsc::UnboundedReceiver<Wake>,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
) -> Waited {
    let pause = crate::rt::sleep(delay);
    tokio::pin!(pause);
    let mut wake_open = true;
    loop {
        tokio::select! {
            () = &mut pause => return Waited::Done,
            woken = wake.recv(), if wake_open => match woken {
                Some(_) => return Waited::Done,
                None => wake_open = false,
            },
            action = actions.recv() => match action {
                None | Some(Action::Shutdown) => return Waited::Stop,
                Some(Action::Reconnect) => return Waited::Done,
                Some(action) => refuse_while_disconnected(shared, ctx, action),
            },
        }
    }
}

/// Whether the core now is not the one the page first met: another build, another identity or
/// another epoch.
pub fn core_changed(first: &ServerHello, now: &ServerHello) -> bool {
    first.server_build != now.server_build
        || first.core != now.core
        || first.instance_epoch != now.instance_epoch
}

/// How a session that was running ended.
enum Ended {
    /// Read the session again: the cut on screen stays until the new one is installed.
    Reread(Duration),
    /// The core or the connection is gone.
    Lost { reason: String, reconnect: bool },
}

/// Run the connection of a browser tab until its action channel closes or a Shutdown arrives.
pub async fn serve<T: HttpTransport, S: KvStore>(
    core: WebCore<T, S>,
    mut actions: mpsc::Receiver<Action>,
    mut wake: mpsc::UnboundedReceiver<Wake>,
    shared: Arc<Mutex<Shared>>,
    ctx: egui::Context,
) {
    let _clock = SyncClock(shared.clone());
    update(&shared, &ctx, |s| s.web_outbox.activate());
    let mut uncertain = Vec::<(RequestId, Pending)>::new();
    let mut held = Vec::<HeldReply>::new();
    let mut first_hello: Option<ServerHello> = None;
    let mut recovered = false;
    let mut backoff = Backoff::default();
    let mut resyncs = reread::Episode::default();
    let mut pause = Duration::ZERO;
    loop {
        // What the page said while no wait was running (during an attempt, or while receiving)
        // is not an attempt's reason.
        while wake.try_recv().is_ok() {}
        if !pause.is_zero()
            && let Waited::Stop = wait(
                std::mem::take(&mut pause),
                &mut actions,
                &mut wake,
                &shared,
                &ctx,
            )
            .await
        {
            return;
        }
        pause = Duration::ZERO;

        update(&shared, &ctx, |s| {
            if !s.syncing() && !s.connected {
                s.status = CONNECTING.into();
                s.launch.connecting();
            }
        });
        let health = match await_probe(core.health(), &mut actions, &shared, &ctx).await {
            Probed::Done(health) => health,
            Probed::Reconnect => continue,
            Probed::Stop => return,
        };
        let core_protocol = match &health {
            Ok(hello) => hello.protocol_version.0,
            Err(HealthFailure::Incompatible(core)) => *core,
            Err(_) => ProtocolVersion::CURRENT.0,
        };
        if core_protocol != ProtocolVersion::CURRENT.0 {
            // Nothing but the health check is sent to this core, and what the person did is
            // refused with the input kept (the pause below refuses it).
            tracing::warn!(
                stage = "health",
                core_protocol,
                page_protocol = ProtocolVersion::CURRENT.0,
                "the core speaks another protocol version than this page"
            );
            update(&shared, &ctx, |s| {
                s.disconnect();
                s.reload_notice = Some(ReloadNotice::Incompatible {
                    core: core_protocol,
                    page: ProtocolVersion::CURRENT.0,
                });
                s.status = "This page does not match the core. Reload the page.".into();
                s.status_detail = None;
                s.launch.failed();
            });
            resyncs.reset();
            pause = backoff.next();
            continue;
        }
        let hello = match health {
            Ok(hello) => hello,
            Err(failure) => {
                tracing::warn!(stage = "health", %failure, "could not reach the core");
                update(&shared, &ctx, |s| {
                    s.disconnect();
                    s.status = "Could not reach the core. Retrying…".into();
                    s.status_detail = Some(failure.to_string());
                    s.launch.failed();
                });
                resyncs.reset();
                pause = backoff.next();
                continue;
            }
        };
        let changed = first_hello
            .as_ref()
            .is_some_and(|first| core_changed(first, &hello));
        first_hello.get_or_insert_with(|| hello.clone());
        update(&shared, &ctx, |s| {
            s.reload_notice = changed.then_some(ReloadNotice::CoreChanged);
        });

        let link = core.link(hello);
        if !std::mem::replace(&mut recovered, true) {
            sends::recover_outbox(&link, &shared, &ctx).await;
        }
        reconcile_uncertain(&link, &shared, &ctx, &mut uncertain, &mut held).await;
        match session(
            &link,
            &shared,
            &ctx,
            &mut actions,
            &mut uncertain,
            &mut held,
            &mut resyncs,
        )
        .await
        {
            Session::Stop => return,
            Session::Ended(ended, lasted) => match ended {
                Ended::Reread(pace) => pause = pace,
                Ended::Lost { reason, reconnect } => {
                    update(&shared, &ctx, |s| {
                        s.disconnect();
                        s.status = reason.clone();
                        s.launch.failed();
                    });
                    resyncs.reset();
                    if lasted >= STABLE_AFTER {
                        backoff.reset();
                    }
                    // Work queued for the lost session must not leak into the next one.
                    while let Ok(action) = actions.try_recv() {
                        match action {
                            Action::Shutdown => return,
                            Action::Reconnect => {}
                            action => refuse_while_disconnected(&shared, &ctx, action),
                        }
                    }
                    if actions.is_closed() {
                        return;
                    }
                    pause = if reconnect {
                        Duration::ZERO
                    } else {
                        backoff.next()
                    };
                }
            },
        }
    }
}

enum Session {
    Stop,
    Ended(Ended, Duration),
}

/// One session on a link: open it (subscribe and read the snapshot), install it and take events
/// and actions until it ends.
async fn session<T: HttpTransport, S: KvStore>(
    link: &HttpLink<T, S>,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    actions: &mut mpsc::Receiver<Action>,
    uncertain: &mut Vec<(RequestId, Pending)>,
    held: &mut Vec<HeldReply>,
    resyncs: &mut reread::Episode,
) -> Session {
    let lost = |reason: &str| {
        Session::Ended(
            Ended::Lost {
                reason: reason.to_owned(),
                reconnect: false,
            },
            Duration::ZERO,
        )
    };
    let progress = reread::Progress::default();
    update(shared, ctx, |s| {
        s.launch.reading_state();
    });
    // Whatever the window does while a cut is read is made on a screen that is not the new cut
    // (the old one, still shown, or none): it is refused with the input kept, and what is still
    // queued when the new cut is installed is refused before it is. A reconnect is not an
    // exception: only a link that has a cut of its own may send.
    let opened = match open_refusing(link, &progress, true, actions, shared, ctx).await {
        Opening::Done(opened) => *opened,
        Opening::Reconnect => {
            resyncs.left(&progress);
            return Session::Ended(
                Ended::Lost {
                    reason: "Reconnecting…".into(),
                    reconnect: true,
                },
                Duration::ZERO,
            );
        }
        Opening::Stop => {
            resyncs.left(&progress);
            return Session::Stop;
        }
    };
    let Opened {
        mut stream,
        capabilities,
        mut cache,
        delivered,
    } = match opened {
        Ok(opened) => opened,
        Err(OpenFailed::Resync(cause)) => {
            return read_again(
                resyncs,
                reread::During::Snapshot,
                cause,
                &progress,
                shared,
                ctx,
            );
        }
        Err(OpenFailed::Ended(events)) => {
            let last = events.last().map(|event| event.event.clone());
            if let Some(UiEvent::Projection(ProjectionEvent::ResyncRequired { reason })) = last {
                return read_again(
                    resyncs,
                    reread::During::Snapshot,
                    Cause::Core(reason),
                    &progress,
                    shared,
                    ctx,
                );
            }
            // The core's goodbye: it is shown, and the next stream waits for the core that
            // comes after it (the health check tells whose it is).
            resyncs.failed(&progress);
            update(shared, ctx, |s| {
                catch_up::apply_events(s, events);
            });
            return lost("The core ended the session. Reconnecting…");
        }
        Err(OpenFailed::Subscribe(error) | OpenFailed::Snapshot(error)) => {
            tracing::warn!(stage = "snapshot", %error, "could not rebuild the core session");
            resyncs.failed(&progress);
            update(shared, ctx, |s| s.status_detail = Some(error));
            return lost("Could not read core state. Retrying…");
        }
    };
    cache.legacy_questions = Some(read_legacy_questions(link).await);
    let late = install(
        shared,
        ctx,
        actions,
        true,
        std::mem::take(held),
        (cache, capabilities, delivered),
    );
    resyncs.installed(web_time::Instant::now(), &progress);
    match late {
        Some(Action::Shutdown) => return Session::Stop,
        Some(_) => {
            return Session::Ended(
                Ended::Lost {
                    reason: "Reconnecting…".into(),
                    reconnect: true,
                },
                Duration::ZERO,
            );
        }
        None => {}
    }
    let held_queries = std::mem::take(
        &mut shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .held_queries,
    );
    for action in held_queries {
        send_feature(link, shared, ctx, uncertain, action).await;
    }
    let started = web_time::Instant::now();
    let mut orderly = false;
    let mut pending = VecDeque::new();
    let mut overtakes = 0;
    let ended = loop {
        let upload = if stream.end().is_none() {
            next_upload(shared, uncertain)
        } else {
            None
        };
        tokio::select! {
            biased;
            event = stream.next() => {
                let Some(event) = event else {
                    break Ended::Lost {
                        reason: "The connection to the core was lost. Reconnecting…".into(),
                        reconnect: false,
                    };
                };
                let applied = apply_live_event(shared, ctx, event, orderly);
                orderly = applied.orderly;
                match applied.end {
                    Some(catch_up::End::Resync { ending, epoch, reason }) => {
                        tracing::info!(stage = "session", ended_by = %ending, ended_epoch = epoch, "the core ended the subscription; reading the session again");
                        break Ended::Reread(resyncs.session_ended(web_time::Instant::now(), Cause::Core(reason)));
                    }
                    Some(catch_up::End::Stopped { ending, .. }) => {
                        if let Some((ending, epoch)) = ending {
                            tracing::info!(stage = "session", ended_by = %ending, ended_epoch = epoch, "the core ended the subscription");
                        }
                        break Ended::Lost {
                            reason: if orderly {
                                "The core is stopping or restarting. Reconnecting…".into()
                            } else {
                                "The connection to the core was lost. Reconnecting…".into()
                            },
                            reconnect: false,
                        };
                    }
                    None => {}
                }
                for thread in applied.reminders {
                    history::refresh_for_reminder(link, shared, ctx, thread).await;
                }
                for thread in applied.invalidated {
                    history::refresh_for_renumbering(link, shared, ctx, thread).await;
                }
            }
            action = next_live_action(actions, &mut pending, &mut overtakes) => {
                let Some(action) = action else { return Session::Stop };
                Shared::web_action_dequeued(shared, ctx);
                match action {
                    Action::Shutdown => return Session::Stop,
                    Action::Reconnect => break Ended::Lost {
                        reason: "Reconnecting…".into(),
                        reconnect: true,
                    },
                    Action::Web(WebAction::Resend(request)) => {
                        sends::resend(link, shared, ctx, uncertain, request).await;
                    }
                    action => match dispatch_live_action(link, &stream, shared, ctx, uncertain, action).await {
                        Dispatched::Done => {}
                        Dispatched::StopTargetChanged => {
                            let pace = resyncs.session_ended(web_time::Instant::now(), Cause::StopTargetChanged);
                            update(shared, ctx, |s| s.begin_resync(web_time::Instant::now()));
                            break Ended::Reread(pace);
                        }
                        Dispatched::Forward(action) => forward(link, shared, ctx, *action).await,
                    },
                }
            }
            () = std::future::ready(()), if upload.is_some() => {
                if stream.end().is_none() {
                    let (command, pending) = upload.expect("upload branch enabled");
                    send_command(link, shared, ctx, uncertain, command, pending).await;
                }
            }
        }
    };
    // Priority lookahead removed these actions from the channel, not from
    // the current cut. Handle them as unsent, as with actions left at install.
    let mut reconnect = false;
    let mut shutdown = false;
    if !pending.is_empty() {
        update(shared, ctx, |s| {
            for action in pending {
                match action {
                    Action::Shutdown => shutdown = true,
                    Action::Reconnect => reconnect = true,
                    action => refuse_in(s, action),
                }
            }
        });
    }
    if shutdown {
        return Session::Stop;
    }
    // What the stream already held when it ended (the goodbye of the core) is applied.
    if matches!(ended, Ended::Lost { .. }) {
        while let Ok(Some(event)) = crate::rt::timeout(Duration::ZERO, stream.next()).await {
            update(shared, ctx, |s| {
                catch_up::apply_events(s, vec![event]);
            });
        }
    }
    drop(stream);
    let ended = if reconnect {
        Ended::Lost {
            reason: "Reconnecting…".into(),
            reconnect: true,
        }
    } else {
        ended
    };
    Session::Ended(ended, started.elapsed())
}

fn is_thread_detail(action: &Action) -> bool {
    matches!(
        action,
        Action::Feature(FeatureAction {
            request: FeatureRequest::Query(Query::Workspace(WorkspaceQuery::GetThreadDetail(_))),
            ..
        })
    )
}

const DETAIL_OVERTAKE_LIMIT: usize = 8;

async fn next_live_action(
    actions: &mut mpsc::Receiver<Action>,
    pending: &mut VecDeque<Action>,
    overtakes: &mut usize,
) -> Option<Action> {
    if pending.is_empty() {
        pending.push_back(actions.recv().await?);
    }
    if pending.front().is_some_and(is_thread_detail) && *overtakes < DETAIL_OVERTAKE_LIMIT {
        // Inspect at most the receiver's capacity in total; don't keep filling a
        // second queue while history is busy or cross a session-control barrier.
        for _ in pending.len()..actions.max_capacity() {
            if let Ok(action) = actions.try_recv() {
                pending.push_back(action);
            } else {
                break;
            }
        }
        let foreground = pending
            .iter()
            .take_while(|action| !matches!(action, Action::Shutdown | Action::Reconnect))
            .any(|action| matches!(action, Action::History(..) | Action::Receipts(_)));
        if foreground
            && let Some(index) = pending.iter().position(|action| !is_thread_detail(action))
        {
            *overtakes += 1;
            return pending.remove(index);
        }
    }
    *overtakes = 0;
    pending.pop_front()
}

#[cfg(test)]
#[tokio::test]
async fn queued_history_and_receipts_pass_details_without_passing_a_reconnect() {
    use workbench_protocol::commands::ThreadTarget;

    let (tx, mut rx) = mpsc::channel(8);
    let thread = ThreadId::new("thread").unwrap();
    let detail = |tag| {
        Action::Feature(FeatureAction {
            tag,
            feature: FeatureId::Workspace,
            request: FeatureRequest::Query(Query::Workspace(WorkspaceQuery::GetThreadDetail(
                ThreadTarget {
                    thread: thread.clone(),
                },
            ))),
        })
    };
    for action in [
        detail(1),
        Action::History(thread.clone(), None, false),
        detail(2),
        Action::Receipts(thread.clone()),
        Action::Reconnect,
        Action::History(thread, None, true),
    ] {
        tx.try_send(action).unwrap();
    }
    let mut pending = VecDeque::new();
    let mut overtakes = 0;
    assert!(matches!(
        next_live_action(&mut rx, &mut pending, &mut overtakes).await,
        Some(Action::History(_, None, false))
    ));
    assert!(matches!(
        next_live_action(&mut rx, &mut pending, &mut overtakes).await,
        Some(Action::Receipts(_))
    ));
    for tag in [1, 2] {
        assert!(
            matches!(next_live_action(&mut rx, &mut pending, &mut overtakes).await, Some(Action::Feature(read)) if read.tag == tag)
        );
    }
    assert!(matches!(
        next_live_action(&mut rx, &mut pending, &mut overtakes).await,
        Some(Action::Reconnect)
    ));
    assert!(matches!(
        next_live_action(&mut rx, &mut pending, &mut overtakes).await,
        Some(Action::History(_, None, true))
    ));
}

#[cfg(test)]
#[tokio::test]
async fn continuing_history_cannot_starve_a_waiting_detail() {
    let (tx, mut rx) = mpsc::channel(2);
    let thread = ThreadId::new("thread").unwrap();
    tx.try_send(Action::Feature(FeatureAction {
        tag: 1,
        feature: FeatureId::Workspace,
        request: FeatureRequest::Query(Query::Workspace(WorkspaceQuery::GetThreadDetail(
            workbench_protocol::commands::ThreadTarget {
                thread: thread.clone(),
            },
        ))),
    }))
    .unwrap();
    let mut pending = VecDeque::new();
    let mut overtakes = 0;
    for _ in 0..DETAIL_OVERTAKE_LIMIT {
        tx.try_send(Action::History(thread.clone(), None, false))
            .unwrap();
        assert!(matches!(
            next_live_action(&mut rx, &mut pending, &mut overtakes).await,
            Some(Action::History(..))
        ));
    }
    tx.try_send(Action::History(thread, None, false)).unwrap();
    assert!(
        matches!(next_live_action(&mut rx, &mut pending, &mut overtakes).await, Some(Action::Feature(read)) if read.tag == 1)
    );
    assert!(matches!(
        next_live_action(&mut rx, &mut pending, &mut overtakes).await,
        Some(Action::History(..))
    ));
}

const WEB_LIVE_REPAINT: Duration = Duration::from_millis(50);

pub(super) fn apply_live_event(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    event: EventEnvelope,
    orderly: bool,
) -> catch_up::Applied {
    let hidden_stats = crate::core_client::web_shell::compact(ctx)
        && matches!(
            event.event,
            UiEvent::Diagnostics(DiagnosticsEvent::SystemStatsChanged { .. })
        );
    let may_wait = redraw_may_wait(&event.event);
    publish(shared, ctx, |state| {
        let applied = catch_up::apply(
            |_| true,
            state,
            vec![event],
            orderly,
            web_time::Instant::now(),
        );
        // Compact has no stats footer. Keep the reading and cursor current for
        // the next frame (including a resize into the dock), but don't wake it.
        // If delivery ended the session, that change still needs a repaint.
        let repaint = if applied.end.is_some() {
            Repaint::Now
        } else if hidden_stats {
            Repaint::None
        } else if may_wait {
            Repaint::After(WEB_LIVE_REPAINT)
        } else {
            Repaint::Single
        };
        (applied, repaint)
    })
}

/// Read the session again on the next attempt, with the cut on screen kept.
fn read_again(
    resyncs: &mut reread::Episode,
    during: reread::During,
    cause: Cause,
    progress: &reread::Progress,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
) -> Session {
    let pace = resyncs.ended(web_time::Instant::now(), during, cause, progress);
    update(shared, ctx, |s| {
        if !s.syncing() {
            s.status = reread::RESYNCING.into();
        }
    });
    Session::Ended(Ended::Reread(pace), Duration::ZERO)
}

/// An admitted action that needs the connection of the session and is not a command.
async fn forward<T: HttpTransport, S: KvStore>(
    link: &HttpLink<T, S>,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    action: Action,
) {
    match action {
        action @ (Action::History(..)
        | Action::Receipts(_)
        | Action::ShellOutput { .. }
        | Action::Body(_)
        | Action::ApprovalInput(_)
        | Action::QuestionContext { .. }
        | Action::OldQuestions { .. }
        | Action::ReadClickTarget(_)) => read_forwarded(link, shared, ctx, action).await,
        Action::Upload {
            project,
            thread,
            file,
        } => update(shared, ctx, |s| {
            let draft = s.attachment_draft(project, thread.as_str(), file);
            if draft.reference.is_none() && !draft.uncertain {
                draft.uploading = true;
            }
        }),
        _ => tracing::debug!("an action of the desktop window reached the browser's connection"),
    }
}
