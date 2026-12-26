//! Input the person did not type: another agent's message, a delivery, a delegated task.
//!
//! Each is one muted line (what it is, who sent it, its summary) and never a user bubble.
//! Pressing the line opens the text the run received, which is read only then. Consecutive lane
//! notifications of a run share one line that counts them by topic. A question is what somebody
//! waits for, so it is open until the person closes it, and so is the group that holds one.
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, Frame, Label, Margin, RichText, Role, Sense, Ui, WidgetInfo};
use serde::Deserialize;
use workbench_protocol::ids::{RunId, ThreadId};
use workbench_protocol::lane_attention::LaneId;
use workbench_protocol::views::{AgentInputKind, AgentInputView, CommittedMessage, MessageContent};

use super::cards::Env;
use super::{ViewAnchor, byte_size, content_text, copy_for_touch, message_key};
use crate::core_client::cache::Cache;
use crate::core_client::subagent_panes::scope::role_name;
use crate::theme::icons;
use crate::theme::text::{medium, muted};
use crate::theme::tokens::*;
use crate::theme::widgets::{block_frame, row_fill};

/// Below this width a line leaves its sender out when it has a summary, which then keeps some
/// room. The opened row names the sender at any width.
const SENDER_MIN_WIDTH: f32 = 520.0;

/// The most characters of a sender's name a line shows.
const SENDER_MAX_CHARS: usize = 32;

/// A text taller than this scrolls inside its row.
const TEXT_MAX_HEIGHT: f32 = 320.0;

/// How far the text of an opened row and the rows of an opened group are set in.
const INDENT: i8 = SP_4 as i8;

/// What a lane notification is about. A milestone is counted as one whatever the status its
/// report has: that status is in the row's summary and is never guessed here.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Topic {
    Failed,
    Question,
    Ready,
    Closed,
    Milestone,
    Supplement,
    BriefRevision,
    Other,
}

impl Topic {
    /// In the order a group's header counts them.
    const ALL: [Self; 8] = [
        Self::Failed,
        Self::Question,
        Self::Ready,
        Self::Closed,
        Self::Milestone,
        Self::Supplement,
        Self::BriefRevision,
        Self::Other,
    ];

    fn of(input: &AgentInputView) -> Self {
        match input.topic.as_deref() {
            Some("failed") => Self::Failed,
            Some("question") => Self::Question,
            Some("ready") => Self::Ready,
            Some("closed") => Self::Closed,
            Some("milestone") => Self::Milestone,
            Some("supplement") => Self::Supplement,
            Some("brief_revision") => Self::BriefRevision,
            _ => Self::Other,
        }
    }

    fn counted(self, count: usize) -> String {
        let word = match self {
            Self::Failed => "failed",
            Self::Question if count == 1 => "question",
            Self::Question => "questions",
            Self::Ready => "ready",
            Self::Closed => "closed",
            Self::Milestone if count == 1 => "milestone",
            Self::Milestone => "milestones",
            Self::Supplement if count == 1 => "supplement",
            Self::Supplement => "supplements",
            Self::BriefRevision if count == 1 => "brief revision",
            Self::BriefRevision => "brief revisions",
            Self::Other => "other",
        };
        format!("{count} {word}")
    }

    fn color(self) -> Color32 {
        match self {
            Self::Failed => palette().ERROR_FG,
            Self::Question => palette().QUESTION_FG,
            Self::Ready => palette().WARNING_FG,
            Self::Milestone | Self::Supplement | Self::BriefRevision => palette().INFO,
            Self::Closed | Self::Other => palette().TEXT_MUTED,
        }
    }
}

/// The glyph, the words and the colour of what `input` is.
fn kind(input: &AgentInputView) -> (&'static str, &'static str, Color32) {
    let info = palette().INFO;
    let quiet = palette().TEXT_MUTED;
    match input.kind {
        AgentInputKind::TaskPrompt => (icons::FILE_TEXT, "Task", info),
        AgentInputKind::LaneBrief => (icons::FILE_TEXT, "Lane brief", info),
        AgentInputKind::Handoff => (icons::SWAP, "Hand-off", info),
        AgentInputKind::Send => (icons::CHAT_CIRCLE_TEXT, "Message", info),
        AgentInputKind::Reply => (icons::ARROW_BEND_UP_LEFT, "Reply", info),
        AgentInputKind::Steering => (icons::SIGNPOST, "Steering", palette().WARNING_FG),
        AgentInputKind::CompletionNotice => (icons::FLAG_CHECKERED, "Completion", info),
        AgentInputKind::QuestionNotice => (icons::QUESTION, "Question", palette().QUESTION_FG),
        AgentInputKind::ParentAnswer => (icons::ARROW_BEND_UP_LEFT, "Answer", info),
        AgentInputKind::LaneAnswer => (icons::ARROW_BEND_UP_LEFT, "Lane answer", info),
        AgentInputKind::LaneNotification => {
            let topic = Topic::of(input);
            let (icon, words) = match topic {
                Topic::Failed => (icons::X_CIRCLE, "Lane failed"),
                Topic::Question => (icons::QUESTION, "Lane question"),
                Topic::Ready => (icons::STACK, "Lane ready"),
                Topic::Closed => (icons::ARCHIVE, "Lane closed"),
                Topic::Milestone => (icons::STACK, "Lane milestone"),
                Topic::Supplement => (icons::CHAT_CIRCLE_TEXT, "Lane supplement"),
                Topic::BriefRevision => (icons::PENCIL_SIMPLE, "Lane brief revision"),
                Topic::Other => (
                    icons::STACK,
                    match input.topic.as_deref() {
                        Some("answer") => "Lane answer notice",
                        Some("user_answered") => "Lane question answered by the user",
                        Some("nudge") => "Lane nudge",
                        Some("intervention") => "Lane intervention",
                        Some("instruction") => "Lane instruction",
                        Some("handover") => "Lane hand-over",
                        _ => "Lane notification",
                    },
                ),
            };
            (icon, words, topic.color())
        }
        AgentInputKind::WorkspaceUpdate => (icons::FOLDER, "Workspace update", quiet),
        AgentInputKind::HarnessNotice => (icons::GEAR, "Harness notice", palette().WARNING_FG),
        AgentInputKind::Other => (icons::INFO, "Input", quiet),
    }
}

/// `prefix` and the end of `id`, which is where two ids of one time differ.
fn short_id(prefix: &str, id: &str) -> String {
    const TAIL: usize = 6;
    if id.chars().count() <= prefix.len() + 1 + TAIL {
        return id.to_owned();
    }
    let start = id
        .char_indices()
        .rev()
        .nth(TAIL - 1)
        .map_or(0, |(at, _)| at);
    format!("{prefix} \u{2026}{}", &id[start..])
}

fn run_label(cache: &Cache, run: &RunId) -> String {
    let word = cache
        .runs
        .get(run.as_str())
        .map_or("run", |run| role_name(run.role));
    let short = short_id("run", run.as_str());
    match short.strip_prefix("run \u{2026}") {
        Some(tail) => format!("{word} \u{2026}{tail}"),
        None if word == "run" => short,
        None => format!("{word} {short}"),
    }
}

fn thread_label(cache: &Cache, thread: &ThreadId) -> String {
    match cache.threads.get(thread.as_str()) {
        Some(summary) if !summary.title.trim().is_empty() => summary.title.trim().to_owned(),
        _ => short_id("thread", thread.as_str()),
    }
}

/// Who sent `input`, by what the row names. Only a row that names nobody is the system's.
fn sender(cache: &Cache, input: &AgentInputView) -> String {
    if let Some(run) = &input.sender_run {
        run_label(cache, run)
    } else if let Some(thread) = &input.sender_thread {
        thread_label(cache, thread)
    } else if let Some(lane) = &input.lane {
        lane.as_str().to_owned()
    } else {
        "System".to_owned()
    }
}

/// The ids a row knows, in full.
fn ids(input: &AgentInputView) -> Vec<(&'static str, &str)> {
    [
        ("Run", input.sender_run.as_ref().map(RunId::as_str)),
        ("Thread", input.sender_thread.as_ref().map(ThreadId::as_str)),
        ("Lane", input.lane.as_ref().map(LaneId::as_str)),
        ("Item", input.item_id.as_deref()),
    ]
    .into_iter()
    .filter_map(|(name, id)| Some((name, id?)))
    .collect()
}

/// The summary its writer gave the input. It is never made here from the text, which begins with
/// the delivery's own header.
fn summary(input: &AgentInputView) -> Option<&str> {
    let summary = input.summary.as_deref()?.trim();
    (!summary.is_empty()).then_some(summary)
}

/// What stands in the summary's place when there is none: the ids known besides the sender's.
fn known_ids(input: &AgentInputView) -> String {
    let sent_by_lane = input.sender_run.is_none() && input.sender_thread.is_none();
    let lane = input.lane.as_ref().filter(|_| !sent_by_lane);
    lane.map(LaneId::as_str)
        .into_iter()
        .chain(input.item_id.as_deref())
        .collect::<Vec<_>>()
        .join(" \u{b7} ")
}

/// The closed row in words, for the tail of a run and assistive technology.
pub(in crate::core_client) fn line(cache: &Cache, input: &AgentInputView) -> String {
    let (_, kind, _) = kind(input);
    let head = format!("{kind} from {}", sender(cache, input));
    let rest = summary(input).map_or_else(|| known_ids(input), str::to_owned);
    if rest.is_empty() {
        head
    } else {
        format!("{head}: {rest}")
    }
}

/// Whether `message` joins the consecutive lane notifications of its run.
pub(super) fn is_grouped(message: &CommittedMessage) -> bool {
    message
        .agent_input
        .as_ref()
        .is_some_and(|input| input.kind == AgentInputKind::LaneNotification)
}

fn is_question(message: &CommittedMessage) -> bool {
    message
        .agent_input
        .as_ref()
        .is_some_and(|input| match input.kind {
            AgentInputKind::QuestionNotice => true,
            AgentInputKind::LaneNotification => Topic::of(input) == Topic::Question,
            _ => false,
        })
}

fn row_id(message: &CommittedMessage) -> egui::Id {
    egui::Id::unique((
        "agent-input-open",
        message.run.as_str(),
        message.index.get(),
    ))
}

/// Where whether a group is open is kept, and whether it starts open: by its first row and its
/// newest question, so that a question that arrives opens a group the person had closed.
fn group_id(rows: &[&CommittedMessage]) -> (egui::Id, bool) {
    let question = rows.iter().rev().find(|row| is_question(row)).map(|row| {
        row.agent_input
            .as_ref()
            .and_then(|input| input.item_id.clone())
            .unwrap_or_else(|| message_key(row))
    });
    let first = rows[0];
    let by_default = question.is_some();
    let id = egui::Id::unique((
        "agent-inputs-open",
        first.run.as_str(),
        first.index.get(),
        question,
    ));
    (id, by_default)
}

/// One line that opens what is below it when pressed: a caret, then `parts`, cut at the width
/// of the row. `name` is all of it in words.
fn toggle(
    ui: &mut Ui,
    id: egui::Id,
    open: bool,
    parts: &[(String, Color32)],
    name: &str,
) -> egui::Response {
    let height = if crate::core_client::web_shell::coarse_pointer(ui.ctx()) {
        ROW_COMPACT
    } else {
        INTERACT_MIN_HEIGHT
    };
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), height), Sense::hover());
    let response = ui.interact(rect, id.with("row"), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, name));
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_expanded(open));
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let fill = row_fill(ui, id, response.hovered(), false);
    ui.painter().rect_filled(rect, R_SM, fill);
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            R_SM,
            egui::Stroke::new(STATUS_STROKE, palette().ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    let inner = rect.shrink2(egui::vec2(SP_2, 0.0));
    let caret = if open {
        icons::CARET_DOWN
    } else {
        icons::CARET_RIGHT
    };
    let mut job = LayoutJob {
        wrap: egui::text::TextWrapping::truncate_at_width(inner.width()),
        ..LayoutJob::default()
    };
    let caret = (caret.to_owned(), palette().TEXT_MUTED);
    for (at, (text, color)) in std::iter::once(&caret).chain(parts).enumerate() {
        let gap = if at == 0 { 0.0 } else { SP_2 };
        // A line break in a summary would end the line there.
        let text = text.replace(['\n', '\r'], " ");
        job.append(
            &text,
            gap,
            TextFormat::simple(FontId::proportional(FONT_SMALL), *color),
        );
    }
    let galley = ui.painter().layout_job(job);
    let at = egui::pos2(inner.left(), rect.center().y - galley.size().y / 2.0);
    let elided = galley.elided;
    ui.painter().galley(at, galley, palette().TEXT);
    if elided {
        return response.on_hover_text(name);
    }
    response
}

/// One input as a line, and what it said below it while it is open.
pub(super) fn row(ui: &mut Ui, env: &mut Env<'_, '_>, message: &CommittedMessage) {
    let _ = pressed_row(ui, env, message);
}

/// [`row`], and what a press on it made of it.
fn pressed_row(ui: &mut Ui, env: &mut Env<'_, '_>, message: &CommittedMessage) -> Option<bool> {
    let input = message.agent_input.as_deref()?;
    let id = row_id(message);
    ui.push_id(id, |ui| {
        let open = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(is_question(message)));
        let (icon, words, color) = kind(input);
        let mut parts = vec![(icons::with_icon(icon, words), color)];
        let summary = summary(input);
        if summary.is_none() || ui.available_width() >= SENDER_MIN_WIDTH {
            let sender = sender(env.cache, input);
            let shown = match sender.char_indices().nth(SENDER_MAX_CHARS) {
                Some((end, _)) => format!("{}\u{2026}", &sender[..end]),
                None => sender,
            };
            parts.push((shown, palette().TEXT));
        }
        let rest = summary.map_or_else(|| known_ids(input), str::to_owned);
        parts.push((rest, palette().TEXT_MUTED));
        let row = toggle(ui, id, open, &parts, &line(env.cache, input));
        if open {
            let mut frame = block_frame(SP_2 as i8);
            frame.outer_margin = Margin {
                left: INDENT,
                bottom: SP_1 as i8,
                ..Margin::ZERO
            };
            frame.show(ui, |ui| {
                ui.set_width(ui.available_width());
                details(ui, env, message, input);
            });
        }
        row.clicked().then(|| {
            ui.data_mut(|data| data.insert_temp(id, !open));
            !open
        })
    })
    .inner
}

/// The part a person opens: the text the run received, and where it came from. The text is read
/// only when this is drawn.
fn details(ui: &mut Ui, env: &mut Env<'_, '_>, message: &CommittedMessage, input: &AgentInputView) {
    let empty = matches!(&message.content, MessageContent::Inline { text } if text.is_empty());
    if !empty
        && let Some(text) = content_text(ui, env.bodies, env.cache, &message.content, env.effects)
    {
        egui::ScrollArea::vertical()
            .id_salt("agent-input-text")
            .max_height(TEXT_MAX_HEIGHT)
            .auto_shrink([false, true])
            .show(ui, |ui| match asked(message, text) {
                Some(group) => questions(ui, &group),
                None => {
                    ui.add(Label::new(RichText::new(text).color(palette().TEXT)).wrap());
                }
            });
        copy_for_touch(ui, text);
    }
    if let Some(bytes) = input.truncated_from_bytes {
        ui.add(
            Label::new(
                muted(format!(
                    "Shortened for display. The run received all {}.",
                    byte_size(bytes.get())
                ))
                .size(FONT_SMALL),
            )
            .wrap(),
        );
    }
    let ids = ids(input)
        .into_iter()
        .map(|(name, id)| format!("{name} {id}"))
        .collect::<Vec<_>>()
        .join(" \u{b7} ");
    if !ids.is_empty() {
        ui.add(Label::new(muted(ids).size(FONT_SMALL)).wrap());
    }
}

/// The questions a lane's notice carries under its reference line (#2097). The summary form has
/// headings only.
#[derive(Deserialize)]
struct QuestionGroup {
    #[serde(default)]
    title: String,
    questions: Vec<AskedQuestion>,
    #[serde(default)]
    truncated: Option<String>,
}

#[derive(Deserialize)]
struct AskedQuestion {
    heading: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    options: Vec<String>,
}

/// The questions in the text of a lane's question notice. `None` for a notice that has only its
/// reference line, one written before the group was carried, or a form this build does not know:
/// its text is then shown as it was received.
fn asked(message: &CommittedMessage, text: &str) -> Option<QuestionGroup> {
    #[derive(Deserialize)]
    struct Line {
        question_group: QuestionGroup,
    }
    if !is_grouped(message) || !is_question(message) {
        return None;
    }
    text.lines()
        .filter(|line| line.starts_with(r#"{"question_group""#))
        .find_map(|line| serde_json::from_str::<Line>(line).ok())
        .map(|line| line.question_group)
        .filter(|group| !group.questions.is_empty())
}

fn questions(ui: &mut Ui, group: &QuestionGroup) {
    let title = group.title.trim();
    if !title.is_empty() && group.questions.iter().all(|asked| asked.heading != title) {
        ui.add(Label::new(muted(title)).wrap());
    }
    for asked in &group.questions {
        let heading = medium(asked.heading.as_str()).color(palette().TEXT);
        ui.add(Label::new(heading).wrap());
        if let Some(body) = asked.body.as_deref().filter(|body| !body.is_empty()) {
            ui.add(Label::new(RichText::new(body).color(palette().TEXT)).wrap());
        }
        for option in &asked.options {
            ui.add(Label::new(muted(format!("\u{2022} {option}"))).wrap());
        }
        ui.add_space(SP_1);
    }
    if group.truncated.is_some() {
        ui.add(
            Label::new(
                muted("The notice left out the questions' texts and options.").size(FONT_SMALL),
            )
            .wrap(),
        );
    }
}

/// Consecutive lane notifications of one run: a single one is its own row; more fold under a
/// line that counts them by topic.
pub(super) fn group(
    ui: &mut Ui,
    env: &mut Env<'_, '_>,
    rows: &[&CommittedMessage],
    view: &mut ViewAnchor,
) {
    let (id, by_default) = group_id(rows);
    if let [only] = rows {
        let top = ui.cursor().min.y;
        // What the person made of the first row holds for the group it becomes the first of.
        if let Some(open) = pressed_row(ui, env, only) {
            ui.data_mut(|data| data.insert_temp(id, open));
        }
        view.visit(message_key(only), top, ui.cursor().min.y, true);
        return;
    }
    let open = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(by_default));
    let counts: Vec<_> = Topic::ALL
        .into_iter()
        .filter_map(|topic| {
            let count = rows
                .iter()
                .filter_map(|row| row.agent_input.as_deref())
                .filter(|input| Topic::of(input) == topic)
                .count();
            (count > 0).then(|| (topic.counted(count), topic.color()))
        })
        .collect();
    let title = format!("{} lane notifications", rows.len());
    let words: Vec<_> = counts.iter().map(|(text, _)| text.as_str()).collect();
    let name = format!("{title}: {}", words.join(", "));
    let mut parts = vec![(icons::with_icon(icons::STACK, title), palette().TEXT)];
    parts.extend(counts);
    let top = ui.cursor().min.y;
    let header = toggle(ui, id, open, &parts, &name);
    if header.clicked() {
        ui.data_mut(|data| data.insert_temp(id, !open));
    }
    // Named by the first row like the group itself. Older rows put in front give the group
    // another first row, so the header answers to the name any of its rows would give it.
    let header = |row: &CommittedMessage| format!("inputs {}", message_key(row));
    let mut replaced: Vec<_> = rows.iter().map(|row| header(row)).collect();
    let bottom = ui.cursor().min.y;
    if !open {
        replaced.extend(rows.iter().map(|row| message_key(row)));
        view.visit_replacing(header(rows[0]), &replaced, top, bottom, true);
        return;
    }
    view.visit_replacing(header(rows[0]), &replaced, top, bottom, false);
    Frame::new()
        .inner_margin(Margin {
            left: INDENT,
            ..Margin::ZERO
        })
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for message in rows {
                let top = ui.cursor().min.y;
                row(ui, env, message);
                view.visit(message_key(message), top, ui.cursor().min.y, true);
            }
        });
}

#[cfg(test)]
mod tests;
