//! The two rows of the Discord intake's own conversation (P5 mock 2/3, "会話上の表示"): **Handed off
//! to** where the intake offered a post to a conversation, and the conversation's name with what it
//! reported where the intake took the word. They name a conversation and a state and never what a
//! post says; they are the owner's screen only, and neither is the owner's message, an approval or a
//! lane.
//!
//! * The report is the intake's history row the core writes from its ledger: a Notice of the exact
//!   sentence `workbench_protocol::namespaces::settings::discord_report_notice` builds. A message of
//!   the owner with the same words is a message, not a row: only the Notice role is read.
//! * The hand-off is the tool row of a proposal the host answered `queued`
//!   (`crates/workbench-host/tests/fixtures/discord_propose_row.json` is that row as a host test reads
//!   it back from the history). It stands alone only when the owner's Discord screen knows the post
//!   as handed to the conversation chosen now **and** names that conversation; otherwise it stays
//!   one of the calls of its group.
use egui::{RichText, Ui};
use workbench_protocol::namespaces::settings::{DiscordPostOutcome, parse_discord_report_notice};
use workbench_protocol::views::{CommittedMessage, MessageContent, MessageRole, ToolCallStatus};

use super::super::Cache;
use crate::core_client::discord_cards::{DiscordPostCard, is_candidate_id, outcome_style};
use crate::theme::icons;
use crate::theme::text::{muted, semibold};
use crate::theme::tokens::{FONT_SMALL, SP_1, palette};
use crate::theme::widgets::soft_frame;

/// The tool of the intake that offers a post to a conversation.
const PROPOSE: &str = "intake_propose_work";

/// The conversation and the state a Notice of the intake reports, when it is the sentence the core
/// writes.
pub(in crate::core_client) fn report_of(
    message: &CommittedMessage,
) -> Option<(&str, DiscordPostOutcome)> {
    if message.role != MessageRole::Notice {
        return None;
    }
    let MessageContent::Inline { text } = &message.content else {
        return None;
    };
    parse_discord_report_notice(text)
}

/// **{conversation}** and what it reported. The conversation's own record of its work is not a
/// message of the owner; hovering says so.
pub(in crate::core_client::transcript) fn report_row(
    ui: &mut Ui,
    conversation: &str,
    outcome: DiscordPostOutcome,
) {
    let (word, color) = outcome_style(outcome);
    ui.horizontal_wrapped(|ui| {
        ui.label(muted(icons::with_icon(icons::CHAT_CIRCLE, conversation)).size(FONT_SMALL));
        ui.label(RichText::new(word).size(FONT_SMALL).color(color));
    })
    .response
    .on_hover_text(format!("Reported by {conversation}. Not your instruction."));
}

/// The candidate a successful proposal of the intake was answered `queued` for. Any other call, a
/// failed one, one with another argument, another answer or another field is a tool call like any
/// other.
pub(in crate::core_client::transcript) fn proposal_of(
    message: &CommittedMessage,
) -> Option<String> {
    let tool = message.tool.as_ref()?;
    if message.role != MessageRole::Tool
        || tool.tool_name != PROPOSE
        || tool.status != ToolCallStatus::Succeeded
    {
        return None;
    }
    let MessageContent::Inline { text: answer } = &message.content else {
        return None;
    };
    let MessageContent::Inline { text: input } = tool.input.as_ref()? else {
        return None;
    };
    let arguments = super::arguments_of(input)?;
    if arguments.len() != 1
        || arguments
            .get("message_ref")
            .is_none_or(|value| value.is_empty())
    {
        return None;
    }
    let answer: serde_json::Value = serde_json::from_str(answer).ok()?;
    let answer = answer.as_object()?;
    if answer.len() != 2 || answer.get("status")?.as_str()? != "queued" {
        return None;
    }
    let candidate = answer.get("candidate_id")?.as_str()?;
    is_candidate_id(candidate).then(|| candidate.to_owned())
}

/// What the row of a proposal says, when the owner's screen knows the post as handed to the
/// conversation chosen now, came through `shown_in`, and names the conversation.
pub(in crate::core_client::transcript) struct Handed {
    pub conversation: String,
    pub card: DiscordPostCard,
}

pub(in crate::core_client::transcript) fn handed_of(
    cache: &Cache,
    message: &CommittedMessage,
    shown_in: &str,
) -> Option<Handed> {
    let candidate = proposal_of(message)?;
    let card = cache.discord_cards.from_intake(&candidate, shown_in)?;
    let conversation = cache
        .threads
        .get(card.conversation.as_str())?
        .title
        .trim()
        .to_owned();
    (!conversation.is_empty()).then_some(Handed { conversation, card })
}

/// **Handed off to {conversation}**, where the post is from and who wrote it, and what the
/// conversation reported.
pub(in crate::core_client::transcript) fn handed_row(ui: &mut Ui, handed: &Handed) {
    let (word, color) = outcome_style(handed.card.outcome);
    soft_frame(palette().SURFACE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(semibold(icons::with_icon(
            icons::ARROW_BEND_UP_RIGHT,
            format!("Handed off to {}", handed.conversation),
        )));
        ui.horizontal_wrapped(|ui| {
            ui.label(muted(icons::with_icon(icons::HASH, &handed.card.place)).size(FONT_SMALL));
            if let Some(author) = &handed.card.author {
                ui.add_space(SP_1);
                ui.label(muted(icons::with_icon(icons::USER, author)).size(FONT_SMALL));
            }
            ui.add_space(SP_1);
            ui.label(RichText::new(word).size(FONT_SMALL).color(color));
        });
    });
}
