//! The live page of the conversation: one preview, held in a card of the conversation instead of
//! a tab of the pane.
//!
//! The window has at most one. It reads, opens, runs and fails like any preview of the pane (it
//! is in `previews` and takes one of the helper's four places), and is told apart by
//! [`Inline`]. What differs is who decides what it needs to do:
//!
//! * The card says, once per frame, whether the page is in view, whether it has the keyboard,
//!   where it is and how large it is (`Declared`). The drive step ([`BrowserFeature::drive_inline`])
//!   runs once a pass, after every area that could draw a card has been drawn, so a page that
//!   scrolled out of view is told to stop in that pass, whichever area was drawn first.
//! * The card's frames are taken in before the conversation is drawn ([`BrowserFeature::inline_begin`]),
//!   and nowhere else, so a frame is never taken twice and never waits for the Browser tab.
//! * The picture the card showed before it became live is kept here and given back to the board
//!   when it ends ([`BrowserFeature::close_inline`]).
use std::time::Duration;

use egui::TextureHandle;
use workbench_protocol::namespaces::artifacts::ArtifactRef;

use super::{
    BrowserFeature, FeatureContext, LOST_CONNECTION, MAX_PREVIEWS, PaneRoom, Phase, Preview,
    PreviewId, input::Surface, send_resize,
};
use crate::core_client::inline_live::{
    CardKey, Declared, InlineSignal, InlineView, PageSize, Stage,
};

pub(super) struct Inline {
    pub card: CardKey,
    pub preview: PreviewId,
    /// The picture the card showed when it was pressed (the same texture the board holds).
    pub still: Option<TextureHandle>,
    /// What the card said in the frame just drawn; taken by the drive step.
    pub declared: Option<Declared>,
    /// The page is shown enlarged, in the window's modal instead of the card.
    pub enlarged: bool,
    /// Names this page as it is now: a new one for every page and for every enlargement.
    pub epoch: u64,
}

impl BrowserFeature {
    pub(super) fn is_inline(&self, id: PreviewId) -> bool {
        self.inline
            .as_ref()
            .is_some_and(|inline| inline.preview == id)
    }

    pub(super) fn pane_room(&self) -> PaneRoom {
        match (&self.local, self.scope()) {
            (super::Local::Running(local), Some(scope)) => local.pane_room(scope),
            _ => PaneRoom::Free,
        }
    }

    fn wake_window(&self) {
        if let Some(repaint) = &self.repaint {
            repaint();
        }
    }

    /// Whether a renderer can run a page in this window: a window nobody gave one to shows every
    /// page as its source only.
    pub(in crate::core_client) fn can_run_pages(&self) -> bool {
        !matches!(self.local, super::Local::Unconfigured)
    }

    /// What the cards read of the live page.
    pub(in crate::core_client) fn inline_view(&self) -> Option<InlineView<'_>> {
        let inline = self.inline.as_ref()?;
        let p = &self.previews[self.index(inline.preview)?];
        let stage = match &p.phase {
            Phase::Open => Stage::Live,
            Phase::Lost(why) => Stage::Lost(why),
            Phase::Unavailable(why) => Stage::Unavailable(why),
            _ => Stage::Loading,
        };
        Some(InlineView {
            card: &inline.card,
            stage,
            frame: p.picture.texture(),
            still: inline.still.as_ref(),
            enlarged: inline.enlarged,
            epoch: inline.epoch,
        })
    }

    /// Before the conversation is drawn: the page's answers and its newest frame.
    pub(in crate::core_client) fn inline_begin(&mut self, egui_ctx: &egui::Context) {
        let Some(idx) = self.inline.as_ref().and_then(|i| self.index(i.preview)) else {
            return;
        };
        self.poll();
        self.ingest_preview(idx, egui_ctx);
    }

    /// After the conversation is drawn: what its cards asked for and said.
    pub(in crate::core_client) fn inline_end(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        signals: Vec<InlineSignal>,
    ) {
        for signal in signals {
            match signal {
                InlineSignal::Activate {
                    card,
                    artifact,
                    viewport,
                } => self.activate(ctx, card, artifact, viewport),
                InlineSignal::Declared(declared) => {
                    // Only the card that is the page speaks for it.
                    if let Some(inline) = self
                        .inline
                        .as_mut()
                        .filter(|inline| inline.card == declared.card)
                    {
                        inline.declared = Some(*declared);
                    }
                }
                InlineSignal::Stop => {
                    self.close_inline(ctx);
                    self.wake_window();
                }
                InlineSignal::Reopen => self.reopen_inline(),
                InlineSignal::Enlarge {
                    card,
                    artifact,
                    viewport,
                } => self.enlarge(ctx, card, artifact, viewport),
                InlineSignal::Shrink => self.shrink(ctx),
            }
        }
    }

    /// `card` is shown enlarged. The page that already runs in it stays as it is (nothing is
    /// read again and no second page is made); any other card becomes the page first.
    fn enlarge(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        card: CardKey,
        artifact: ArtifactRef,
        viewport: PageSize,
    ) {
        if self
            .inline
            .as_ref()
            .is_none_or(|inline| inline.card != card)
        {
            self.activate(ctx, card, artifact, viewport);
        }
        self.next_epoch += 1;
        if let Some(inline) = self.inline.as_mut() {
            inline.enlarged = true;
            inline.epoch = self.next_epoch;
        }
        self.wake_window();
    }

    /// The enlarged page goes back into its card and keeps running there. A page that is gone
    /// for good has nothing to keep: its card shows the picture it had.
    fn shrink(&mut self, ctx: &mut FeatureContext<'_>) {
        let gone = self
            .inline_view()
            .is_some_and(|view| matches!(view.stage, Stage::Lost(_) | Stage::Unavailable(_)));
        if gone {
            self.close_inline(ctx);
        } else if let Some(inline) = self.inline.as_mut() {
            inline.enlarged = false;
        }
        self.wake_window();
    }

    /// `card` becomes the live page, and the one that was ends.
    fn activate(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        card: CardKey,
        artifact: ArtifactRef,
        viewport: PageSize,
    ) {
        let board = ctx.cache().card_snapshots.handle();
        let same_page = self
            .inline
            .as_ref()
            .and_then(|inline| self.index(inline.preview))
            .is_some_and(|idx| self.previews[idx].artifact == artifact);
        // The picture of the card pressed is taken before the one that ends is put back: that may
        // push a full board's oldest out, and it may be this one.
        let before = (!same_page).then(|| board.texture(&artifact));
        self.close_inline(ctx);
        let still = before.unwrap_or_else(|| board.texture(&artifact));
        self.next_preview += 1;
        let id = self.next_preview;
        let mut p = Preview::new(id, artifact);
        p.want_viewport = Some(viewport_of(viewport));
        if !self.online {
            p.phase = Phase::Lost(LOST_CONNECTION.to_owned());
        } else if self.previews.len() >= MAX_PREVIEWS {
            p.phase = Phase::Lost(format!(
                "All {MAX_PREVIEWS} previews are open. Close one in the Browser pane."
            ));
        }
        self.previews.push(p);
        self.next_epoch += 1;
        self.inline = Some(Inline {
            card,
            preview: id,
            still,
            declared: None,
            enlarged: false,
            epoch: self.next_epoch,
        });
        self.sync_foreground();
        self.wake_window();
    }

    /// The live page ends and its card shows the picture it had before: the picture goes back
    /// to the board of the projection now shown.
    pub(super) fn close_inline(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(inline) = self.inline.take() else {
            return;
        };
        let artifact = self
            .index(inline.preview)
            .map(|idx| self.previews[idx].artifact.clone());
        self.remove_preview(inline.preview, ctx);
        if let (Some(still), Some(artifact)) = (inline.still, artifact) {
            ctx.cache()
                .card_snapshots
                .restore(&artifact, still, self.snapshots.wanted());
        }
        self.wake_window();
    }

    fn reopen_inline(&mut self) {
        let Some(idx) = self.inline.as_ref().and_then(|i| self.index(i.preview)) else {
            return;
        };
        let p = &mut self.previews[idx];
        if matches!(p.phase, Phase::Lost(_) | Phase::Unavailable(_)) {
            p.drop_page();
            p.head = None;
            p.source = None;
            p.status = None;
            p.phase = Phase::Waiting;
            self.wake_window();
        }
    }

    /// The live page's turn, once a pass after every area has been drawn. Returns when to come
    /// back if a resize had to wait.
    pub(in crate::core_client) fn drive_inline(
        &mut self,
        ctx: &mut FeatureContext<'_>,
    ) -> Option<Duration> {
        let now = self.clock.now();
        let (id, declared) = {
            let inline = self.inline.as_mut()?;
            (inline.preview, inline.declared.take())
        };
        let Some(idx) = self.index(id) else {
            self.inline = None;
            return None;
        };
        self.poll();
        if let Some(declared) = &declared {
            self.previews[idx].want_viewport = Some(viewport_of(declared.viewport));
        }
        if self.previews[idx].phase == Phase::Starting {
            self.open_local(idx);
        }
        self.start_read(ctx, true);

        let (visible, focused) = declared
            .as_ref()
            .map_or((false, false), |d| (d.visible, d.focused));
        let p = &mut self.previews[idx];
        let shown = visible && focused;
        if p.focused && !shown {
            p.translator.release_all(&mut p.input);
        }
        p.focused = shown;
        let open = p.is_open();
        if visible
            && open
            && let Some(declared) = &declared
            && let Some(surface) = declared.surface
        {
            let css = match (p.shown, p.viewport) {
                (Some([w, h]), _) => Some(egui::vec2(w as f32, h as f32)),
                (None, Some(viewport)) => {
                    Some(egui::vec2(viewport.width as f32, viewport.height as f32))
                }
                _ => None,
            };
            if let Some(css) = css {
                let surface = Surface {
                    rect: surface.rect,
                    css,
                    hovered: surface.hovered,
                    focused: declared.focused,
                    time: surface.time,
                    hover_pos: surface.hover_pos,
                };
                p.translator
                    .translate(&declared.events, &surface, &mut p.input);
            }
        }
        // Going on screen, the page is shown before its input arrives; going off, the input
        // (the release of what is held) leaves while the tab is still shown, then it is hidden.
        let mut retry = None;
        if let Some(tab) = &p.tab {
            if visible && !p.told_visible {
                tab.set_visible(true);
                p.told_visible = true;
            }
            if open {
                while let Some(input) = p.input.pop() {
                    tab.input(input);
                }
            }
            if !visible && p.told_visible {
                tab.set_visible(false);
                p.told_visible = false;
                p.picture.clear();
                p.shown = None;
            }
        }
        if open {
            retry = send_resize(p, now).map(|at| at.saturating_duration_since(now));
        }
        self.sync_foreground();
        retry
    }
}

fn viewport_of(size: PageSize) -> renderer_ipc::Viewport {
    renderer_ipc::Viewport {
        width: size.width,
        height: size.height,
    }
}

impl From<renderer_ipc::Viewport> for PageSize {
    fn from(viewport: renderer_ipc::Viewport) -> Self {
        Self {
            width: viewport.width,
            height: viewport.height,
        }
    }
}
