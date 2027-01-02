//! Work totals for measurement (test and `transcript-bench` builds only): what every transcript
//! layout pass did since the totals were last taken, discarded passes included. See
//! `docs/dev/transcript-bench.md`.

use egui::{Context, Id, Ui};
use web_time::Instant;
use workbench_protocol::views::MessageRole;

use super::reuse::Metrics;
use crate::core_client::transcript::Item;

/// What a layout unit shows. The units that are not items of the history (the older row and
/// notices at the head, the live cards, the cards after the transcript) are `Fixed`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::core_client) enum Kind {
    User,
    Assistant,
    Error,
    Notice,
    Reasoning,
    OtherMessage,
    /// A folded group of tool calls that the person did not open. A group that is open by
    /// itself because a call's job is running is counted here too.
    ToolsClosed,
    /// A folded group the person opened.
    ToolsOpen,
    /// A group that is not folded yet: each call is in sight.
    ToolsUnfolded,
    Inputs,
    Footer,
    #[default]
    Fixed,
}

impl Kind {
    pub const ALL: [Self; 12] = [
        Self::User,
        Self::Assistant,
        Self::Error,
        Self::Notice,
        Self::Reasoning,
        Self::OtherMessage,
        Self::ToolsClosed,
        Self::ToolsOpen,
        Self::ToolsUnfolded,
        Self::Inputs,
        Self::Footer,
        Self::Fixed,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Error => "error",
            Self::Notice => "notice",
            Self::Reasoning => "reasoning",
            Self::OtherMessage => "other_message",
            Self::ToolsClosed => "tools_folded_closed",
            Self::ToolsOpen => "tools_folded_open",
            Self::ToolsUnfolded => "tools_unfolded",
            Self::Inputs => "inputs",
            Self::Footer => "footer",
            Self::Fixed => "fixed",
        }
    }

    fn of(ui: &Ui, transcript: Id, item: &Item<'_>) -> Self {
        match item {
            Item::Message(message) => match message.role {
                MessageRole::User => Self::User,
                MessageRole::Assistant => Self::Assistant,
                MessageRole::Error => Self::Error,
                MessageRole::Notice => Self::Notice,
                MessageRole::Reasoning => Self::Reasoning,
                _ => Self::OtherMessage,
            },
            Item::Tools { rows, folded: true } => {
                // The key `tool_group` keeps the person's choice under.
                let open = rows.last().is_some_and(|last| {
                    let id = transcript.with(("tools-open", last.run.as_str(), last.index.get()));
                    ui.data(|data| data.get_temp::<bool>(id)) == Some(true)
                });
                if open {
                    Self::ToolsOpen
                } else {
                    Self::ToolsClosed
                }
            }
            Item::Tools { folded: false, .. } => Self::ToolsUnfolded,
            Item::Inputs(_) => Self::Inputs,
            Item::Footer(_) => Self::Footer,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(in crate::core_client) struct KindTotals {
    /// Units of this kind the passes went over.
    pub units: usize,
    /// Of those, the ones the row window did not lay out.
    pub skipped: usize,
    /// Time spent laying out the others.
    pub ms: f64,
}

#[derive(Clone, Copy, Debug, Default)]
pub(in crate::core_client) struct FrameTotals {
    /// Layout passes of a transcript, the discarded ones included.
    pub passes: usize,
    pub inside: usize,
    pub unknown_outside: usize,
    pub skipped: usize,
    /// Units laid out by a pass without the row window (the find bar is open).
    pub forced: usize,
    pub coordinate_miss: usize,
    /// Warm rows outside the window whose version and bounds still match, split by where they
    /// start: at the same top as when measured, else in the same coordinate band, else neither.
    pub top_same: usize,
    pub band_same: usize,
    pub neither: usize,
    /// In the order of [`Kind::ALL`].
    pub kinds: [KindTotals; Kind::ALL.len()],
}

fn totals_id(ctx: &Context) -> Id {
    Id::unique("evorch.transcript.frame-totals").with(ctx.viewport_id())
}

/// The totals since the last call, which starts them over.
pub(in crate::core_client) fn take_frame_totals(ctx: &Context) -> FrameTotals {
    let id = totals_id(ctx);
    ctx.data_mut(|data| data.remove_temp(id).unwrap_or_default())
}

fn update(ctx: &Context, change: impl FnOnce(&mut FrameTotals)) {
    let id = totals_id(ctx);
    ctx.data_mut(|data| change(data.get_temp_mut_or_default::<FrameTotals>(id)));
}

/// What one pass of the row window did.
pub(super) fn add_window_pass(ctx: &Context, metrics: &Metrics) {
    update(ctx, |totals| {
        totals.inside += metrics.inside;
        totals.unknown_outside += metrics.unknown_outside;
        totals.skipped += metrics.skipped;
        totals.coordinate_miss += metrics.coordinate_miss;
        totals.top_same += metrics.top_same;
        totals.band_same += metrics.band_same;
        totals.neither += metrics.neither;
    });
}

/// The units of the pass being laid out, collected without touching the context per unit.
#[derive(Default)]
pub(super) struct Tally {
    next: Kind,
    kinds: [KindTotals; Kind::ALL.len()],
    forced: bool,
}

impl Tally {
    /// The next unit is `item`; every other unit is [`Kind::Fixed`].
    pub fn next_is(&mut self, ui: &Ui, transcript: Id, item: &Item<'_>) {
        self.next = Kind::of(ui, transcript, item);
    }

    pub fn force(&mut self) {
        self.forced = true;
    }

    pub fn skipped(&mut self) {
        let kind = &mut self.kinds[std::mem::take(&mut self.next) as usize];
        kind.units += 1;
        kind.skipped += 1;
    }

    pub fn laid_out(&mut self, since: Instant) {
        let kind = &mut self.kinds[std::mem::take(&mut self.next) as usize];
        kind.units += 1;
        kind.ms += since.elapsed().as_secs_f64() * 1000.0;
    }

    pub fn store(&self, ctx: &Context) {
        update(ctx, |totals| {
            totals.passes += 1;
            for (total, kind) in totals.kinds.iter_mut().zip(&self.kinds) {
                total.units += kind.units;
                total.skipped += kind.skipped;
                total.ms += kind.ms;
                if self.forced {
                    totals.forced += kind.units;
                }
            }
        });
    }
}
