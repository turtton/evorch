//! The committed transcript of the core client: the thread view in the Conversation tab,
//! which shows the root runs only, and the run tabs, which show one run each. Like the
//! embedded workbench, a subagent's messages appear only in its own transcript tab.
use std::collections::BTreeSet;
use std::path::Path;

use egui::Ui;
use workbench_protocol::{ids::*, views::*};

use super::branches::BranchView;
use super::cache::Cache;
use super::connection::Action;
use super::features::pull_requests::PullRequestChips;
use super::find::{FindFrame, Scope as FindScope};
use super::follow_end;
use super::inline_live::{InlineHost, inline_page_has_focus};
use super::live_compaction::LiveCompaction;
use super::shell::Effect;
use super::tool_activity::LiveTool;
use super::web_shell;
use crate::panes::markdown_render::render_conversation_markdown;
use crate::panes::transcript_widgets::user_bubble;
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::*;
use crate::theme::widgets::{compact_controls, ghost, ghost_icon_button};
use egui_commonmark::{TextMarksFn, TextPiece};

pub(super) mod agent_inputs;
pub(super) mod artifacts;
pub(super) mod branching;
mod cards;
mod compaction;
mod composing;
mod discord_rows;
pub(super) mod explain;
pub(super) mod read_image;
mod selection;
mod shell_output;
pub(super) mod touch_scroll;
mod window;
#[cfg(any(test, feature = "transcript-bench"))]
pub(super) use window::take_frame_totals;
#[cfg(feature = "transcript-bench")]
pub(super) use window::{FrameTotals, Kind as UnitKind};
#[cfg(test)]
pub(super) use window::{Metrics as WindowMetrics, metrics as window_metrics};

#[derive(Clone, Copy)]
pub(super) enum Scope<'a> {
    Thread(&'a ThreadId),
    Run {
        thread: &'a ThreadId,
        run: &'a RunId,
    },
}

#[derive(Clone, Copy)]
pub(super) struct TranscriptView<'a> {
    pub cache: &'a Cache,
    pub scope: Scope<'a>,
    /// What relative links and images in the messages resolve against.
    pub base: Option<&'a Path>,
    /// The open pull request suggestions and the links made by themselves, shown on the cards of
    /// the calls that made them.
    pub chips: Option<&'a PullRequestChips<'a>>,
    /// Branching, offered in the thread view of a conversation that may branch.
    pub branch: Option<BranchView<'a>>,
    /// The search drawn through the messages' text, while the find bar is open.
    pub find: Option<&'a FindFrame>,
    /// The live page of the conversation, in the transcript of the thread of the Conversation
    /// tab only: a page card there may become it. None in a run's transcript and in a held cut,
    /// whose cards stay still pictures.
    pub inline: Option<InlineHost<'a>>,
}

/// How often a running call's time and mark are redrawn while its card is in view, on the Web.
const LIVE_TICK: std::time::Duration = std::time::Duration::from_millis(50);

/// The same on the desktop, which redraws at the next multiple of this of the frame clock (so the
/// cards of a run and the other live repaints fall on the same frames).
const NATIVE_LIVE_TICK: std::time::Duration = std::time::Duration::from_millis(100);

/// When the next redraw of a running card is asked for: `time` is egui's clock in seconds.
fn live_tick_delay(web: bool, time: f64) -> std::time::Duration {
    if web {
        return LIVE_TICK;
    }
    let tick = NATIVE_LIVE_TICK.as_secs_f64();
    let next = ((time / tick).floor() + 1.0) * tick;
    std::time::Duration::from_secs_f64((next - time).max(0.0))
}

/// Height of the row above the first message that stands for the older ones.
const OLDER_ROW_HEIGHT: f32 = 28.0;

fn thread_rows<'a>(
    cache: &'a Cache,
    thread: &ThreadId,
    inherited: &branching::Inheritance<'a>,
) -> impl Iterator<Item = &'a CommittedMessage> + Clone {
    let prefix = match inherited {
        branching::Inheritance::Ready { rows, .. } => rows.as_slice(),
        _ => &[],
    };
    let own = cache
        .history
        .get(thread.as_str())
        .into_iter()
        .flatten()
        .filter(|m| cache.shows_in_thread(m));
    prefix.iter().copied().chain(own)
}

/// Whether the cut has something of the thread on screen: a row, a running tool, or the
/// reply that is being composed (a preview is what the person is reading until its commit).
pub(super) fn has_thread_rows(cache: &Cache, thread: &ThreadId) -> bool {
    rows_match(cache, thread, &branching::inheritance(cache, thread), drawn)
        || !composing::shown(cache, Scope::Thread(thread)).is_empty()
}

/// Whether this cut draws, in the view of `thread`, the row of the message sent as
/// `submission` with its words: a row whose body is not read yet shows only that it is loading.
pub(super) fn shows_submission(cache: &Cache, thread: &ThreadId, submission: &str) -> bool {
    cache
        .history
        .get(thread.as_str())
        .into_iter()
        .flatten()
        .rev()
        .any(|message| {
            message.role == MessageRole::User
                && message
                    .submission_id
                    .as_ref()
                    .is_some_and(|id| id.as_str() == submission)
                && cache.shows_in_thread(message)
                && match &message.content {
                    MessageContent::Inline { .. } => true,
                    MessageContent::Body(body) => cache.bodies.contains_key(body.body_id.as_str()),
                }
        })
}

fn rows_match(
    cache: &Cache,
    thread: &ThreadId,
    inherited: &branching::Inheritance<'_>,
    count: impl FnMut(&CommittedMessage) -> bool,
) -> bool {
    let messages = thread_rows(cache, thread, inherited);
    messages.clone().any(count)
        || !live_rows(cache, Scope::Thread(thread), messages.clone()).is_empty()
        || !live_compaction_rows(cache, Scope::Thread(thread), messages).is_empty()
}

fn can_replace_held_row(message: &CommittedMessage) -> bool {
    // Don't replace a held reply with whitespace alone. In the old cut, keep
    // the row even if it might be blank: Markdown can give it a code frame.
    drawn(message)
        && !matches!(
            (&message.role, &message.content),
            (MessageRole::Assistant, MessageContent::Inline { text }) if text.trim().is_empty()
        )
}

fn live_rows<'a>(
    cache: &'a Cache,
    scope: Scope<'_>,
    messages: impl Iterator<Item = &'a CommittedMessage>,
) -> Vec<&'a LiveTool> {
    // A committed row is the record of the call, so a live card must not duplicate it.
    let recorded: std::collections::HashSet<_> = messages
        .filter_map(|m| Some((m.run.as_str(), m.tool.as_ref()?.call_id.as_str())))
        .collect();
    cache.live_tools.shown(|live| {
        let tool = &live.tool;
        let in_scope = match scope {
            Scope::Thread(thread) => {
                &tool.thread == thread
                    && cache
                        .runs
                        .get(tool.run.as_str())
                        .is_none_or(|run| run.parent_run.is_none())
            }
            Scope::Run { run, .. } => &tool.run == run,
        };
        in_scope && !recorded.contains(&(tool.run.as_str(), tool.call_id.as_str()))
    })
}

/// The compaction cards to draw after the rows: the operations that run, and those that ended
/// without a committed row. A committed row is the record of its operation, so a live card
/// must not duplicate it.
fn live_compaction_rows<'a>(
    cache: &'a Cache,
    scope: Scope<'_>,
    messages: impl Iterator<Item = &'a CommittedMessage>,
) -> Vec<&'a LiveCompaction> {
    let recorded: std::collections::HashSet<_> = messages
        .filter_map(|m| Some((m.run.as_str(), m.compaction.as_ref()?.operation.as_deref()?)))
        .collect();
    cache.live_compactions.shown(|card| {
        let in_scope = match scope {
            Scope::Thread(thread) => {
                &card.thread == thread
                    && cache
                        .runs
                        .get(card.run.as_str())
                        .is_none_or(|run| run.parent_run.is_none())
            }
            Scope::Run { run, .. } => &card.run == run,
        };
        in_scope && !recorded.contains(&(card.run.as_str(), card.operation.as_str()))
    })
}

pub(super) enum HistoryArrival {
    Reading(Option<branching::Pull>),
    Settled,
}

/// Whether a replacement transcript can take over: the selected thread's newest page has
/// been read in the new projection. A commit delivered with the snapshot (or after it) is
/// not that: it puts a row in the history while the rows before it are still on their
/// way, so showing it alone would be a transcript that never existed. Only drawable rows
/// count once the page is in.
pub(super) fn history_arrival(cache: &Cache, thread: &ThreadId) -> HistoryArrival {
    use branching::{Inheritance, Pull};
    let id = thread.as_str();
    if !cache.threads.contains_key(id)
        || cache.history_read_failed(id)
        || branching::unavailable_ancestry(cache, thread)
    {
        return HistoryArrival::Settled;
    }
    if !cache.older.contains_key(id) {
        // The selected thread's first page has its own loader.
        return HistoryArrival::Reading(None);
    }
    let inherited = branching::inheritance(cache, thread);
    if rows_match(cache, thread, &inherited, can_replace_held_row) || cache.older_read_failed(id) {
        return HistoryArrival::Settled;
    }
    let top = match inherited {
        Inheritance::Reading(pull) => return HistoryArrival::Reading(pull),
        Inheritance::Unreadable { .. } => return HistoryArrival::Settled,
        Inheritance::Ready { top, .. } => top,
        _ => thread,
    };
    let id = top.as_str();
    if matches!(cache.older.get(id), Some(Some(_))) && !cache.older_read_failed(id) {
        HistoryArrival::Reading((!cache.older_loading(id)).then(|| Pull::Older(top.clone())))
    } else {
        HistoryArrival::Settled
    }
}

/// Draws the messages of `scope` in a scroll area that follows the newest one. While
/// older ones exist, the row above the first message reads the next older page once it
/// scrolls into view, with a spinner while that page is read. `empty` is drawn when no
/// message is shown, and `cards` after the messages.
pub(super) fn transcript(
    ui: &mut Ui,
    requested_bodies: &mut BTreeSet<String>,
    view: TranscriptView<'_>,
    empty: impl FnOnce(&mut Ui),
    cards: impl FnOnce(&mut Ui, &mut Vec<Effect>),
    effects: &mut Vec<Effect>,
) {
    render_transcript(ui, requested_bodies, view, empty, cards, effects, false);
}

pub(super) fn render_transcript(
    ui: &mut Ui,
    requested_bodies: &mut BTreeSet<String>,
    view: TranscriptView<'_>,
    empty: impl FnOnce(&mut Ui),
    cards: impl FnOnce(&mut Ui, &mut Vec<Effect>),
    effects: &mut Vec<Effect>,
    read_only: bool,
) {
    let TranscriptView {
        cache,
        scope,
        base,
        chips,
        branch,
        find,
        inline,
    } = view;
    let inherited = match (scope, branch) {
        (Scope::Thread(thread), Some(_)) => branching::inheritance(cache, thread),
        _ => branching::Inheritance::None,
    };
    let top = match &inherited {
        branching::Inheritance::Ready { top, .. } => Some(*top),
        _ => None,
    };
    let footers = match (scope, branch) {
        (Scope::Thread(thread), Some(view)) => Some(branching::Footers::new(cache, view, thread)),
        _ => None,
    };
    let chips = chips.filter(|chips| {
        chips.thread
            == match scope {
                Scope::Thread(thread) | Scope::Run { thread, .. } => thread,
            }
    });
    let mut failed = false;
    let (salt, messages, older, earlier): (_, Vec<_>, _, _) = match scope {
        Scope::Thread(thread) => {
            // What the branch inherited has its older pages above it, not the branch's own.
            let top = top.unwrap_or(thread);
            (
                ("core-transcript", thread.as_str()),
                thread_rows(cache, thread, &inherited).collect(),
                cache.older.get(top.as_str()),
                (top.clone(), None),
            )
        }
        Scope::Run { thread, run } => {
            failed = cache.run_read_failed(run.as_str());
            (
                ("core-run-transcript", run.as_str()),
                cache
                    .run_history
                    .get(run.as_str())
                    .into_iter()
                    .flatten()
                    .filter(|m| &m.run == run)
                    .collect(),
                cache.run_older.get(run.as_str()),
                (thread.clone(), Some(run.clone())),
            )
        }
    };
    // A run is read in the generation of the history the cache keeps for it; a run the cache
    // does not keep has no read to make.
    let generation = match scope {
        Scope::Thread(_) => None,
        Scope::Run { run, .. } => cache.run_generation(run.as_str()),
    };
    let read = |older: bool| {
        let run = match &earlier.1 {
            None => None,
            Some(run) => Some((run.clone(), generation?)),
        };
        Some(Effect::send(Action::History(earlier.0.clone(), run, older)))
    };
    let load_earlier = || read(true);
    // A cursor into the history of a branch or of an ancestor it inherits from, or into a
    // run's, may no longer be valid (the core refuses one whose history changed), so a retry
    // there reads the thread or run again from its newest page, and the pages in between come
    // back by themselves ([`Cache::regains`] for a thread, the row of older messages coming
    // into view for a run). Any other cursor is asked for again as it is.
    let rereads_newest = match scope {
        Scope::Thread(thread) => {
            top.is_some_and(|top| top != thread) || branching::is_branch(cache, thread)
        }
        Scope::Run { .. } => true,
    };
    let retry_earlier = || {
        if rereads_newest {
            read(false)
        } else {
            load_earlier()
        }
    };
    // The newest page of a thread is being read again: a second Retry would ask for it twice.
    // A run's is marked by the older read it stands for ([`Cache::older_loading`]).
    let rereading = rereads_newest
        && matches!(scope, Scope::Thread(_))
        && cache.history_loading(earlier.0.as_str());
    let older_id = match scope {
        Scope::Thread(thread) => top.unwrap_or(thread).as_str(),
        Scope::Run { run, .. } => run.as_str(),
    };
    let loading = cache.older_loading(older_id);
    let older_failed = cache.older_read_failed(older_id);
    if let Some(find) = find {
        // What a search that went past its last hit may still read: older pages, and the
        // bodies of the messages drawn (which the rows ask for themselves). A body whose read
        // failed is not on its way: the row offers to read it again, and the search goes on
        // to the older pages meanwhile.
        let older_more = older.is_some_and(Option::is_some);
        let unread = messages.iter().any(|message| {
            matches!(message.role, MessageRole::User | MessageRole::Assistant)
                && matches!(&message.content, MessageContent::Body(body)
                    if cache.body_in_flight(body.body_id.as_str()))
        });
        let in_flight = loading || unread;
        let asked = (find.seeking() && older_more && !in_flight && !read_only)
            .then(|| {
                if older_failed {
                    retry_earlier()
                } else {
                    load_earlier()
                }
            })
            .flatten();
        let issued = asked.is_some();
        effects.extend(asked);
        find.report(FindScope {
            older: older_more,
            in_flight,
            issued,
        });
    }
    // The first message that starts in view last frame (else the one that spans the top
    // of the view) and where it started in the content. When the data shown changed
    // since then (older messages put in front, a body that arrives for a message above)
    // the content above it may have changed height and moved it, and the offset takes
    // that up so the messages in view stay where they are. A frame that changed nothing
    // but the view (a group opened, a scroll, a resize) is left to egui. A message that
    // spans the top is the second choice: it may grow itself.
    let transcript_id = ui.make_persistent_id(salt);
    let memory = transcript_id.with("view-anchor");
    let before: Option<(Option<(String, f32)>, u64)> = ui.data(|data| data.get_temp(memory));
    let live = live_rows(cache, scope, messages.iter().copied());
    let polls = shell_output::Polls::of(cache, &live, cache.live_tools.now());
    let compactions = live_compaction_rows(cache, scope, messages.iter().copied());
    let revisions = match scope {
        Scope::Thread(thread) => cache.thread_revisions(thread.as_str()),
        Scope::Run { run, .. } => cache.run_revisions(run.as_str()),
    };
    // The whole of the area, where the scroll bar is too.
    let area = ui.available_rect_before_wrap();
    let shown = data_fingerprint(
        cache,
        &polls,
        (&messages, revisions),
        &live,
        &compactions,
        (older.is_some_and(Option::is_some), older_failed),
        area.height(),
    )
    .wrapping_add(branching::layout_key(&inherited, footers.as_ref()));
    let previews = composing::shown(cache, scope);
    // A hit scrolled to near the top of the history puts the older row in view: that is the
    // search's doing, not the person's, so it reads nothing by itself (Enter on the last hit
    // does) until the person scrolls or presses in the transcript, also after the bar closed.
    let hold = transcript_id.with("find-held");
    let held_before = ui.data(|data| data.get_temp::<bool>(hold)) == Some(true);
    // The Web draws a conversation in the dock or in one column, two places with ids of their own:
    // when the window crosses the width between them, the message the person was reading is put
    // where it was in the view, or the view follows the end again if it was there.
    let web_layout = crate::core_client::web_shell::compact_layout(ui.ctx());
    let notice_id = egui::Id::unique(("web-new-messages", salt));
    let mut notice = (web_layout.is_some() && matches!(scope, Scope::Thread(_)) && !read_only)
        .then(|| ui.data(|data| data.get_temp::<NewMessages>(notice_id).unwrap_or_default()));
    let jump = notice
        .as_mut()
        .is_some_and(|notice| std::mem::take(&mut notice.jump));
    let carry_id = egui::Id::unique(("web-view-carried", salt));
    let switched = web_layout.and_then(|now| {
        let carried: WebCarry = ui.data(|data| data.get_temp(carry_id))?;
        (carried.compact != now).then(|| {
            ui.data_mut(|data| {
                data.insert_temp(
                    carry_id,
                    WebCarry {
                        compact: now,
                        ..carried.clone()
                    },
                )
            });
            carried
        })
    });
    let before = match &switched {
        Some(carried) if !carried.at_end => Some((carried.anchor.clone(), shown.wrapping_add(1))),
        _ => before,
    };
    let mut view = ViewAnchor {
        previous: before.clone().and_then(|(anchor, _)| anchor),
        ..ViewAnchor::default()
    };
    let data_changed = before.as_ref().is_some_and(|(_, was)| *was != shown);
    let mut near_top = false;
    let mut ticking = false;
    let effects_before = effects.len();
    // Reading the held display must not mark a body requested in the new cut.
    let mut bodies = BodyReads {
        requested: if read_only {
            BTreeSet::new()
        } else {
            std::mem::take(requested_bodies)
        },
        web: web_layout.is_some(),
        pending: Vec::new(),
    };
    let moved = transcript_id.with("view-moved");
    // The pass after the offset left the end it was held to does not hold the area to it:
    // egui took the clamped offset for a view at the end and would put it back there.
    let was_moved = ui.data_mut(|data| data.remove_temp::<bool>(moved)) == Some(true);
    let above_end_memory = transcript_id.with("above-end");
    let was_above_end = ui.data(|data| data.get_temp::<bool>(above_end_memory)) == Some(true);
    // egui 0.38 keeps the scroll offset private; a move is handed to the next pass as an explicit offset.
    let offset_memory = transcript_id.with("view-offset");
    let moved_offset = ui.data_mut(|data| data.remove_temp::<f32>(offset_memory));
    // While the live page has the keyboard the conversation stays where the person has it,
    // whatever arrives; once the view is scrolled to the end it follows again.
    let page_has_focus = inline.is_some() && inline_page_has_focus(ui.ctx());
    let selection = (!bodies.web).then(|| selection::ScrollHold::new(ui, transcript_id, area));
    let follow = !was_moved && !page_has_focus;
    let mut scroll = egui::ScrollArea::vertical()
        .id_salt(salt)
        .stick_to_bottom(follow && !selection.as_ref().is_some_and(selection::ScrollHold::held))
        .auto_shrink([false, false]);
    if jump {
        // Like entering another layout at the end, let egui clamp to this
        // pass's extent, not a prior estimate of the virtualized rows.
        scroll = scroll.vertical_scroll_offset(1.0e7);
    } else if let Some(offset) = moved_offset {
        scroll = scroll.vertical_scroll_offset(offset);
    } else if let Some(carried) = &switched {
        // An area that was used before keeps its old offset: start from the top, where the
        // anchored message is then moved to its place, or from the end.
        scroll = if carried.at_end {
            scroll.vertical_scroll_offset(1.0e7)
        } else {
            scroll.stick_to_bottom(false).vertical_scroll_offset(0.0)
        };
    }
    let coarse_web = web_shell::coarse_pointer(ui.ctx());
    let drag_memory = transcript_id.with("drag-viewport");
    let previous_scroll = coarse_web
        .then(|| ui.data(|data| data.get_temp::<(egui::Id, f32, f32)>(drag_memory)))
        .flatten();
    let stable_layout = !data_changed && moved_offset.is_none() && switched.is_none();
    let scroll_style = if coarse_web {
        // Hit testing uses the previous pass's widgets. Waiting for egui's
        // first touch leaves no drag target for that first press.
        scroll = scroll.scroll_source(egui::scroll_area::ScrollSource {
            drag: egui::scroll_area::DragScroll::Always,
            ..Default::default()
        });
        let style = ui.style().clone();
        let (stop_native, coast_offset, _) =
            touch_scroll::prepare(ui, transcript_id, area, previous_scroll, stable_layout);
        ui.spacing_mut().scroll.kinetic.decay_time = if stop_native {
            0.0
        } else {
            egui::style::KineticScrollStyle::default().decay_time
        };
        if let Some(offset) = coast_offset {
            // An inward coast can leave the bottom even if the drag ended right on it.
            // ScrollArea reestablishes sticking when the resulting offset is at the end.
            scroll = scroll.stick_to_bottom(false).vertical_scroll_offset(offset);
        }
        Some(style)
    } else {
        None
    };
    // egui 0.38 integrates a drag before drawing, but passes the old rectangle
    // to the contents. Place the contents at the same in-bounds offset that
    // egui is about to store; the area still owns the drag and release velocity.
    let drag =
        stable_layout
            .then_some(previous_scroll)
            .flatten()
            .and_then(|(id, previous, max)| {
                // Match ScrollArea's background drag, not the scrollbar or a
                // draggable widget nested in the transcript.
                ui.ctx().is_being_dragged(id.with("area")).then(|| {
                    let delta = ui.input(|i| {
                        if i.raw.events.iter().any(|event| {
                            matches!(
                                event,
                                egui::Event::Touch {
                                    phase: egui::TouchPhase::Move,
                                    ..
                                }
                            )
                        }) {
                            i.pointer.delta().y
                        } else {
                            0.0
                        }
                    });
                    (delta, previous, max)
                })
            });
    let mut units = window::Layout::new(ui, transcript_id, &mut view);
    let find_mode = transcript_id.with("window-find-mode");
    let mode_changed = ui.data_mut(|data| {
        let previous = data.get_temp::<bool>(find_mode);
        data.insert_temp(find_mode, find.is_some());
        previous.is_some_and(|was| was != find.is_some())
    });
    let mut layout_offset = 0.0;
    let output = scroll.show_viewport(ui, |container, mut viewport| {
        // Only the transcript itself coasts, not nested scroll areas.
        if let Some(style) = &scroll_style {
            container.set_style(style.clone());
        }
        let mut child;
        let mut shift = egui::Vec2::ZERO;
        let ui = if coarse_web {
            if let Some((delta, _, max)) =
                drag.filter(|(delta, previous, _)| *delta != 0.0 && viewport.min.y == *previous)
            {
                let new_offset = (viewport.min.y - delta).clamp(0.0, max);
                shift.y = ((area.min.y - new_offset) * container.pixels_per_point()).round()
                    / container.pixels_per_point()
                    - container.max_rect().min.y;
                viewport = viewport.translate(egui::vec2(0.0, new_offset - viewport.min.y));
            }
            child = container.new_child(
                egui::UiBuilder::new()
                    .id_salt("transcript-drag-content")
                    .max_rect(container.max_rect().translate(shift)),
            );
            &mut child
        } else {
            &mut *container
        };
        layout_offset = viewport.min.y;
        view.origin = ui.cursor().min.y;
        view.top = ui.clip_rect().min.y;
        #[cfg(test)]
        {
            view.bottom = ui.clip_rect().max.y;
        }
        let visible = viewport.translate(egui::vec2(0.0, view.origin)).y_range();
        let rows = |ui: &mut Ui| {
            units.start_window(
                ui,
                window::WindowInputs {
                    transcript_id,
                    cache,
                    scope,
                    visible,
                    workspace: base,
                    forced_all: find.is_some(),
                },
            );
            let shown_in = match scope {
                Scope::Thread(thread) | Scope::Run { thread, .. } => thread,
            };
            let items = items_with(
                &messages,
                |message| {
                    footers
                        .as_ref()
                        .is_some_and(|footers| footers.wants(message))
                },
                |message| {
                    discord_rows::intake::handed_of(cache, message, shown_in.as_str()).is_some()
                },
                |message| {
                    discord_rows::unplaced_candidate_notice(cache, message, shown_in.as_str())
                },
            );
            units.draw(ui, transcript_id.with("head-unit"), &mut view, |ui, _| {
                ui.add_space(SP_2);
                if older.is_some_and(Option::is_some) {
                    if older_failed {
                        ui.horizontal(|ui| {
                            ui.label(muted("Could not read earlier messages"));
                            // A run whose newest page failed has the Retry of that notice, which
                            // reads the same page.
                            if rereading {
                                ui.add(egui::Spinner::new().size(14.0));
                            } else if !failed && ui.add(ghost("Retry")).clicked() {
                                effects.extend(retry_earlier());
                            }
                        });
                    } else {
                        let (row, _) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), OLDER_ROW_HEIGHT),
                            egui::Sense::hover(),
                        );
                        near_top = ui.is_rect_visible(row);
                        if loading {
                            let spinner =
                                egui::Rect::from_center_size(row.center(), egui::vec2(16.0, 16.0));
                            ui.put(spinner, egui::Spinner::new().size(16.0));
                        }
                    }
                }
                if failed {
                    ui.horizontal(|ui| {
                        ui.label(muted("Could not read this run's history"));
                        if cache.older_loading(older_id) {
                            ui.add(egui::Spinner::new().size(14.0));
                        } else if ui.add(ghost("Retry")).clicked() {
                            effects.extend(read(false));
                        }
                    });
                }
                branching::inheritance_status(ui, &inherited, effects);
                if !read_only && items.is_empty() && previews.is_empty() && compactions.is_empty() {
                    empty(ui);
                }
            });
            for item in items {
                let id = item.unit_id(transcript_id);
                #[cfg(any(test, feature = "transcript-bench"))]
                units.next_is(ui, transcript_id, &item);
                match item {
                    Item::Message(message) => {
                        // Inherited rows come from a different history projection.
                        let version = (&message.thread == shown_in)
                            .then(|| window::Version::of(cache, revisions, message))
                            .flatten();
                        // Use the message's existing scope instead of adding
                        // another container to every message's AccessKit tree.
                        units.message(ui, id, version, &mut view, |ui, view, scope| {
                            let top = ui.cursor().min.y;
                            let marked = Row {
                                transcript_id,
                                base,
                                chips,
                                find,
                                viewport: area.height(),
                                shown_in,
                                inline,
                            };
                            message_row(ui, scope, &mut bodies, cache, marked, message, effects);
                            view.visit(message_key(message), top, ui.cursor().min.y, true);
                            // The lines of inputs that follow each other read as one list.
                            if message.role != MessageRole::AgentInput {
                                ui.add_space(SP_2);
                            }
                        });
                    }
                    Item::Tools { rows, folded } => {
                        units.draw(ui, id, &mut view, |ui, view| {
                            let mut env = cards::Env {
                                transcript_id,
                                bodies: &mut bodies,
                                cache,
                                polls: &polls,
                                chips,
                                effects,
                            };
                            if folded {
                                tool_group(ui, &mut env, &rows, view);
                            } else {
                                cards::rows(ui, &mut env, &rows, view);
                            }
                            ui.add_space(SP_1);
                        });
                    }
                    Item::Inputs(rows) => {
                        units.draw(ui, id, &mut view, |ui, view| {
                            let mut env = cards::Env {
                                transcript_id,
                                bodies: &mut bodies,
                                cache,
                                polls: &polls,
                                chips,
                                effects,
                            };
                            agent_inputs::group(ui, &mut env, &rows, view);
                        });
                    }
                    Item::Footer(boundary) => {
                        units.draw(ui, id, &mut view, |ui, _| {
                            if let Some(footers) = &footers {
                                footers.draw(ui, boundary, effects);
                            }
                            ui.add_space(SP_2);
                        });
                    }
                }
            }
            units.draw(
                ui,
                transcript_id.with("live-unit"),
                &mut view,
                |ui, view| {
                    if !live.is_empty() {
                        let mut env = cards::Env {
                            transcript_id,
                            bodies: &mut bodies,
                            cache,
                            polls: &polls,
                            chips,
                            effects,
                        };
                        let now = cache.live_tools.now();
                        ticking = cards::live(ui, &mut env, &live, now, view);
                        ui.add_space(SP_1);
                    }
                    if !compactions.is_empty() {
                        let now = cache.live_compactions.now();
                        ticking |= compaction::live(ui, &compactions, now, view);
                    }
                    composing::rows(ui, &previews, find);
                },
            );
        };

        if read_only {
            // Leave the scroll area and the current-cut cards interactive, but
            // suppress actions from the rows, including an already-open link menu.
            let commands_before = ui.ctx().output(|out| out.commands.len());
            ui.add_enabled_ui(false, rows);
            effects.truncate(effects_before);
            ui.ctx()
                .output_mut(|out| out.commands.truncate(commands_before));
        } else if matches!(scope, Scope::Thread(_)) {
            ui.add_enabled_ui(true, rows);
        } else {
            rows(ui);
        }
        units.end_rows(ui);
        units.draw(ui, transcript_id.with("cards-unit"), &mut view, |ui, _| {
            cards(ui, effects);
            ui.add_space(SP_2);
        });
        if coarse_web {
            // ScrollArea measures in its original coordinates. The child and
            // its clip/hit targets are already in the coordinates being drawn.
            let extent = ui.min_rect().translate(-shift);
            container.advance_cursor_after_rect(extent);
        }
    });
    if let Some(style) = scroll_style {
        ui.set_style(style);
    }
    let relaid = units.store(ui, &mut view, output.content_size.y) || mode_changed;
    if ticking && !read_only {
        let time = ui.input(|input| input.time);
        ui.ctx()
            .request_repaint_after(live_tick_delay(web_layout.is_some(), time));
    }
    let max_offset = (output.content_size.y - output.inner_rect.height()).max(0.0);
    if coarse_web {
        let offset = output.state.unclamped_offset().y;
        ui.data_mut(|data| data.insert_temp(drag_memory, (output.id, offset, max_offset)));
    }
    let laid_out_at = output.inner_rect.min.y - view.origin;
    let can_retry = ui.ctx().current_pass_index() + 1 < ui.ctx().options(|o| o.max_passes.get());
    let realign_window =
        relaid && can_retry && was_above_end && !find.is_some_and(FindFrame::revealed);
    let mut window_shift = false;
    let shift = match (&view.previous, view.moved_to) {
        _ if jump => 0.0,
        (Some((_, was)), Some(now)) if data_changed && (now - was).abs() > 0.5 => now - was,
        (Some((_, was)), Some(now))
            if realign_window && (now - was).abs() > 0.5 / ui.pixels_per_point() =>
        {
            window_shift = true;
            now - was
        }
        _ => 0.0,
    };
    let selection_offset = selection.and_then(|selection| {
        selection.finish(
            ui,
            &output,
            layout_offset,
            follow && !read_only,
            was_above_end,
            max_offset,
        )
    });
    let shifted = shift != 0.0 && selection_offset.is_none();
    // A held-to-the-end view that this pass laid out away from the end is laid out again now (the
    // content came or went in this frame), instead of one frame later. A first or an offset-moving
    // pass is already redone, and a held display is not followed.
    if !read_only && before.is_some() && !shifted && selection_offset.is_none() {
        // The Web compares physical pixels at fractional DPR. Do not reconstruct the
        // offset from rounded screen coordinates for that comparison.
        follow_end::settle(
            ui,
            &output,
            if bodies.web {
                layout_offset
            } else {
                laid_out_at
            },
        );
    }
    // Whether the view was above the end it is held to, as the person left it (what a pass that
    // moves the offset sets is where the move puts it, not what egui clamped it to).
    let mut above_end = output.state.unclamped_offset().y + 0.5 < max_offset;
    if shifted {
        let state_offset = output.state.unclamped_offset().y;
        // egui has already pulled the offset back to the new content's end when the content got
        // shorter than the view was scrolled for. The move starts from where the view was laid
        // out; the range is egui's to hold on the next pass, by what the content is then.
        let held_to_end = state_offset >= max_offset;
        let from = if held_to_end {
            state_offset.max(laid_out_at)
        } else {
            state_offset
        };
        // A reuse-only correction must not render a pass beyond the content
        // just measured. The existing data-change route remains unchanged.
        let new_offset = if window_shift {
            (from + shift).clamp(0.0, max_offset)
        } else {
            (from + shift).max(0.0)
        };
        ui.data_mut(|data| data.insert_temp(offset_memory, new_offset));
        // A view that was following the end keeps following it: only one the person had left
        // above the end is kept off it.
        let left_the_end = held_to_end && was_above_end && new_offset < max_offset;
        above_end = if held_to_end {
            left_the_end
        } else {
            new_offset < max_offset
        };
        ui.data_mut(|data| data.insert_temp(moved, left_the_end));
        ui.ctx()
            .request_discard("keep the messages in view in place");
    } else if let Some(offset) = selection_offset {
        ui.data_mut(|data| data.insert_temp(offset_memory, offset));
        above_end = offset + 0.5 < max_offset;
        ui.ctx().request_discard("keep the selected text in place");
        if !ui.ctx().will_discard() {
            ui.ctx().request_repaint();
        }
    }
    ui.data_mut(|data| data.insert_temp(above_end_memory, above_end));
    if let (Some(mut notice), Scope::Thread(thread)) = (notice, scope) {
        let newest = messages.iter().rev().find(|message| {
            &message.thread == thread
                && matches!(message.role, MessageRole::User | MessageRole::Assistant)
        });
        if let Some(newest) = newest {
            let latest = (newest.run.clone(), newest.index);
            if !above_end || notice.seen.is_none() {
                notice.seen = Some(latest);
            } else if notice
                .seen
                .as_ref()
                .is_some_and(|(run, index)| run != &latest.0 || *index < latest.1)
                && output.inner_rect.height() >= TOUCH_TARGET
            {
                // Overlay instead of reserving space: the notice must not move the
                // message the reader is looking at, including on a narrow screen.
                let rect = egui::Rect::from_center_size(
                    output.inner_rect.center_bottom() - egui::vec2(0.0, TOUCH_TARGET * 0.5),
                    egui::vec2(output.inner_rect.width().min(152.0), TOUCH_TARGET),
                );
                if ui
                    .place(rect, egui::Button::new("New messages ↓"))
                    .clicked()
                {
                    notice.jump = true;
                    ui.ctx().request_repaint();
                }
            }
        }
        ui.data_mut(|data| data.insert_temp(notice_id, notice));
    }
    if let Some(compact) = web_layout
        && !shifted
    {
        let anchor = view
            .first
            .clone()
            .or_else(|| view.spanning.clone())
            .map(|(key, y)| (key, y - output.state.unclamped_offset().y));
        ui.data_mut(|data| {
            data.insert_temp(
                carry_id,
                WebCarry {
                    compact,
                    anchor,
                    at_end: !above_end,
                },
            );
        });
    }
    ui.data_mut(|data| data.insert_temp(memory, (view.first.or(view.spanning), shown)));
    let touched = ui.input(|input| {
        input
            .pointer
            .hover_pos()
            .is_some_and(|at| area.contains(at))
            && (input.pointer.any_down()
                || input
                    .raw
                    .events
                    .iter()
                    .any(|event| matches!(event, egui::Event::MouseWheel { .. }))
                || input.smooth_scroll_delta != egui::Vec2::ZERO)
    });
    let held = find.is_some_and(FindFrame::revealed) || (held_before && !touched && !jump);
    ui.data_mut(|data| data.insert_temp(hold, held));
    let rerun = ui.ctx().will_discard();
    // The first frame of an area is laid out at the top before it follows the newest
    // message, so it only measures; a page is read from the next frame on.
    if before.is_none() || shifted {
        // What is in view in a frame that is only measured, or thrown away for its offset,
        // is not what the person sees: the next frame asks for what is.
        shell_output::drop_reads(effects, effects_before);
        if !bodies.web || !rerun {
            ui.ctx().request_repaint();
        }
    } else if rerun {
        // A pass that is drawn again (the end of a followed area was settled in it): what it
        // would read is read from the pass that is shown, which asks for it again.
        shell_output::drop_reads(effects, effects_before);
    } else if !read_only && near_top && !loading && !older_failed && !held {
        effects.extend(load_earlier());
    }
    if !read_only {
        // An empty transcript can already have layout memory, but the first
        // populated frame was still laid out before egui followed the end.
        let following_first_rows =
            bodies.web && view.previous.is_none() && !above_end && max_offset - laid_out_at > 0.5;
        if following_first_rows && !rerun {
            ui.ctx().request_repaint();
        } else if before.is_some() && !shifted && !rerun && !bodies.pending.is_empty() {
            effects.push(Effect::ReadWebBodies(bodies.pending));
        }
        *requested_bodies = bodies.requested;
    }
    read_image::show_enlarged(ui.ctx(), transcript_id);
}

/// A run of one run's tool calls folds under one header once the same run's next message, the
/// agent's reply or the person's, is committed, as the embedded workbench folds a turn's tool
/// calls; until then (the agent still works) each stays in sight. Reasoning, notices and
/// errors between two calls belong to the run, and neither ends it.
#[derive(Debug, PartialEq, Eq)]
enum Item<'a> {
    Message(&'a CommittedMessage),
    /// The footer of the completed turn this boundary row ends, where it offers branching.
    Footer(&'a CommittedMessage),
    Tools {
        /// Tool calls, and the asides committed between them.
        rows: Vec<&'a CommittedMessage>,
        folded: bool,
    },
    /// Consecutive lane notifications of one run, also when there is only one: another that
    /// follows it joins it without giving it another place.
    Inputs(Vec<&'a CommittedMessage>),
}

impl Item<'_> {
    fn unit_id(&self, transcript: egui::Id) -> egui::Id {
        let (kind, row) = match self {
            Self::Message(row) => ("message-unit", *row),
            Self::Footer(row) => ("footer-unit", *row),
            Self::Tools { rows, folded: true } => ("folded-tools-unit", rows[rows.len() - 1]),
            Self::Tools {
                rows,
                folded: false,
            } => ("tools-unit", rows[0]),
            Self::Inputs(rows) => ("inputs-unit", rows[0]),
        };
        transcript.with((kind, row.run.as_str(), row.index.get()))
    }
}

/// What the messages shown and the row above them are made of: it differs between two
/// frames when messages came or went, or a body was read.
fn data_fingerprint(
    cache: &Cache,
    polls: &shell_output::Polls,
    (messages, revisions): (&[&CommittedMessage], Option<&super::cache::RowRevisions>),
    live: &[&LiveTool],
    compactions: &[&LiveCompaction],
    older_row: (bool, bool),
    viewport: f32,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    older_row.hash(&mut hasher);
    // A picture frame is as high as the view allows: a view that changes size changes heights.
    (viewport.round() as i64).hash(&mut hasher);
    // A call that finishes closes and one that is recorded is replaced: both change heights.
    for live in live {
        cards::live_key(live).hash(&mut hasher);
        live.running().hash(&mut hasher);
        shell_output::live_presence(cache, polls, live).hash(&mut hasher);
        if let Some(MessageContent::Body(body)) = &live.tool.input {
            cache
                .bodies
                .get(body.body_id.as_str())
                .map(String::len)
                .hash(&mut hasher);
        }
    }
    // A card that ends or takes a new text changes its height.
    for card in compactions {
        card.run.as_str().hash(&mut hasher);
        card.operation.hash(&mut hasher);
        card.phase.hash_shape(&mut hasher);
    }
    for message in messages {
        message.run.as_str().hash(&mut hasher);

        message.index.get().hash(&mut hasher);
        revisions
            .and_then(|rows| rows.get(message))
            .hash(&mut hasher);
        shell_output::row_presence(cache, polls, message).hash(&mut hasher);
        if let Some(presentation) = &message.presentation {
            artifacts::fingerprint(presentation, &mut hasher);
        }
        artifacts::image_layout(cache, message, &mut hasher);
        let contents = [Some(&message.content)].into_iter().chain(
            message
                .tool
                .iter()
                .flat_map(|tool| [tool.input.as_ref(), tool.detail.as_ref()]),
        );
        for content in contents.flatten() {
            match content {
                MessageContent::Inline { text } => text.len().hash(&mut hasher),
                MessageContent::Body(body) => cache
                    .body_revision(body.body_id.as_str())
                    .or_else(|| {
                        cache
                            .bodies
                            .get(body.body_id.as_str())
                            .map(|body| body.len() as u64)
                    })
                    .hash(&mut hasher),
            }
        }
    }
    hasher.finish()
}

pub(super) fn message_key(message: &CommittedMessage) -> String {
    format!("{}/{:?}", message.run, message.index)
}

#[derive(Clone, Default)]
struct NewMessages {
    seen: Option<(RunId, workbench_protocol::wire::Sequence)>,
    jump: bool,
}

/// Where a conversation was read on the Web, for the other layout to start from.
#[derive(Clone)]
struct WebCarry {
    /// The layout it was read in.
    compact: bool,
    /// The message in view and where it stood from the top of the view.
    anchor: Option<(String, f32)>,
    /// The view followed the newest message.
    at_end: bool,
}

/// Finds, frame by frame, the message the view is anchored on: where the one anchored
/// last frame sits in the content now, and which one to anchor on next.
#[derive(Default)]
struct ViewAnchor {
    /// The content's top, and the top of the view, in screen coordinates.
    origin: f32,
    top: f32,
    #[cfg(test)]
    bottom: f32,
    previous: Option<(String, f32)>,
    moved_to: Option<f32>,
    first: Option<(String, f32)>,
    spanning: Option<(String, f32)>,
    unit_top: Option<f32>,
    visits: Vec<window::Visit>,
}

impl ViewAnchor {
    /// A message drawn from `top` to `bottom`, or the header of a group of tool outputs.
    /// An open group's header is only looked for, not chosen: what is read is below it.
    fn visit(&mut self, key: String, top: f32, bottom: f32, chosen: bool) {
        self.visit_replacing(key, &[], top, bottom, chosen);
    }

    /// Like [`Self::visit`], for a drawing that replaces others: a committed call that
    /// replaces the live card of the same call, or the header of a group that closed over the
    /// calls it holds. An anchor kept on any of `replaced` moves to this one. A call's row
    /// keeps its index and place among the rows; only the anchor's name is carried over.
    fn visit_replacing(
        &mut self,
        key: String,
        replaced: &[String],
        top: f32,
        bottom: f32,
        chosen: bool,
    ) {
        self.observe(&key, replaced, top, bottom, chosen);
        if let Some(unit_top) = self.unit_top {
            self.visits.push(window::Visit {
                key,
                replaced: replaced.to_vec(),
                top: top - unit_top,
                bottom: bottom - unit_top,
                chosen,
            });
        }
    }

    fn observe(&mut self, key: &str, replaced: &[String], top: f32, bottom: f32, chosen: bool) {
        let y = top - self.origin;
        let was_here = |was: &String| *was == key || replaced.contains(was);
        if self.previous.as_ref().is_some_and(|(was, _)| was_here(was)) {
            self.moved_to = Some(y);
        }
        if !chosen {
            return;
        }
        if self.first.is_none() && top >= self.top {
            self.first = Some((key.to_owned(), y));
        } else if top < self.top && bottom > self.top {
            self.spanning = Some((key.to_owned(), y));
        }
    }
}

/// Whether this view draws `message`: a tool call always has a card, so does a presentation
/// even without artifacts, and a note without text is nothing to show.
fn drawn(message: &CommittedMessage) -> bool {
    match message.role {
        MessageRole::User | MessageRole::Assistant => true,
        MessageRole::Tool => message.tool.is_some(),
        MessageRole::Artifacts => message.presentation.is_some(),
        MessageRole::TurnBoundary => false,
        MessageRole::Compaction => message.compaction.is_some(),
        MessageRole::Reminder => message.reminder.is_some(),
        MessageRole::AgentInput => message.agent_input.is_some(),
        MessageRole::Reasoning | MessageRole::Notice | MessageRole::Error => {
            !matches!(&message.content, MessageContent::Inline { text } if text.is_empty())
        }
    }
}

/// A card a run shows between its tool calls; it does not end the run's turn.
fn is_run_card(message: &CommittedMessage) -> bool {
    matches!(
        message.role,
        MessageRole::Artifacts | MessageRole::Compaction | MessageRole::AgentInput
    ) || discord_rows::report_of(message).is_some()
        || discord_rows::intake::proposal_of(message).is_some()
        || discord_rows::intake::report_of(message).is_some()
        || discord_rows::candidate_notice_of(message).is_some()
}

fn is_aside(message: &CommittedMessage) -> bool {
    matches!(
        message.role,
        MessageRole::Reasoning | MessageRole::Notice | MessageRole::Error
    ) && discord_rows::intake::report_of(message).is_none()
        && discord_rows::candidate_notice_of(message).is_none()
}

#[cfg(test)]
fn items<'a>(history: &[&'a CommittedMessage]) -> Vec<Item<'a>> {
    items_with(history, |_| false, |_| false, |_| false)
}

/// [`items`], and a footer in place of each boundary row `footer` accepts: a boundary row is
/// metadata that is never drawn as a message. A call `alone` accepts stands as a row of its own,
/// like the record of what became of a Discord post, instead of joining its group.
/// A message `hidden` accepts is not shown at all.
fn items_with<'a>(
    history: &[&'a CommittedMessage],
    footer: impl Fn(&CommittedMessage) -> bool,
    alone: impl Fn(&CommittedMessage) -> bool,
    hidden: impl Fn(&CommittedMessage) -> bool,
) -> Vec<Item<'a>> {
    let mut items: Vec<Item<'a>> = Vec::new();
    // Asides after a run's last call: they join its group when another call follows, and
    // stand on their own after it otherwise.
    let mut trailing: Vec<&'a CommittedMessage> = Vec::new();
    for message in history
        .iter()
        .copied()
        .filter(|message| (drawn(message) && !hidden(message)) || footer(message))
    {
        let open_run =
            matches!(items.last(), Some(Item::Tools { rows, .. }) if rows[0].run == message.run);
        match message.role {
            // The record of what became of a Discord post is a row of its own, not a call of a group;
            // like a card its run shows between its calls, it does not end the run's turn.
            MessageRole::Tool if discord_rows::report_of(message).is_some() || alone(message) => {
                items.extend(trailing.drain(..).map(Item::Message));
                items.push(Item::Message(message));
            }
            MessageRole::Tool if open_run => {
                if let Some(Item::Tools { rows, .. }) = items.last_mut() {
                    rows.append(&mut trailing);
                    rows.push(message);
                }
            }
            MessageRole::Tool => {
                items.extend(trailing.drain(..).map(Item::Message));
                items.push(Item::Tools {
                    rows: vec![message],
                    folded: false,
                });
            }
            MessageRole::TurnBoundary => {
                items.extend(trailing.drain(..).map(Item::Message));
                items.push(Item::Footer(message));
            }
            _ if is_aside(message) && open_run => trailing.push(message),
            MessageRole::AgentInput if agent_inputs::is_grouped(message) => {
                items.extend(trailing.drain(..).map(Item::Message));
                match items.last_mut() {
                    Some(Item::Inputs(rows)) if rows[0].run == message.run => rows.push(message),
                    _ => items.push(Item::Inputs(vec![message])),
                }
            }
            MessageRole::Assistant | MessageRole::User => {
                // The cards its run showed between its calls do not end its turn: the groups
                // on either side of them fold with the message.
                let mut group = items.len();
                while group > 0 {
                    match &items[group - 1] {
                        Item::Message(card) if is_run_card(card) && card.run == message.run => {
                            group -= 1;
                        }
                        Item::Inputs(rows) if rows[0].run == message.run => group -= 1,
                        _ => break,
                    }
                }
                let tools_at = group.checked_sub(1).filter(|&at| {
                    matches!(&items[at], Item::Tools { rows, .. } if rows[0].run == message.run)
                });
                items.extend(trailing.drain(..).map(Item::Message));
                if let Some(at) = tools_at {
                    let mut at = at + 1;
                    while at > 0 {
                        at -= 1;
                        match &mut items[at] {
                            Item::Tools { rows, folded } if rows[0].run == message.run => {
                                *folded = true;
                            }
                            Item::Message(card) if is_run_card(card) && card.run == message.run => {
                            }
                            Item::Inputs(rows) if rows[0].run == message.run => {}
                            _ => break,
                        }
                    }
                }
                items.push(Item::Message(message));
            }
            _ => {
                items.extend(trailing.drain(..).map(Item::Message));
                items.push(Item::Message(message));
            }
        }
    }
    items.extend(trailing.drain(..).map(Item::Message));
    items
}

/// Native issues reads as it lays out each row. Web stages automatic reads
/// until the transcript knows the pass won't be replaced to restore its offset.
struct BodyReads {
    requested: BTreeSet<String>,
    web: bool,
    pending: Vec<BodyId>,
}

fn message_text<'a>(
    ui: &mut Ui,
    bodies: &mut BodyReads,
    cache: &'a Cache,
    message: &'a CommittedMessage,
    effects: &mut Vec<Effect>,
    searching: bool,
) -> Option<&'a str> {
    content_text_when(
        ui,
        bodies,
        cache,
        &message.content,
        effects,
        bodies.web && !searching,
    )
}

/// The text of `content`: inline, or its body once read. On Web, only visible
/// placeholders request a read, except for searchable messages during Find.
fn content_text<'a>(
    ui: &mut Ui,
    bodies: &mut BodyReads,
    cache: &'a Cache,
    content: &'a MessageContent,
    effects: &mut Vec<Effect>,
) -> Option<&'a str> {
    content_text_when(ui, bodies, cache, content, effects, bodies.web)
}

/// [`content_text`], and with `in_view_only` the body is asked for only once the line that
/// stands for it (the one laid out while it is unread) is in view: a text out of view keeps
/// that line without being read.
fn content_text_when<'a>(
    ui: &mut Ui,
    bodies: &mut BodyReads,
    cache: &'a Cache,
    content: &'a MessageContent,
    effects: &mut Vec<Effect>,
    in_view_only: bool,
) -> Option<&'a str> {
    match content {
        MessageContent::Inline { text } => Some(text),
        MessageContent::Body(body) => {
            if let Some(text) = cache.bodies.get(body.body_id.as_str()) {
                return Some(text);
            }
            let line = ui.horizontal(|ui| {
                ui.label(muted(format!(
                    "Loading message ({})",
                    byte_size(body.total_bytes.get())
                )));
                if ui.add(ghost("Retry")).clicked() {
                    effects.push(Effect::send(Action::Body(body.body_id.clone())));
                }
            });
            if (!in_view_only || ui.is_rect_visible(line.response.rect))
                && !crate::core_client::reads_held(ui.ctx())
            {
                if bodies.web {
                    if cache.wants_web_body(body.body_id.as_str()) {
                        bodies.pending.push(body.body_id.clone());
                    }
                } else if bodies.requested.insert(body.body_id.to_string()) {
                    effects.push(Effect::send(Action::Body(body.body_id.clone())));
                }
            }
            None
        }
    }
}

pub(super) fn byte_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} bytes")
    }
}

/// What a message row is drawn with besides its message.
#[derive(Clone, Copy)]
struct Row<'a> {
    transcript_id: egui::Id,
    base: Option<&'a Path>,
    chips: Option<&'a PullRequestChips<'a>>,
    find: Option<&'a FindFrame>,
    inline: Option<InlineHost<'a>>,
    /// The height of the area the transcript is shown in.
    viewport: f32,
    /// The conversation shown, which a card committed to another (inherited) is not.
    shown_in: &'a ThreadId,
}

fn message_row(
    ui: &mut Ui,
    scope: Option<egui::Id>,
    bodies: &mut BodyReads,
    cache: &Cache,
    Row {
        transcript_id,
        base,
        chips,
        find,
        inline,
        viewport,
        shown_in,
    }: Row<'_>,
    message: &CommittedMessage,
    effects: &mut Vec<Effect>,
) {
    let builder = match scope {
        Some(id) => egui::UiBuilder::new().scope_id(id),
        // The unwrapped test path retains the original message-row layout.
        None => {
            egui::UiBuilder::new().id_salt(("message", message.run.as_str(), message.index.get()))
        }
    };
    ui.scope_builder(builder, |ui| match message.role {
        MessageRole::User => {
            if let Some(text) = message_text(ui, bodies, cache, message, effects, find.is_some()) {
                let marker = find.map(|find| find.marker(message_key(message)));
                let marks = marker
                    .as_ref()
                    .map(|marker| |piece: TextPiece<'_>| marker.marks(piece));
                user_bubble(ui, text, &[], marks.as_ref().map(|m| m as &TextMarksFn<'_>));
                copy_for_touch(ui, text);
            }
        }
        MessageRole::Assistant => {
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(SP_1 as i8, SP_1 as i8))
                .show(ui, |ui| {
                    if let Some(text) =
                        message_text(ui, bodies, cache, message, effects, find.is_some())
                    {
                        let marker = find.map(|find| find.marker(message_key(message)));
                        let marks = marker
                            .as_ref()
                            .map(|marker| |piece: TextPiece<'_>| marker.marks(piece));
                        explain::owned(ui, message, |ui| {
                            render_conversation_markdown(
                                ui,
                                text,
                                &format!("msg-{}-{}", message.run, message.index.get()),
                                base,
                                marks.as_ref().map(|m| m as &TextMarksFn<'_>),
                                &|thread| cache.threads.contains_key(thread),
                            );
                        });
                        copy_for_touch(ui, text);
                    }
                });
        }
        // A tool call is drawn as part of its group, except the record of what became of a
        // Discord post and the intake's hand-off of one, which stand where they were made.
        MessageRole::Tool => {
            if let Some(report) = discord_rows::report_of(message) {
                discord_rows::report_row(ui, report);
            } else if let Some(handed) =
                discord_rows::intake::handed_of(cache, message, shown_in.as_str())
            {
                discord_rows::intake::handed_row(ui, &handed);
            }
        }
        MessageRole::TurnBoundary => {}
        MessageRole::Compaction => {
            let mut env = cards::Env {
                transcript_id,
                bodies,
                cache,
                polls: &shell_output::Polls::default(),
                chips,
                effects,
            };
            compaction::card(ui, &mut env, message);
        }
        MessageRole::Reminder => super::reminders::card(ui, message, effects),
        MessageRole::AgentInput => {
            let mut env = cards::Env {
                transcript_id,
                bodies,
                cache,
                polls: &shell_output::Polls::default(),
                chips,
                effects,
            };
            agent_inputs::row(ui, &mut env, message);
        }
        MessageRole::Artifacts => {
            let mut env = cards::Env {
                transcript_id,
                bodies,
                cache,
                polls: &shell_output::Polls::default(),
                chips,
                effects,
            };
            artifacts::card(ui, &mut env, message, shown_in, viewport, inline);
        }
        MessageRole::Notice if discord_rows::candidate_notice_of(message).is_some() => {
            if let Some(card) = discord_rows::card_for(cache, message, shown_in.as_str()) {
                discord_rows::post_row(ui, cache, &card, effects);
            }
        }
        MessageRole::Notice if discord_rows::intake::report_of(message).is_some() => {
            if let Some((conversation, outcome)) = discord_rows::intake::report_of(message) {
                discord_rows::intake::report_row(ui, conversation, outcome);
            }
        }
        MessageRole::Reasoning | MessageRole::Notice | MessageRole::Error => {
            let mut env = cards::Env {
                transcript_id,
                bodies,
                cache,
                polls: &shell_output::Polls::default(),
                chips,
                effects,
            };
            cards::aside(ui, &mut env, message);
        }
    });
}

/// What a finger has instead of selecting a message's text: its text goes to the clipboard.
/// Drawn only where the pointer is a finger (the Web on a touch screen), where dragging over
/// text scrolls instead of selecting.
fn copy_for_touch(ui: &mut Ui, text: &str) {
    if !crate::core_client::web_shell::coarse_pointer(ui.ctx()) {
        return;
    }
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let copy = ghost(icons::with_icon(icons::COPY, "Copy"))
            .min_size(egui::vec2(TOUCH_TARGET, ROW_COMPACT));
        if ui.add(copy).clicked() {
            ui.ctx().copy_text(text.to_owned());
        }
    });
}

/// The header of a folded run of tool calls, closed until the person opens it, as the
/// embedded workbench draws its tool-call groups.
fn tool_group(
    ui: &mut Ui,
    env: &mut cards::Env<'_, '_>,
    rows: &[&CommittedMessage],
    view: &mut ViewAnchor,
) {
    // Keyed by the last one: older rows put in front do not change it.
    let last = rows[rows.len() - 1];
    let id = env
        .transcript_id
        .with(("tools-open", last.run.as_str(), last.index.get()));
    let tools = || rows.iter().filter_map(|row| row.tool.as_ref());
    let count = tools().count();
    let mut title = if count == 1 {
        "1 tool call".to_owned()
    } else {
        format!("{count} tool calls")
    };
    if tools().any(|tool| tool.status == ToolCallStatus::Failed) {
        title.push_str(", some failed");
    }
    // A group holding a call that started a job still running is open until it is pressed:
    // the job's output is what the person came to see. When a poll takes the output over, the
    // group closes unless the person opened the card of the call that started the job: then it
    // stays open to show what they asked for. The group itself, once pressed, comes first.
    let opened_by_hand = |row: &CommittedMessage| {
        row.tool.as_ref().is_some_and(|tool| {
            ui.data(|data| data.get_temp::<bool>(cards::open_id(&row.run, &tool.call_id)))
                == Some(true)
        })
    };
    let by_default = rows.iter().any(|row| {
        shell_output::row_keeps_open(env.cache, env.polls, row)
            || (shell_output::row_handed_to_poll(env.cache, env.polls, row) && opened_by_hand(row))
    });
    let open = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(by_default));
    let icon = if open {
        icons::CARET_DOWN
    } else {
        icons::CARET_RIGHT
    };
    let top = ui.cursor().min.y;
    let header = compact_controls(ui, (SP_2, FONT_BODY), |ui| {
        ghost_icon_button(ui, icon, &title)
    });
    if header.clicked() {
        ui.data_mut(|data| data.insert_temp(id, !open));
    }
    // The header is not the card of the last call: opening the group must not move it. A group
    // that is closed takes over an anchor that was on one of its calls, as they are not drawn.
    let header = format!("tools {}", message_key(last));
    if open {
        view.visit(header, top, ui.cursor().min.y, false);
        cards::rows(ui, env, rows, view);
    } else {
        cards::visit_group(view, header, rows, top, ui.cursor().min.y);
    }
}

#[cfg(test)]
mod live_tests;

#[cfg(test)]
mod compaction_tests;

#[cfg(test)]
mod tests {
    use super::*;

    // Given: a root run, its child, and a run the cache does not know
    // Then: the thread view keeps the root's and the unknown run's messages only
    #[test]
    fn the_thread_view_keeps_roots_and_unknown_runs_and_drops_children() {
        let mut cache = Cache::default();
        for (id, parent) in [("root", None), ("child", Some("root"))] {
            let run: RunSummary = serde_json::from_value(serde_json::json!({
                "id": id, "thread": "thr", "role": "worker", "phase": "running",
                "revision": "1", "parent_run": parent,
            }))
            .unwrap();
            cache.runs.insert(id.into(), run);
        }
        let message = |run: &str| -> CommittedMessage {
            serde_json::from_value(serde_json::json!({
                "thread": "thr", "run": run, "index": "0", "role": "assistant",
                "content": {"type": "inline", "payload": {"text": "x"}},
            }))
            .unwrap()
        };
        assert!(cache.shows_in_thread(&message("root")));
        assert!(!cache.shows_in_thread(&message("child")));
        assert!(cache.shows_in_thread(&message("gone")));
    }

    pub(super) fn committed(run: &str, index: u64, role: &str, text: &str) -> CommittedMessage {
        serde_json::from_value(serde_json::json!({
            "thread": "thr", "run": run, "index": index.to_string(), "role": role,
            "content": {"type": "inline", "payload": {"text": text}},
        }))
        .unwrap()
    }

    pub(super) fn body(id: &str) -> serde_json::Value {
        serde_json::json!({"type": "body", "payload": {"body_id": id, "total_bytes": "2048"}})
    }

    fn unread(index: u64) -> CommittedMessage {
        CommittedMessage {
            content: serde_json::from_value(body(&format!("body-{index}"))).unwrap(),
            ..committed("r", index, "assistant", "")
        }
    }

    #[test]
    fn web_reads_bodies_from_the_final_view_not_the_measuring_or_anchoring_pass() {
        let ctx = egui::Context::default();
        let mut web = super::super::web_shell::WebShell::default();
        let thread = ThreadId::new("thr").unwrap();
        let mut cache = Cache::default();
        let mut rows: Vec<_> = (200..240)
            .map(|i| committed("r", i, "assistant", &format!("Line {i}")))
            .collect();
        rows[0] = unread(200);
        rows[39] = unread(239);
        let mut requested = BTreeSet::new();
        let mut draw = |cache: &mut Cache| {
            let mut passes = Vec::new();
            let mut causes = Vec::new();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(390.0, 280.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    if ui.ctx().current_pass_index() > 0 {
                        causes.extend(ui.ctx().repaint_causes());
                    }
                    web.begin_frame(ui.ctx(), super::super::web_shell::Layout::Compact);
                    let mut effects = Vec::new();
                    transcript(
                        ui,
                        &mut requested,
                        TranscriptView {
                            cache,
                            scope: Scope::Thread(&thread),
                            base: None,
                            chips: None,
                            branch: None,
                            find: None,
                            inline: None,
                        },
                        |_| {},
                        |_, _| {},
                        &mut effects,
                    );
                    let ids = effects.into_iter().flat_map(|effect| match effect {
                        Effect::ReadWebBodies(ids) => ids,
                        _ => Vec::new(),
                    });
                    passes.push(
                        ids.map(|id| {
                            cache.web_body_queued(id.to_string());
                            id.to_string()
                        })
                        .collect::<Vec<_>>(),
                    );
                },
            );
            output.textures_delta.clear();
            (output.platform_output.num_completed_passes, passes, causes)
        };

        let no_transcript_repaint = |causes: Vec<egui::RepaintCause>| {
            assert!(
                causes.iter().all(|cause| cause.file != file!()),
                "{causes:?}"
            );
        };
        let (_, empty, _) = draw(&mut cache);
        assert!(empty.iter().all(Vec::is_empty), "{empty:?}");
        cache.history.insert("thr".into(), rows);
        let (passes, measured, causes) = draw(&mut cache);
        assert_eq!(passes, 2);
        assert_eq!(measured, [vec![], vec!["body-239"]]);
        no_transcript_repaint(causes);

        // Enough older bodies to fill the entire viewport at its stale offset.
        // Once the anchor is restored, those bodies are all above the viewport.
        cache
            .history
            .get_mut("thr")
            .unwrap()
            .splice(0..0, (0..200).map(unread));
        let (passes, anchored, causes) = draw(&mut cache);
        assert!(passes > 1, "the insertion didn't exercise a discarded pass");
        assert!(anchored.iter().all(Vec::is_empty), "{anchored:?}");
        no_transcript_repaint(causes);
    }

    pub(super) fn inline(text: &str) -> serde_json::Value {
        serde_json::json!({"type": "inline", "payload": {"text": text}})
    }

    /// A tool row with the given call fields on top of a successful `run_js` call.
    pub(super) fn tool_row(
        run: &str,
        index: u64,
        call: serde_json::Value,
        content: serde_json::Value,
    ) -> CommittedMessage {
        let mut tool = serde_json::json!({
            "tool_name": "run_js", "call_id": format!("call-{index}"),
            "input_summary": format!("summary {index}"), "status": "succeeded",
        });
        tool.as_object_mut()
            .unwrap()
            .extend(call.as_object().unwrap().clone());
        serde_json::from_value(serde_json::json!({
            "thread": "thr", "run": run, "index": index.to_string(), "role": "tool",
            "content": content, "tool": tool,
        }))
        .unwrap()
    }

    fn call(run: &str, index: u64) -> CommittedMessage {
        tool_row(run, index, serde_json::json!({}), inline("done"))
    }

    #[test]
    fn completed_turn_metadata_does_not_draw_between_messages() {
        let before = committed("r", 0, "assistant", "before");
        let after = committed("r", 2, "user", "after");
        let boundary = CommittedMessage {
            context_len: Some(workbench_protocol::wire::MessageCount(2)),
            ..committed("r", 1, "turn_boundary", "")
        };
        assert!(!drawn(&boundary));
        let visible: Vec<_> = items(&[&before, &boundary, &after])
            .into_iter()
            .map(|item| match item {
                Item::Message(message) => message,
                Item::Tools { .. } | Item::Inputs(_) | Item::Footer(_) => panic!("unexpected item"),
            })
            .collect();
        assert_eq!(visible, [&before, &after]);
    }

    // Given: a turn's tool calls, its reply, and the boundary row that ends it
    // When: the boundary is accepted for a footer, and when it is not
    // Then: the footer stands where the boundary row was, after the folded calls and the reply,
    //       and a boundary nobody accepts stays out of the rows
    #[test]
    fn a_boundary_row_becomes_a_footer_only_where_it_is_accepted() {
        let history = [
            call("r", 0),
            committed("r", 1, "assistant", "done"),
            CommittedMessage {
                context_len: Some(workbench_protocol::wire::MessageCount(2)),
                ..committed("r", 2, "turn_boundary", "")
            },
            committed("r", 3, "user", "next"),
        ];
        let refs: Vec<_> = history.iter().collect();
        let shape = |items: Vec<Item<'_>>| {
            items
                .iter()
                .map(|item| match item {
                    Item::Tools { folded, .. } => format!("calls(folded={folded})"),
                    Item::Inputs(_) => "inputs".to_owned(),
                    Item::Message(m) => format!("{:?}", m.role),
                    Item::Footer(m) => format!("footer@{}", m.index.get()),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            shape(items_with(
                &refs,
                |m| m.role == MessageRole::TurnBoundary,
                |_| false,
                |_| false
            )),
            ["calls(folded=true)", "Assistant", "footer@2", "User"]
        );
        assert_eq!(
            shape(items_with(&refs, |_| false, |_| false, |_| false)),
            ["calls(folded=true)", "Assistant", "User"]
        );
    }

    fn shapes(history: &[CommittedMessage]) -> Vec<(usize, bool)> {
        let history: Vec<_> = history.iter().collect();
        items(&history)
            .iter()
            .filter_map(|item| match item {
                Item::Tools { rows, folded } => Some((rows.len(), *folded)),
                Item::Message(_) | Item::Inputs(_) | Item::Footer(_) => None,
            })
            .collect()
    }

    // Given: tool calls followed by the same run's reply, by nothing, by the person's
    //        message of the same run, and by another run's reply or message
    // Then: only those the same run's reply or message followed fold, whichever of the two
    //       comes first; each run's calls are a group
    #[test]
    fn tool_calls_fold_once_their_run_replies() {
        let replied = [
            call("r", 0),
            call("r", 1),
            committed("r", 2, "assistant", "done"),
        ];
        assert_eq!(shapes(&replied), [(2, true)]);
        assert_eq!(shapes(&[call("r", 0), call("r", 1)]), [(2, false)]);
        let explained_then_asked = [
            committed("r", 0, "assistant", "let me look"),
            call("r", 1),
            call("r", 2),
            committed("r", 3, "user", "stop"),
        ];
        assert_eq!(shapes(&explained_then_asked), [(2, true)]);
        let asked_then_explained = [
            committed("r", 0, "user", "look"),
            call("r", 1),
            call("r", 2),
            committed("r", 3, "assistant", "looked"),
        ];
        assert_eq!(shapes(&asked_then_explained), [(2, true)]);
        let mixed = [
            call("r", 0),
            call("s", 0),
            committed("r", 1, "assistant", "not s's reply"),
        ];
        assert_eq!(shapes(&mixed), [(1, false), (1, false)]);
        let other_user = [call("r", 0), committed("s", 0, "user", "not r's message")];
        assert_eq!(shapes(&other_user), [(1, false)]);
        let after_user = [
            call("r", 0),
            committed("r", 1, "user", "stop"),
            call("r", 2),
        ];
        assert_eq!(shapes(&after_user), [(1, true), (1, false)]);
    }

    fn card(run: &str, index: u64) -> CommittedMessage {
        serde_json::from_value(serde_json::json!({
            "thread": "thr", "run": run, "index": index.to_string(), "role": "artifacts",
            "content": inline(""), "presentation": {"artifacts": []},
        }))
        .unwrap()
    }

    // Given: a run's calls, a presentation, the present call's own row and the run's reply, in the
    //        order the core saves them
    // Then: the card is an item of its own that neither joins nor hides the calls, the reply folds
    //       the groups on both sides of it, and the card stays in view after the reply
    #[test]
    fn a_card_splits_the_calls_and_the_reply_folds_both_groups() {
        let history = [
            call("r", 0),
            card("r", 1),
            call("r", 2),
            committed("r", 3, "assistant", "here they are"),
            committed("r", 4, "user", "thanks"),
        ];
        assert_eq!(shapes(&history), [(1, true), (1, true)]);
        let refs: Vec<_> = history.iter().collect();
        let kinds: Vec<_> = items(&refs)
            .iter()
            .map(|item| match item {
                Item::Tools { .. } => "calls".to_owned(),
                Item::Inputs(_) => "inputs".to_owned(),
                Item::Message(m) | Item::Footer(m) => format!("{:?}", m.role),
            })
            .collect();
        assert_eq!(kinds, ["calls", "Artifacts", "calls", "Assistant", "User"]);

        assert_eq!(
            shapes(&[call("r", 0), card("r", 1), call("r", 2)]),
            [(1, false), (1, false)]
        );
        let other = [
            call("r", 0),
            card("r", 1),
            call("r", 2),
            committed("s", 3, "assistant", "not r's reply"),
        ];
        assert_eq!(shapes(&other), [(1, false), (1, false)]);
        let at_once = [
            call("r", 0),
            card("r", 1),
            committed("r", 2, "assistant", "x"),
        ];
        assert_eq!(shapes(&at_once), [(1, true)]);
        assert_eq!(
            shapes(&[card("r", 0), committed("r", 1, "assistant", "x")]),
            []
        );
    }

    fn compaction_row(run: &str, index: u64, operation: &str) -> CommittedMessage {
        let mut row = committed(run, index, "compaction", "summary");
        row.compaction = Some(workbench_protocol::views::CompactionView {
            origin: workbench_protocol::views::CompactionOrigin::Manual,
            tokens_before: 100,
            tokens_after: 10,
            operation: Some(operation.into()),
            context_window_tokens: 200_000,
            threshold_percent: 80,
            range_start: 1,
            range_end: 4,
            checkpoint_id: "ckpt".into(),
            checkpoint_id_truncated: false,
        });
        row
    }

    // Given: a run's calls with a compaction between them, as the core saves them
    // Then: the compaction is an item of its own that neither joins nor hides the calls, and the
    //       reply folds the groups on both sides of it (or the one before it, when no call
    //       follows); another run's reply folds none
    #[test]
    fn a_compaction_splits_the_calls_and_the_reply_folds_the_groups_around_it() {
        let around = [
            call("r", 0),
            compaction_row("r", 1, "op"),
            call("r", 2),
            committed("r", 3, "assistant", "done"),
        ];
        assert_eq!(shapes(&around), [(1, true), (1, true)]);
        let refs: Vec<_> = around.iter().collect();
        let kinds: Vec<_> = items(&refs)
            .iter()
            .map(|item| match item {
                Item::Tools { .. } => "calls".to_owned(),
                Item::Inputs(_) => "inputs".to_owned(),
                Item::Message(m) | Item::Footer(m) => format!("{:?}", m.role),
            })
            .collect();
        assert_eq!(kinds, ["calls", "Compaction", "calls", "Assistant"]);

        let before_reply = [
            call("r", 0),
            compaction_row("r", 1, "op"),
            committed("r", 2, "assistant", "done"),
        ];
        assert_eq!(shapes(&before_reply), [(1, true)]);
        let refs: Vec<_> = before_reply.iter().collect();
        assert!(
            items(&refs)
                .iter()
                .any(|item| matches!(item, Item::Message(m) if m.role == MessageRole::Compaction)),
            "the card stays in view after the fold"
        );

        let other = [
            call("r", 0),
            compaction_row("r", 1, "op"),
            call("r", 2),
            committed("s", 3, "assistant", "not r's reply"),
        ];
        assert_eq!(shapes(&other), [(1, false), (1, false)]);
    }

    // Given: reasoning, a notice and an error around and between a run's tool calls
    // Then: they are drawn, those between two calls inside the group and the others beside
    //       it; none counts as the run's reply, and a real reply afterwards still folds
    #[test]
    fn reasoning_does_not_close_a_tool_group() {
        let aside = |index, role| committed("r", index, role, "aside");
        let history = [
            aside(0, "reasoning"),
            call("r", 1),
            aside(2, "notice"),
            call("r", 3),
            aside(4, "error"),
        ];
        assert_eq!(shapes(&history), [(3, false)]);
        let refs: Vec<_> = history.iter().collect();
        let all = items(&refs);
        assert_eq!(all.len(), 3);
        assert!(matches!(&all[0], Item::Message(m) if m.role == MessageRole::Reasoning));
        assert!(matches!(&all[2], Item::Message(m) if m.role == MessageRole::Error));

        let mut replied = history.to_vec();
        replied.push(committed("r", 5, "assistant", "done"));
        assert_eq!(shapes(&replied), [(3, true)]);
        let refs: Vec<_> = replied.iter().collect();
        let all = items(&refs);
        assert!(
            matches!(&all[2], Item::Message(m) if m.role == MessageRole::Error),
            "the error stays in sight after the fold"
        );
        assert!(
            items(&[&aside(0, "notice")][..]).len() == 1,
            "an aside alone is drawn"
        );
        assert!(items(&[&committed("r", 0, "notice", "")][..]).is_empty());
    }

    pub(super) struct State {
        pub(super) cache: Cache,
        pub(super) requested: BTreeSet<String>,
        pub(super) effects: Vec<Effect>,
    }

    fn harness(cache: Cache) -> egui_kittest::Harness<'static, State> {
        let state = State {
            cache,
            requested: BTreeSet::new(),
            effects: Vec::new(),
        };
        egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, state: &mut State| {
                    let thread = ThreadId::new("thr").unwrap();
                    transcript(
                        ui,
                        &mut state.requested,
                        TranscriptView {
                            cache: &state.cache,
                            scope: Scope::Thread(&thread),
                            base: None,
                            chips: None,
                            branch: None,
                            find: None,
                            inline: None,
                        },
                        |_| {},
                        |_, _| {},
                        &mut state.effects,
                    );
                },
                state,
            )
    }

    pub(super) fn history(rows: Vec<CommittedMessage>) -> Cache {
        let mut cache = Cache::default();
        cache.history.insert("thr".into(), rows);
        cache
    }

    // Given: a failed call whose input, result and details are all bodies not read yet
    // When: it is drawn closed, then opened
    // Then: closed, its name, summary and failure show and nothing is asked for; opened,
    //       each body is asked for once
    #[test]
    fn tool_header_uses_metadata_without_loading_body() {
        use egui_kittest::kittest::Queryable;
        let failing = tool_row(
            "r",
            0,
            serde_json::json!({
                "status": "failed", "input": body("in"), "detail": body("detail"),
            }),
            body("out"),
        );
        let mut cache = Cache::default();
        cache.history.insert("thr".into(), vec![failing]);
        let mut harness = harness(cache);
        harness.run_steps(3);
        harness.get_by_label_contains("run_js");
        harness.get_by_label("summary 0");
        harness.get_by_label("Failed");
        assert!(harness.state().requested.is_empty());
        assert!(harness.state().effects.is_empty());

        harness.get_by_label_contains("run_js").click();
        harness.run_steps(3);
        let wanted: BTreeSet<_> = ["in", "out", "detail"].map(String::from).into();
        assert_eq!(harness.state().requested, wanted);
    }

    // Given: a closed card with its input and result, and a card that made another call
    // When: the card is pressed on its name, on its padding, and a card inside another is
    //       pressed
    // Then: each press opens or closes the card it was on; one inside another leaves the
    //       outer card as it was, and an opened card stays open over later frames
    #[test]
    fn whole_card_click_toggles_without_stealing_actions() {
        use egui_kittest::kittest::Queryable;
        let single = tool_row(
            "r",
            0,
            serde_json::json!({"input": inline("const x = 1;")}),
            inline("the result"),
        );
        let mut harness = harness(history(vec![single]));
        harness.run_steps(3);
        assert!(harness.query_by_label("Input").is_none());
        harness.get_by_label_contains("run_js").click();
        harness.run_steps(3);
        harness.get_by_label("Input");
        harness.get_by_label("Output");
        harness.run_steps(3);
        harness.get_by_label("Input");

        let status = harness.get_by_label("summary 0").rect();
        let padding = egui::pos2(status.right() + 3.0, status.center().y);
        harness.hover_at(padding);
        harness.run_steps(2);
        harness.drag_at(padding);
        harness.drop_at(padding);
        harness.run_steps(3);
        assert!(harness.query_by_label("Input").is_none());

        let nested = [
            tool_row(
                "r",
                0,
                serde_json::json!({"parent_call_id": "call-1"}),
                inline("inner"),
            ),
            tool_row(
                "r",
                1,
                serde_json::json!({"input": inline("outer input")}),
                inline("outer"),
            ),
        ];
        let mut harness = self::harness(history(nested.to_vec()));
        harness.run_steps(3);
        assert!(
            harness.query_by_label("summary 0").is_none(),
            "nested until opened"
        );
        harness.get_by_label("summary 1").click();
        harness.run_steps(3);
        harness.get_by_label("summary 0");
        harness.get_by_label("outer input");
        harness.get_by_label("summary 0").click();
        harness.run_steps(3);
        harness.get_by_label("inner");
        harness.get_by_label("outer input");
    }

    // Given: a call made by a call that is not in the rows, and a call inside a caller
    // Then: the first is drawn on its own and the second only inside its caller
    #[test]
    fn orphan_children_remain_visible() {
        use egui_kittest::kittest::Queryable;
        let child = |index, parent: &str| {
            tool_row(
                "r",
                index,
                serde_json::json!({"parent_call_id": parent}),
                inline("x"),
            )
        };
        let rows = vec![child(0, "call-gone"), child(1, "call-2"), call("r", 2)];
        let mut harness = harness(history(rows));
        harness.run_steps(3);
        harness.get_by_label("summary 0");
        harness.get_by_label("summary 2");
        assert!(harness.query_by_label("summary 1").is_none());
    }

    // Given: another run's call with the same call id as a call that is the caller of a child
    // Then: the child is drawn inside the caller of its own run only
    #[test]
    fn a_caller_is_found_in_the_childs_own_run() {
        use egui_kittest::kittest::Queryable;
        let rows = vec![
            tool_row(
                "s",
                0,
                serde_json::json!({"call_id": "shared"}),
                inline("x"),
            ),
            tool_row(
                "r",
                1,
                serde_json::json!({"parent_call_id": "shared"}),
                inline("x"),
            ),
        ];
        let mut harness = harness(history(rows));
        harness.run_steps(3);
        harness.get_by_label("summary 0");
        harness.get_by_label("summary 1");
    }

    // Given: a folded run of calls, and the card of one opened by the person
    // When: the run's group is folded and unfolded
    // Then: the card is still open
    #[test]
    fn an_opened_card_keeps_its_state_when_its_group_folds() {
        use egui_kittest::kittest::Queryable;
        let mut harness = harness(history(vec![
            tool_row(
                "r",
                0,
                serde_json::json!({"input": inline("code")}),
                inline("out"),
            ),
            tool_row(
                "r",
                1,
                serde_json::json!({"input": inline("code2")}),
                inline("out"),
            ),
        ]));
        harness.run_steps(3);
        harness.get_by_label("summary 0").click();
        harness.run_steps(3);
        harness.get_by_label("code");

        harness
            .state_mut()
            .cache
            .history
            .get_mut("thr")
            .unwrap()
            .push(committed("r", 2, "assistant", "Done."));
        harness.run_steps(3);
        harness.get_by_label("2 tool calls");
        assert!(harness.query_by_label("code").is_none());
        harness.get_by_label("2 tool calls").click();
        harness.run_steps(4);
        harness.get_by_label("code");
        assert!(
            harness.query_by_label("code2").is_none(),
            "the other stays closed"
        );
    }

    // Given: a shell result and a change committed while the agent still works
    // When: the agent's reply is committed, then the folded header is clicked
    // Then: both cards are in sight without a header while it works; once it replied
    //       only "2 tool calls" shows; a click opens it and it stays open
    #[test]
    fn tool_calls_stay_in_sight_until_the_reply_and_then_fold() {
        use egui_kittest::kittest::Queryable;
        let shell = tool_row(
            "r",
            1,
            serde_json::json!({"tool_name": "shell", "input_summary": "ls src"}),
            inline("lib.rs"),
        );
        let edit = tool_row(
            "r",
            2,
            serde_json::json!({"tool_name": "edit"}),
            inline("ok"),
        );
        let mut harness = harness(history(vec![
            committed("r", 0, "user", "fix it"),
            shell,
            edit,
        ]));
        harness.run_steps(2);
        harness.get_by_label_contains("shell");
        harness.get_by_label_contains("edit");
        assert!(harness.query_by_label_contains("tool calls").is_none());

        harness
            .state_mut()
            .cache
            .history
            .get_mut("thr")
            .unwrap()
            .push(committed("r", 3, "assistant", "Fixed."));
        harness.run_steps(2);
        harness.get_by_label("2 tool calls");
        assert!(harness.query_by_label_contains("shell").is_none());

        harness.get_by_label("2 tool calls").click();
        harness.run_steps(4);
        harness.get_by_label_contains("shell");
        harness.get_by_label_contains("edit");
    }

    // Given: reasoning, a notice and an error of a run
    // Then: reasoning is one closed line whose text is not asked for until it is pressed,
    //       and the notice and the error show their text
    #[test]
    fn reasoning_is_closed_and_notices_show() {
        use egui_kittest::kittest::Queryable;
        let reasoning: CommittedMessage = serde_json::from_value(serde_json::json!({
            "thread": "thr", "run": "r", "index": "0", "role": "reasoning", "content": body("why"),
        }))
        .unwrap();
        let mut harness = harness(history(vec![
            reasoning,
            committed("r", 1, "notice", "Switched to the fallback model"),
            committed("r", 2, "error", "The request failed"),
        ]));
        harness.run_steps(3);
        // The heading carries the lightbulb, not the brain that marks Memory.
        harness.get_by_label_contains(&crate::theme::icons::with_icon(
            crate::theme::icons::LIGHTBULB,
            "Reasoning",
        ));
        assert!(
            harness
                .query_by_label_contains(crate::theme::icons::BRAIN)
                .is_none()
        );
        harness.get_by_label("Switched to the fallback model");
        harness.get_by_label("The request failed");
        assert!(harness.state().requested.is_empty());
        harness.get_by_label_contains("Reasoning").click();
        harness.run_steps(3);
        assert!(harness.state().requested.contains("why"));
    }

    // Given: a child's task and a delivery the person did not type, the latter with a body
    // Then: each is one line naming its kind, sender and summary; the text is neither drawn as a
    //       person's message nor asked for
    #[test]
    fn input_the_person_did_not_type_is_a_line_and_never_their_message() {
        use egui_kittest::kittest::Queryable;
        let presented = |index: u64, source: serde_json::Value, content: serde_json::Value| {
            serde_json::from_value::<CommittedMessage>(serde_json::json!({
                "thread": "thr", "run": "r", "index": index.to_string(), "role": "agent_input",
                "content": content, "agent_input": source,
            }))
            .unwrap()
        };
        let mut harness = harness(history(vec![
            presented(
                0,
                serde_json::json!({"kind": "task_prompt", "sender_run": "run-1", "summary": "Inspect the parser"}),
                serde_json::json!({"type": "inline", "payload": {"text": "the whole delegated task"}}),
            ),
            presented(
                1,
                serde_json::json!({"kind": "lane_notification", "lane": "lane-run-2"}),
                body("delivery"),
            ),
        ]));
        harness.run_steps(3);
        harness.get_by_label_contains("Task from run-1: Inspect the parser");
        harness.get_by_label_contains("Lane notification from lane-run-2");
        assert!(
            harness
                .query_by_label_contains("the whole delegated task")
                .is_none()
        );
        assert!(harness.state().requested.is_empty());
    }

    // Given: an assistant reply and a person's message, each written in markdown
    // Then: the reply is rendered as markdown, the person's message is shown as typed
    #[test]
    fn a_reply_renders_markdown_and_the_persons_message_is_shown_as_typed() {
        use egui_kittest::kittest::Queryable;
        let mut harness = harness(history(vec![
            committed("r", 0, "assistant", "**agent answer**"),
            committed("r", 1, "user", "**user input**"),
        ]));
        harness.run_steps(3);
        harness.get_by_label("agent answer");
        assert!(harness.query_by_label("**agent answer**").is_none());
        harness.get_by_label_contains("**user input**");
    }

    // Given: a table wider than the pane, followed by a long unbroken paragraph and a short one
    // When: the transcript is drawn in a 200px pane
    // Then: the paragraph wraps, and what is drawn of it stays inside the pane's inset
    #[test]
    fn prose_after_a_wide_table_wraps_inside_the_pane() {
        let table = format!(
            "| First | Second |\n| --- | --- |\n| {} | {} |",
            "wide".repeat(30),
            "cell".repeat(30)
        );
        let long = "abcdefghijklmno".repeat(20);
        let state = State {
            cache: history(vec![
                committed("r", 0, "assistant", &table),
                committed("r", 1, "assistant", &long),
                committed("r", 2, "assistant", "short"),
            ]),
            requested: BTreeSet::new(),
            effects: Vec::new(),
        };
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(600.0, 1200.0))
            .build_ui_state(
                |ui, state: &mut State| {
                    crate::theme::install(ui.ctx());
                    ui.set_width(200.0);
                    let thread = ThreadId::new("thr").unwrap();
                    transcript(
                        ui,
                        &mut state.requested,
                        TranscriptView {
                            cache: &state.cache,
                            scope: Scope::Thread(&thread),
                            base: None,
                            chips: None,
                            branch: None,
                            find: None,
                            inline: None,
                        },
                        |_| {},
                        |_, _| {},
                        &mut state.effects,
                    );
                },
                state,
            );
        harness.run_steps(3);
        let prose = harness
            .output()
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(text) if text.galley.text() == long => Some(text.clone()),
                _ => None,
            })
            .expect("the paragraph is drawn");
        assert!(prose.galley.rows.len() > 1, "the paragraph wraps");
        let right = prose.pos.x + prose.galley.mesh_bounds.right();
        assert!(
            right <= 8.0 + 200.0 - crate::theme::tokens::SP_1,
            "the drawn text reaches {right}, past the inset of the 200px pane"
        );
    }

    // Given: a call whose input and result are plain text, opened
    // Then: both are drawn as code, in the monospace font, not as prose
    #[test]
    fn an_opened_cards_input_and_output_are_drawn_as_code() {
        use egui_kittest::kittest::Queryable;
        let call = tool_row(
            "r",
            0,
            serde_json::json!({"input": inline("const x = 1;")}),
            inline("the result"),
        );
        let mut harness = harness(history(vec![call]));
        harness.run_steps(3);
        harness.get_by_label_contains("run_js").click();
        harness.run_steps(3);
        for text in ["const x = 1;", "the result"] {
            let monospace = harness.output().shapes.iter().any(|shape| {
                matches!(&shape.shape, egui::epaint::Shape::Text(shape)
                if shape.galley.text().contains(text)
                    && shape.galley.job.sections.iter().all(|section| {
                        section.format.font_id.family == egui::FontFamily::Monospace
                    }))
            });
            assert!(monospace, "{text} is drawn in monospace");
        }
    }

    // Given: thr's first messages, scrolled to the first, and an older page of opened tool calls
    //        of another run (the questions of run r would fold those of r)
    // When: the page arrives, and the bodies of its calls arrive in a later frame
    // Then: the message stays where it was on screen after each
    #[test]
    fn earlier_tool_details_preserve_scroll_anchor() {
        use egui_kittest::kittest::Queryable;
        let mut cache = Cache::default();
        let questions = (0..60)
            .map(|index| committed("r", 100 + index, "user", &format!("Question {index}")))
            .collect();
        cache.history.insert("thr".into(), questions);
        cache
            .older
            .insert("thr".into(), Some(PageCursor::new("c1").unwrap()));
        let mut harness = harness(cache);
        let run = RunId::new("s").unwrap();
        harness.ctx.data_mut(|data| {
            for index in 0..20 {
                data.insert_temp(cards::open_id(&run, &format!("call-{index}")), true);
            }
        });
        harness.run_steps(3);
        harness.get_by_label("You: Question 0").scroll_to_me();
        harness.run_steps(3);
        let before = harness.get_by_label("You: Question 0").rect();

        let calls = (0..20)
            .map(|index| {
                tool_row(
                    "s",
                    index,
                    serde_json::json!({"input": body(&format!("in-{index}"))}),
                    body(&format!("out-{index}")),
                )
            })
            .collect();
        harness.state_mut().cache.history_page(
            "thr",
            Page {
                items: calls,
                next_cursor: None,
                snapshot_revision: workbench_protocol::wire::Revision(1),
            },
            true,
        );
        harness.run_steps(4);
        let after_page = harness.get_by_label("You: Question 0").rect();
        assert!(
            (after_page.min.y - before.min.y).abs() < 1.0,
            "the message moved from {before:?} to {after_page:?} with the page"
        );

        let state = harness.state_mut();
        let long = (0..30)
            .map(|l| format!("line {l}"))
            .collect::<Vec<_>>()
            .join("\n");
        for index in 0..20 {
            state
                .cache
                .bodies
                .insert(format!("in-{index}"), long.clone());
            state
                .cache
                .bodies
                .insert(format!("out-{index}"), long.clone());
        }
        harness.run_steps(4);
        let after_bodies = harness.get_by_label("You: Question 0").rect();
        assert!(
            (after_bodies.min.y - before.min.y).abs() < 1.0,
            "the message moved from {before:?} to {after_bodies:?} with the bodies"
        );
    }

    // Given: a card opened while the call that made it was not committed yet
    // When: that caller is committed, and opened
    // Then: the card inside it is still open
    #[test]
    fn a_card_stays_open_when_its_caller_arrives_later() {
        use egui_kittest::kittest::Queryable;
        let child = tool_row(
            "r",
            0,
            serde_json::json!({"parent_call_id": "call-1", "input": inline("child code")}),
            inline("x"),
        );
        let mut harness = harness(history(vec![child]));
        harness.run_steps(3);
        harness.get_by_label("summary 0").click();
        harness.run_steps(3);
        harness.get_by_label("child code");

        harness
            .state_mut()
            .cache
            .history
            .get_mut("thr")
            .unwrap()
            .push(call("r", 1));
        harness.run_steps(3);
        assert!(
            harness.query_by_label("summary 0").is_none(),
            "inside its caller now"
        );
        harness.get_by_label("summary 1").click();
        harness.run_steps(3);
        harness.get_by_label("summary 0");
        harness.get_by_label("child code");
    }

    // Given: a caller with fourteen opened calls whose inputs are bodies not read yet, scrolled to
    //        the seventh
    // When: the bodies of the first three, out of view, arrive
    // Then: the seventh stays where it was on screen
    #[test]
    fn a_body_arriving_inside_a_caller_keeps_the_view_in_place() {
        use egui_kittest::kittest::Queryable;
        let mut rows: Vec<_> = (0..14)
            .map(|index| {
                tool_row(
                    "r",
                    index,
                    serde_json::json!({
                        "parent_call_id": "call-14", "input": body(&format!("in-{index}")),
                    }),
                    inline("x"),
                )
            })
            .collect();
        rows.push(call("r", 14));
        let mut harness = harness(history(rows));
        let run = RunId::new("r").unwrap();
        harness.ctx.data_mut(|data| {
            for index in 0..=14 {
                data.insert_temp(cards::open_id(&run, &format!("call-{index}")), true);
            }
        });
        harness.run_steps(4);
        harness.get_by_label("summary 6").scroll_to_me();
        harness.run_steps(4);
        let before = harness.get_by_label("summary 6").rect();

        let long = (0..30)
            .map(|l| format!("line {l}"))
            .collect::<Vec<_>>()
            .join("\n");
        for index in 0..3 {
            harness
                .state_mut()
                .cache
                .bodies
                .insert(format!("in-{index}"), long.clone());
        }
        harness.run_steps(4);
        let after = harness.get_by_label("summary 6").rect();
        assert!(
            (after.min.y - before.min.y).abs() < 1.0,
            "the call moved from {before:?} to {after:?}"
        );
    }

    // Given: an opened card whose input is text
    // When: the text is dragged over to select it
    // Then: the card stays open
    #[test]
    fn selecting_text_in_a_card_does_not_close_it() {
        use egui_kittest::kittest::Queryable;
        let row = tool_row(
            "r",
            0,
            serde_json::json!({"input": inline("first line\nsecond line")}),
            inline("done"),
        );
        let mut harness = harness(history(vec![row]));
        harness.run_steps(3);
        harness.get_by_label_contains("run_js").click();
        harness.run_steps(3);
        let text = harness.get_by_label("first line\nsecond line").rect();
        harness.hover_at(text.left_top() + egui::vec2(2.0, 2.0));
        harness.run_steps(2);
        harness.drag_at(text.left_top() + egui::vec2(2.0, 2.0));
        harness.run_steps(1);
        harness.hover_at(text.right_bottom() - egui::vec2(2.0, 2.0));
        harness.run_steps(1);
        harness.drop_at(text.right_bottom() - egui::vec2(2.0, 2.0));
        harness.run_steps(3);
        harness.get_by_label("Input");
    }

    // Given: a call whose input and detail are bodies
    // When: those bodies are read
    // Then: what the transcript is made of differs, so a view anchored below them is moved back
    #[test]
    fn a_body_of_a_calls_input_or_detail_changes_the_data_shown() {
        let row = tool_row(
            "r",
            0,
            serde_json::json!({"input": body("in"), "detail": body("detail")}),
            inline("out"),
        );
        let mut cache = Cache::default();
        let fingerprint = |cache: &Cache| {
            data_fingerprint(
                cache,
                &shell_output::Polls::default(),
                (&[&row], None),
                &[],
                &[],
                (false, false),
                600.0,
            )
        };
        let unread = fingerprint(&cache);
        cache.bodies.insert("in".into(), "code".into());
        let input_read = fingerprint(&cache);
        cache.bodies.insert("detail".into(), "more".into());
        let all_read = fingerprint(&cache);
        assert!(unread != input_read && input_read != all_read);
    }
}
