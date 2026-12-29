//! When a pane is looked at again.
//!
//! Some panes show what is read from files outside the core (the MCP configuration, the settings
//! file, the rules files behind a context preview). Nothing announces an edit of those, so they are
//! read when the person turns to the pane: it is drawn after it was not, or the window it is
//! drawn in gets the focus back, as it does when the person comes from an editor. Both are what
//! egui already knows, on the desktop and on the Web alike.

/// Whether a drawing is one the pane's files are to be read again for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shown {
    /// The first drawing ever.
    First,
    /// The pane, or the window it is in, came back.
    Again,
    /// Nothing changed since the last drawing.
    Still,
}

#[derive(Default)]
pub(super) struct Reshown {
    /// The last frame the pane was drawn in.
    frame: Option<u64>,
    focused: bool,
    /// The focus was lost while a read was under way.
    lost_while_reading: bool,
}

impl Reshown {
    /// A pane that is drawn already and stays so.
    #[cfg(test)]
    pub(super) fn drawn() -> Self {
        Self {
            frame: Some(u64::MAX - 1),
            focused: true,
            lost_while_reading: false,
        }
    }

    /// To be called on every drawing of the pane. `reading`: a read this caused is under way. A
    /// read may make the operating system ask the person something (a keychain that is locked),
    /// which takes the focus from the window; the focus that comes back after that is not a
    /// reason to read, or the question would come back with it for ever.
    pub(super) fn observe(&mut self, ctx: &egui::Context, reading: bool) -> Shown {
        let frame = ctx.cumulative_frame_nr();
        let focused = ctx.input(|input| input.focused);
        let last = self.frame.replace(frame);
        let was_focused = std::mem::replace(&mut self.focused, focused);
        if was_focused && !focused {
            self.lost_while_reading = reading;
        }
        let returned = !was_focused && focused && !std::mem::take(&mut self.lost_while_reading);
        match last {
            None => Shown::First,
            Some(last) if frame > last + 1 || returned => Shown::Again,
            Some(_) => Shown::Still,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Draws one frame of a window that has the focus or not; the pane is in it or not.
    fn frame(
        ctx: &egui::Context,
        focused: bool,
        pane: Option<(&mut Reshown, bool)>,
    ) -> Option<Shown> {
        let input = egui::RawInput {
            focused,
            ..Default::default()
        };
        let mut shown = None;
        let mut pane = pane;
        let mut output = ctx.run_ui(input, |ui| {
            if let Some((reshown, reading)) = pane.take() {
                shown = Some(reshown.observe(ui.ctx(), reading));
            }
        });
        output.textures_delta.clear();
        shown
    }

    #[test]
    fn a_pane_comes_back_once_each_time_it_is_drawn_after_it_was_not() {
        let ctx = egui::Context::default();
        let mut pane = Reshown::default();
        assert_eq!(
            frame(&ctx, true, Some((&mut pane, false))),
            Some(Shown::First)
        );
        assert_eq!(
            frame(&ctx, true, Some((&mut pane, false))),
            Some(Shown::Still)
        );
        frame(&ctx, true, None);
        frame(&ctx, true, None);
        assert_eq!(
            frame(&ctx, true, Some((&mut pane, false))),
            Some(Shown::Again)
        );
        assert_eq!(
            frame(&ctx, true, Some((&mut pane, false))),
            Some(Shown::Still)
        );
    }

    #[test]
    fn a_window_that_gets_the_focus_back_brings_its_pane_back_once() {
        let ctx = egui::Context::default();
        let mut pane = Reshown::default();
        frame(&ctx, true, Some((&mut pane, false)));
        assert_eq!(
            frame(&ctx, false, Some((&mut pane, false))),
            Some(Shown::Still)
        );
        assert_eq!(
            frame(&ctx, true, Some((&mut pane, false))),
            Some(Shown::Again)
        );
        assert_eq!(
            frame(&ctx, true, Some((&mut pane, false))),
            Some(Shown::Still)
        );
    }

    #[test]
    fn a_focus_lost_to_a_question_of_the_read_itself_does_not_read_again() {
        let ctx = egui::Context::default();
        let mut pane = Reshown::default();
        frame(&ctx, true, Some((&mut pane, true)));
        assert_eq!(
            frame(&ctx, false, Some((&mut pane, true))),
            Some(Shown::Still)
        );
        assert_eq!(
            frame(&ctx, true, Some((&mut pane, false))),
            Some(Shown::Still)
        );
        // The next time the person leaves and comes back counts again.
        frame(&ctx, false, Some((&mut pane, false)));
        assert_eq!(
            frame(&ctx, true, Some((&mut pane, false))),
            Some(Shown::Again)
        );
    }
}
