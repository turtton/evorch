//! A window opened on a thread whose root already has more subagents running than a
//! page lists, drawn as the core-client e2e draws it: a 1024×768 window over a client
//! queue of 64, every request answered between two frames.
use super::*;
use crate::core_client::QUEUE_FULL;
use workbench_protocol::{
    events::{EventEnvelope, UiEvent},
    ids::{OperationId, SubscriptionId},
    namespaces::{
        ExecutionEvent, ExecutionQuery,
        diagnostics::{
            DiagnosticsQuery, DiagnosticsReply, GetRunUsage, ReadOutcome, RequestTiming,
            RootTiming, RunUsage, ThreadUsage,
        },
        execution::RunScope,
    },
    operation::{OperationState, OperationView},
    views::RunContextUsage,
};

const COUNT: usize = workbench_protocol::limits::DEFAULT_PAGE_SIZE as usize + 1;
const OUTBOX: usize = 64;

fn subagent(index: usize) -> RunSummary {
    view(json!({
        "id": format!("run-1-{index:03}"), "thread": "thr-1", "parent_run": "run-1",
        "role": "worker", "phase": "running", "revision": "4",
    }))
}

fn detail(index: usize) -> serde_json::Value {
    json!({"summary": serde_json::to_value(subagent(index)).unwrap(),
        "name": format!("kid {index}"), "model": "work/child", "lifecycle": "active", "source": "live",
        "child_count": 0, "revision": "4"})
}

/// [`detail`] as the listing gives it: without the name, so every tab's name comes from
/// a run read of its own and all of them go through the bound on name reads.
fn listed(index: usize) -> serde_json::Value {
    let mut detail = detail(index);
    detail["name"] = json!("");
    detail["model"] = json!(null);
    detail
}

/// What the core answers: a page of run-1's subagents (unnamed), each one by itself, the goal with
/// eight criteria.
fn answer_query(query: &Query, rows: usize) -> Option<QueryReply> {
    let execution = |payload| view(json!({"type": "execution", "payload": payload}));
    Some(match query {
        Query::Workspace(query) => QueryReply::Workspace(answer(query)),
        Query::Execution(ExecutionQuery::ListRunDetails(list)) => {
            let first_page = list.page.cursor.is_none();
            let page_size = COUNT - 1;
            let range = match &list.scope {
                RunScope::Children { parent } if parent.as_str() == "run-1" => {
                    if first_page {
                        0..rows.min(page_size)
                    } else {
                        page_size..rows
                    }
                }
                _ => 0..0,
            };
            let more = first_page && !range.is_empty() && rows > page_size;
            let mut page = json!({
                "items": range.map(if rows == COUNT { listed } else { detail }).collect::<Vec<_>>(),
                "snapshot_revision": "1",
            });
            if more {
                page["next_cursor"] = json!("next");
            }
            execution(json!({"type": "run_details", "payload": page}))
        }
        Query::Execution(ExecutionQuery::GetRun(target)) => {
            let run = if target.run.as_str() == "run-1" {
                json!({
                    "summary": {"id": "run-1", "thread": "thr-1", "role": "worker",
                        "phase": "waiting_for_approval", "revision": "4"},
                    "name": "Root", "model": "work/root", "lifecycle": "active", "source": "live",
                    "child_count": rows, "revision": "4",
                })
            } else {
                let index = target.run.as_str()["run-1-".len()..].parse().unwrap();
                detail(index)
            };
            execution(json!({"type": "run", "payload": run}))
        }
        Query::Execution(ExecutionQuery::GetThreadExecution(_)) => {
            execution(json!({"type": "thread_execution", "payload": {
            "thread": "thr-1", "root_run": "run-1",
            "goal": {"goal": "g1", "root_run": "run-1", "objective": "ship it",
                "criteria": (0..8).map(|n| format!("criterion {n}")).collect::<Vec<_>>(),
                "checks": [], "phase": "working", "review_enabled": false,
                "checks_paused": false, "work_stopped": false, "review_round": 1,
                "max_review_rounds": 3, "findings": [], "epoch": "1"}}}))
        }
        _ => return None,
    })
}

impl Screen {
    /// Two frames, the client's queue emptied and answered after each, as its connection
    /// does between frames. Returns the most requests a frame left in the queue.
    fn flush_recording(&mut self, rows: usize) -> (usize, Vec<(u64, Query)>) {
        let mut queries = Vec::new();
        let mut most = 0;
        for _ in 0..2 {
            self.harness.step();
            most = most.max(self.drain_answering(rows, &mut queries));
        }
        (most, queries)
    }

    fn drain_answering(&mut self, rows: usize, queries: &mut Vec<(u64, Query)>) -> usize {
        let mut queued = 0;
        while let Ok(action) = self.actions.try_recv() {
            queued += 1;
            if let Action::History(_, Some((run, generation)), false) = &action {
                // A run's first page, answered as the connection does; none holds
                // messages: these tests are about what is asked, not what is said.
                let mut shared = self.shared.lock().unwrap();
                if shared.cache.run_is_current(run.as_str(), *generation) {
                    let page = Page {
                        items: Vec::new(),
                        next_cursor: None,
                        snapshot_revision: Revision(1),
                    };
                    shared.cache.run_history_page(run.as_str(), page, false);
                }
            }
            if let Action::Feature(FeatureAction {
                feature,
                tag,
                request: FeatureRequest::Query(query),
            }) = action
            {
                if let Some(reply) = answer_query(&query, rows) {
                    let reply = FeatureReply::Query(Ok(reply));
                    self.shared
                        .lock()
                        .unwrap()
                        .features
                        .reply(feature, tag, reply);
                }
                queries.push((tag, query));
            }
        }
        queued
    }

    /// Flushes until `done`, each time checking that the client's queue kept room. The
    /// bound is on flushes, not on time: enough for every subagent's name to be read a
    /// few at a time.
    fn flush_until(&mut self, what: &str, done: impl Fn(&Screen) -> bool) -> Vec<Query> {
        let mut asked = Vec::new();
        for _ in 0..COUNT {
            let (queued, queries) = self.flush_recording(COUNT);
            asked.extend(queries.into_iter().map(|(_, query)| query));
            assert!(
                queued < OUTBOX,
                "{queued} requests filled the client's queue"
            );
            let status = self.shared.lock().unwrap().status.clone();
            assert_ne!(status, QUEUE_FULL, "a request was refused");
            if done(self) {
                return asked;
            }
        }
        panic!("{what} was not shown");
    }

    /// The subagents whose name the Subagents tab does not know yet.
    fn unnamed_runs(&self) -> usize {
        let mut shared = self.shared.lock().unwrap();
        let execution = shared
            .features
            .execution_mut()
            .expect("the execution feature");
        (0..COUNT)
            .filter(|index| {
                let run = RunId::new(format!("run-1-{index:03}")).unwrap();
                execution.run_name(&run).is_none()
            })
            .count()
    }

    fn in_window(&self, label: &str) -> bool {
        let window = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0));
        let mut nodes = self.harness.query_all_by_label(label).peekable();
        nodes.peek().is_some() && nodes.all(|node| window.contains(node.rect().center()))
    }
}

// Given: thr-1's root run-1 has a page and one more of subagents running when the window
//        opens on it, a goal with eight criteria
// When: the window is drawn and answered frame by frame, the goal's details are opened
//       and folded, and the Working note tab is pressed near its start
// Then: no subagent opens a dock tab, every one is stacked in the Subagents tab and its
//       history is kept, its title counts them and every one comes to be named, the
//       client's queue never fills nor refuses a request, the goal's criteria show,
//       Working note comes forward from the clipped tab, and the
//       conversation's Stop (its one button while the draft is empty) and Message stay in the window
#[test]
fn a_window_opened_on_many_running_subagents_stacks_them_all_and_keeps_its_areas_usable() {
    let local = crate::core_client::local::LocalPanes::new(
        Arc::new(crate::diff::FixtureDiffSource::empty()),
        None,
    );
    let mut screen = screen_from_outbox(egui::vec2(1024.0, 768.0), local, OUTBOX, |shared| {
        for index in 0..COUNT {
            let run = subagent(index);
            shared.cache.runs.insert(run.id.as_str().into(), run);
        }
    });
    let mut asked = screen.flush_until("the goal", |s| {
        s.harness.query_by_label("Show goal details").is_some()
    });
    let run_tabs = screen
        .harness
        .state()
        .dock
        .iter_all_tabs()
        .filter(|(_, tab)| matches!(tab, CoreTab::Run(_)))
        .count();
    assert_eq!(run_tabs, 0, "no subagent opens a dock tab");
    screen.harness.get_by_label("Agents tab");
    asked.extend(
        screen.flush_until("the models and every subagent's name", |s| {
            s.unnamed_runs() == 0 && s.harness.query_by_label("work/root").is_some()
        }),
    );
    let mut read_counts = std::collections::BTreeMap::new();
    for query in asked {
        if let Query::Execution(ExecutionQuery::GetRun(target)) = query {
            *read_counts.entry(target.run).or_insert(0) += 1;
        }
    }
    assert_eq!(read_counts.len(), COUNT + 1, "one root and every child");
    assert!(
        read_counts.values().all(|count| *count == 1),
        "repeated run detail reads: {read_counts:?}"
    );
    {
        let shared = screen.shared.lock().unwrap();
        for index in 0..COUNT {
            let run = format!("run-1-{index:03}");
            assert!(
                shared.cache.run_history.contains_key(&run),
                "{run}'s history is kept, scrolled to or not"
            );
        }
    }

    screen.harness.get_by_label("Show goal details").click();
    screen.flush_until("the last criterion", |s| {
        s.harness.query_by_label_contains("criterion 7").is_some()
    });
    screen.harness.get_by_label("Hide goal details").click();

    let note = CoreTab::WorkingNote;
    // Move the splitter so only the first third of the tab is visible, regardless of
    // the width of its current title.
    let rect = screen.harness.get_by_label("Working note tab").rect();
    let ctx = &screen.harness.ctx;
    let margin = crate::theme::dock::dock_style(&ctx.style_of(ctx.theme()))
        .tab_bar
        .inner_margin;
    let dock = &mut screen.harness.state_mut().dock;
    let path = dock.find_tab(&note).unwrap().node_path();
    let clip = dock.leaf(path).unwrap().rect - margin;
    let split = std::iter::successors(path.node.parent(), |node| node.parent())
        .map(|node| egui_dock::NodePath::new(path.surface, node))
        .find(|path| matches!(dock.node(*path), Ok(egui_dock::Node::Horizontal(_))))
        .unwrap();
    let egui_dock::Node::Horizontal(split) = dock.node_mut(split).unwrap() else {
        unreachable!()
    };
    split.fraction += (clip.right() - (rect.left() + rect.width() / 3.0)) / split.rect.width();
    screen.harness.run_steps(2);
    let rect = screen.harness.get_by_label("Working note tab").rect();
    let clip = screen.harness.state().dock.leaf(path).unwrap().rect - margin;
    let shown = rect.intersect(clip);
    assert!(
        shown.is_positive() && !clip.contains(rect.center()),
        "only the start of Working note should show: {rect:?} clipped to {clip:?}"
    );
    let pos = shown.center();
    screen.harness.hover_at(pos);
    for pressed in [true, false] {
        screen.harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    screen.flush_until("Working note is in front", |s| {
        s.front_of_leaf(note) == note
    });
    for control in ["Stop", "Message"] {
        assert!(screen.in_window(control), "{control} is out of the window");
    }
    screen.capture("many-subagents");
}

fn metrics_ready(operation_id: OperationId) -> OperationView {
    OperationView {
        operation_id,
        state: OperationState::Ready,
        revision: Revision(1),
        result: None,
    }
}

fn reply_usage(screen: &Screen, tag: u64, reply: DiagnosticsReply) {
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Diagnostics,
        tag,
        FeatureReply::Query(Ok(QueryReply::Diagnostics(reply))),
    );
}

#[test]
fn card_usage_follows_two_pages_of_the_dock_without_starving_thread_usage() {
    const ROWS: usize = 75;
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let mut pending = Vec::<(u64, GetRunUsage)>::new();
    let mut thread_settled = false;
    let mut second_page = false;
    let mut inspect = |screen: &Screen, queries: Vec<(u64, Query)>| {
        for (tag, query) in queries {
            match query {
                Query::Diagnostics(DiagnosticsQuery::GetThreadUsage(get)) => {
                    assert!(
                        pending.is_empty(),
                        "thread usage should go before new card reads"
                    );
                    assert!(!thread_settled);
                    reply_usage(
                        screen,
                        tag,
                        DiagnosticsReply::ThreadUsage(Box::new(ReadOutcome {
                            operation: metrics_ready(get.operation_id),
                            data: Some(ThreadUsage {
                                wall_ms: 0,
                                running: false,
                                thread: get.thread,
                                total: Default::default(),
                                conversation: Default::default(),
                                current_root_latest: Some(RootTiming {
                                    run: RunId::new("run-1").unwrap(),
                                    latest: RequestTiming {
                                        tokens_per_second_x10: Some(333),
                                        ttft_ms: Some(840),
                                        generation_tokens_per_second_x10: Some(450),
                                        // Deliberately different from `ttft_ms` (840):
                                        // the status line shows the new TTFT.
                                        generation_ttft_ms: Some(300),
                                        ..Default::default()
                                    },
                                }),
                                conversation_average: RequestTiming {
                                    tokens_per_second_x10: Some(500),
                                    ttft_ms: Some(1_200),
                                    generation_tokens_per_second_x10: Some(750),
                                    // Deliberately different from `ttft_ms` (1_200).
                                    generation_ttft_ms: Some(900),
                                    ..Default::default()
                                },
                                lanes: Default::default(),
                            }),
                        })),
                    );
                    thread_settled = true;
                }
                Query::Diagnostics(DiagnosticsQuery::GetRunUsage(get)) => {
                    assert!(pending.iter().all(|(_, read)| read.run != get.run));
                    pending.push((tag, get));
                    assert!(pending.len() <= 4);
                }
                Query::Execution(ExecutionQuery::ListRunDetails(get))
                    if get.page.cursor.is_some() =>
                {
                    second_page = true;
                }
                _ => {}
            }
        }
    };
    for _ in 0..4 {
        let (_, queries) = screen.flush_recording(ROWS);
        inspect(&screen, queries);
    }
    screen
        .harness
        .get_by_label("Effective 33.3 tok/s (avg 50.0)");
    screen
        .harness
        .get_by_label("Generation ~45.0 tok/s (avg ~75.0)");
    screen.harness.get_by_label("TTFT 300ms (avg 900ms)");
    // The runs list is scrolled with the wheel until its tail comes into view and asks for the
    // next page.
    for _ in 0..40 {
        let tab = screen.rect("Subagents tab content");
        let card = egui::pos2(tab.center().x, tab.top() + 40.0);
        screen.harness.hover_at(card);
        screen.harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -5000.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        let (_, queries) = screen.flush_recording(ROWS);
        inspect(&screen, queries);
    }
    assert!(thread_settled && second_page);
    assert!(!pending.is_empty());
    assert!(
        pending
            .iter()
            .any(|(_, get)| get.run.as_str() == "run-1-000")
    );
    assert!(
        pending
            .iter()
            .all(|(_, get)| get.run.as_str() != "run-1-025")
    );
    for (tag, get) in pending {
        reply_usage(
            &screen,
            tag,
            DiagnosticsReply::RunUsage(Box::new(ReadOutcome {
                operation: metrics_ready(get.operation_id),
                data: Some(RunUsage {
                    measured: None,
                    wall_ms: 0,
                    running: false,
                    run: get.run,
                    total: Default::default(),
                    latest: Default::default(),
                    average: Default::default(),
                }),
            })),
        );
    }
    screen.harness.get_by_label("kid 74").scroll_to_me();
    let mut fresh = Vec::new();
    for _ in 0..4 {
        let (_, queries) = screen.flush_recording(ROWS);
        fresh.extend(queries.into_iter().filter_map(|(_, query)| match query {
            Query::Diagnostics(DiagnosticsQuery::GetRunUsage(get)) => Some(get.run),
            _ => None,
        }));
    }
    assert!(!fresh.is_empty() && fresh.len() <= 4);
    assert!(
        fresh.iter().all(|run| run.as_str() >= "run-1-040"),
        "{fresh:?}"
    );
    assert!(
        fresh.iter().any(|run| run.as_str() >= "run-1-046"),
        "{fresh:?}"
    );
}

#[test]
fn a_context_only_event_repaints_both_surfaces_without_sending_structural_reads() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let cursor = |n| EventCursor {
        core_epoch: InstanceEpoch(7),
        sequence: Sequence(n),
    };
    let child = subagent(0);
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.cache.at(cursor(0));
        shared
            .cache
            .runs
            .insert(child.id.to_string(), child.clone());
    }
    for _ in 0..4 {
        for (tag, query) in screen.flush_recording(1).1 {
            if let Query::Diagnostics(DiagnosticsQuery::GetRunUsage(get)) = query {
                assert_eq!(get.run, child.id);
                reply_usage(
                    &screen,
                    tag,
                    DiagnosticsReply::RunUsage(Box::new(ReadOutcome {
                        operation: metrics_ready(get.operation_id),
                        data: Some(RunUsage {
                            measured: None,
                            wall_ms: 0,
                            running: false,
                            run: get.run,
                            total: Default::default(),
                            latest: RequestTiming {
                                tokens_per_second_x10: Some(333),
                                ttft_ms: Some(840),
                                generation_tokens_per_second_x10: Some(450),
                                // Deliberately different from `ttft_ms` (840): the card
                                // shows the new TTFT.
                                generation_ttft_ms: Some(300),
                                ..Default::default()
                            },
                            average: RequestTiming {
                                tokens_per_second_x10: Some(500),
                                ttft_ms: Some(1_200),
                                generation_tokens_per_second_x10: Some(750),
                                // Deliberately different from `ttft_ms` (1_200).
                                generation_ttft_ms: Some(900),
                                ..Default::default()
                            },
                        }),
                    })),
                );
            }
        }
    }
    // The list card and the stacked pane both carry the name.
    assert!(screen.harness.get_all_by_label("kid 0").count() >= 1);
    screen.harness.get_by_label("TTFT avg 900ms");
    screen
        .harness
        .get_by_label("Generation avg ~75.0 tok/s")
        .hover();
    let (_, after_hover) = screen.flush_recording(1);
    assert!(
        !after_hover.iter().any(|(_, query)| matches!(
            query,
            Query::Diagnostics(DiagnosticsQuery::GetRunUsage(_))
        ))
    );
    let deliver = |screen: &Screen, n, run| {
        assert!(
            screen
                .shared
                .lock()
                .unwrap()
                .deliver_event(run_event(n, run))
        );
    };
    let mut root = screen.shared.lock().unwrap().cache.runs["run-1"].clone();
    root.context = Some(RunContextUsage {
        used_tokens: 3_000,
        window_tokens: 12_000,
    });
    root.revision = Revision(5);
    deliver(&screen, 1, root.clone());
    deliver(
        &screen,
        2,
        RunSummary {
            context: Some(RunContextUsage {
                used_tokens: 6_000,
                window_tokens: 12_000,
            }),
            revision: Revision(5),
            ..child
        },
    );
    let structural = |query: &Query| {
        matches!(
            query,
            Query::Execution(
                ExecutionQuery::ListRunDetails(_) | ExecutionQuery::GetThreadExecution(_)
            )
        )
    };
    let (_, after_context) = screen.flush_recording(1);
    assert!(!after_context.iter().any(|(_, query)| structural(query)));
    screen.harness.get_by_label("ctx 25%");
    screen.harness.get_by_label("ctx 50%");

    root.phase = RunPhase::Done;
    root.revision = Revision(6);
    deliver(&screen, 3, root);
    let (_, after_phase) = screen.flush_recording(1);
    assert!(
        after_phase
            .iter()
            .any(|(_, query)| matches!(query, Query::Execution(ExecutionQuery::ListRunDetails(_))))
    );
    assert!(after_phase.iter().any(|(_, query)| matches!(
        query,
        Query::Execution(ExecutionQuery::GetThreadExecution(_))
    )));
}

fn run_event(sequence: u64, run: RunSummary) -> EventEnvelope {
    EventEnvelope {
        subscription_id: SubscriptionId::new("sub").unwrap(),
        cursor: EventCursor {
            core_epoch: InstanceEpoch(7),
            sequence: Sequence(sequence),
        },
        caused_by_request_id: None,
        event: UiEvent::Execution(ExecutionEvent::RunChanged { run }),
    }
}

#[test]
fn a_context_delta_buffered_during_snapshot_adds_no_reads_to_session_initialization() {
    let open = |with_delta: bool| {
        let mut screen = screen(egui::vec2(1440.0, 900.0));
        // Record only the replacement session's reads, not those from opening the window.
        for _ in 0..4 {
            screen.flush_recording(1);
        }
        let mut child = subagent(0);
        {
            let mut shared = screen.shared.lock().unwrap();
            let mut cut = std::mem::take(&mut shared.cache);
            cut.at(EventCursor {
                core_epoch: InstanceEpoch(7),
                sequence: Sequence(0),
            });
            cut.runs.insert(child.id.to_string(), child.clone());
            let buffered = with_delta.then(|| {
                let mut root = cut.runs["run-1"].clone();
                root.context = Some(RunContextUsage {
                    used_tokens: 3_000,
                    window_tokens: 12_000,
                });
                root.revision = Revision(5);
                child.context = Some(RunContextUsage {
                    used_tokens: 6_000,
                    window_tokens: 12_000,
                });
                child.revision = Revision(5);
                [run_event(1, root), run_event(2, child)]
            });
            let delivered = crate::core_client::connection::apply_snapshot_events(
                &mut cut,
                buffered.into_iter().flatten(),
            )
            .unwrap();
            shared.begin_session(
                cut,
                Capability::IMPLEMENTED.to_vec(),
                &delivered,
                Vec::new(),
            );
        }
        let mut counts = (0, 0);
        for _ in 0..4 {
            for (_, query) in screen.flush_recording(1).1 {
                match query {
                    Query::Execution(ExecutionQuery::ListRunDetails(_)) => counts.0 += 1,
                    Query::Execution(ExecutionQuery::GetThreadExecution(_)) => counts.1 += 1,
                    _ => {}
                }
            }
        }
        (screen, counts)
    };
    let (_, baseline) = open(false);
    assert_eq!(baseline, (1, 1));
    let (screen, buffered) = open(true);
    assert_eq!(buffered, baseline);
    screen.harness.get_by_label("ctx 25%");
    screen.harness.get_by_label("ctx 50%");
}

/// A clock a test moves by hand, in the milliseconds since its start.
fn hand_clock() -> (
    crate::core_client::tool_activity::Clock,
    Arc<std::sync::atomic::AtomicU64>,
) {
    let base = web_time::Instant::now();
    let offset = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let clock = crate::core_client::tool_activity::Clock::from_fn({
        let offset = offset.clone();
        move || {
            base + std::time::Duration::from_millis(
                offset.load(std::sync::atomic::Ordering::SeqCst),
            )
        }
    });
    (clock, offset)
}

// Given: a thread whose usage says 12m 34s of running and a subagent card whose usage says 12s,
//        both still running, with an unwinding clock moved by hand
// When: the window is drawn, answered, and the clock moves 3 s with no further answer
// Then: the status line shows its own wall time after its ctx and the card its own after its
//       ctx, each moving with the clock; neither says how many subagents run, and moving the
//       clock sends no usage read
#[test]
fn the_status_line_and_a_card_show_their_own_running_wall_time_moving_with_the_clock() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let (clock, offset) = hand_clock();
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .diagnostics_mut()
        .unwrap()
        .set_clock(clock);
    let child = subagent(0);
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.cache.at(EventCursor {
            core_epoch: InstanceEpoch(7),
            sequence: Sequence(0),
        });
        shared
            .cache
            .runs
            .insert(child.id.to_string(), child.clone());
        shared.cache.runs.get_mut("run-1").unwrap().context = Some(RunContextUsage {
            used_tokens: 3_000,
            window_tokens: 12_000,
        });
        shared
            .cache
            .runs
            .get_mut(child.id.as_str())
            .unwrap()
            .context = Some(RunContextUsage {
            used_tokens: 6_000,
            window_tokens: 12_000,
        });
    }
    for _ in 0..4 {
        for (tag, query) in screen.flush_recording(1).1 {
            match query {
                Query::Diagnostics(DiagnosticsQuery::GetThreadUsage(get)) => reply_usage(
                    &screen,
                    tag,
                    DiagnosticsReply::ThreadUsage(Box::new(ReadOutcome {
                        operation: metrics_ready(get.operation_id),
                        data: Some(ThreadUsage {
                            wall_ms: 754_000,
                            running: true,
                            thread: get.thread,
                            total: Default::default(),
                            conversation: Default::default(),
                            current_root_latest: None,
                            conversation_average: Default::default(),
                            lanes: Default::default(),
                        }),
                    })),
                ),
                Query::Diagnostics(DiagnosticsQuery::GetRunUsage(get)) => reply_usage(
                    &screen,
                    tag,
                    DiagnosticsReply::RunUsage(Box::new(ReadOutcome {
                        operation: metrics_ready(get.operation_id),
                        data: Some(RunUsage {
                            measured: None,
                            wall_ms: 12_000,
                            running: true,
                            run: get.run,
                            total: Default::default(),
                            latest: Default::default(),
                            average: Default::default(),
                        }),
                    })),
                ),
                _ => {}
            }
        }
    }
    screen.harness.run_steps(2);
    let after = |screen: &Screen, ctx: &str, wall: &str| {
        let ctx = screen.harness.get_by_label(ctx).rect();
        let wall = screen.harness.get_by_label(wall).rect();
        assert!(
            ctx.max.x <= wall.min.x && (ctx.center().y - wall.center().y).abs() < 4.0,
            "{wall:?} follows {ctx:?} on its row"
        );
    };
    after(&screen, "ctx 25%", "wall 12m 34s");
    after(&screen, "ctx 50%", "wall 12s");
    assert!(screen.harness.query_by_label_contains("subagent").is_none());

    // The clock moves; nothing is asked of the core.
    offset.store(3_000, std::sync::atomic::Ordering::SeqCst);
    let (_, asked) = screen.flush_recording(1);
    screen.harness.get_by_label("wall 12m 37s");
    screen.harness.get_by_label("wall 15s");
    assert!(
        !asked.iter().any(|(_, query)| matches!(
            query,
            Query::Diagnostics(
                DiagnosticsQuery::GetThreadUsage(_) | DiagnosticsQuery::GetRunUsage(_)
            )
        )),
        "{asked:?}"
    );
    screen.harness.get_by_label("wall 12m 37s").hover();
    screen.harness.run_steps(4);
    screen
        .harness
        .get_by_label_contains("Wall time: how long this thread");
}
