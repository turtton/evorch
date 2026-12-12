//! Shift+click on a tab closes it, before the dock can take the click.
//!
//! The dock brings a clicked tab forward and draws its body in the same frame, so a click
//! that is to close a tab must not reach it. [`ShiftClose`] is an egui plugin: it reads the
//! frame's input before egui does, takes the press and release of a Shift+click on a tab
//! button the dock drew in the last frame out of it, and leaves the tab to the window, which
//! closes it before it draws the dock.
//!
//! A press that was taken is never given back, so its release is taken as well; whether the
//! tab closes is decided separately: the pointer must not have gone further than egui's click
//! distance, and the same tab must still be what is pressable under the release.
use egui::{Context, Event, LayerId, PointerButton, Pos2, RawInput, Rect};

use super::shell::CoreTab;

/// A tab button as the dock drew it.
#[derive(Clone, Copy, PartialEq)]
struct Button {
    tab: CoreTab,
    rect: Rect,
    layer: LayerId,
}

/// A press that was taken out of the input, until its release.
struct Capture {
    button: Button,
    origin: Pos2,
    /// Whether it can still be a click: not after the pointer went too far, or was lost.
    click: bool,
}

#[derive(Default)]
pub struct ShiftClose {
    /// The buttons of closable tabs drawn since [`Self::begin_frame`], which are the ones of
    /// the last frame until the next one starts drawing.
    drawn: Vec<Button>,
    pressed: Option<Capture>,
    /// The tabs whose Shift+click was completed, not closed yet.
    closes: Vec<CoreTab>,
}

impl egui::Plugin for ShiftClose {
    fn debug_name(&self) -> &'static str {
        "evorch::ShiftClose"
    }

    fn input_hook(&mut self, ctx: &Context, input: &mut RawInput) {
        let max_click_dist = ctx.options(|options| options.input_options.max_click_dist);
        let events = std::mem::take(&mut input.events);
        input.events = events
            .into_iter()
            .filter(|event| !self.takes(ctx, max_click_dist, event))
            .collect();
    }
}

impl ShiftClose {
    /// The plugin of `ctx`, registered when it is not yet.
    pub fn with<R>(ctx: &Context, f: impl FnOnce(&mut Self) -> R) -> R {
        let plugin = ctx.plugin_or_default::<Self>();
        let mut guard = plugin.lock();
        f(&mut guard)
    }

    /// At the start of a frame's drawing: what the dock draws now replaces the last frame's.
    pub fn begin_frame(&mut self) {
        self.drawn.clear();
    }

    /// A closable tab's button, as the dock has just drawn it. `rect` is the part of it that
    /// can be pressed.
    pub fn note(&mut self, tab: CoreTab, rect: Rect, layer: LayerId) {
        self.drawn.push(Button { tab, rect, layer });
    }

    /// The tabs to close now.
    pub fn take_closes(&mut self) -> Vec<CoreTab> {
        std::mem::take(&mut self.closes)
    }

    /// Whether `event` is the press or release of a Shift+click on a tab, which is then not
    /// passed on to egui.
    fn takes(&mut self, ctx: &Context, max_click_dist: f32, event: &Event) -> bool {
        match event {
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers,
            } => {
                // A press while one is still held back means its release was lost.
                self.pressed = None;
                if !modifiers.shift {
                    return false;
                }
                self.pressed = self.button_at(ctx, *pos).map(|button| Capture {
                    button,
                    origin: *pos,
                    click: true,
                });
                self.pressed.is_some()
            }
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                ..
            } => {
                let Some(capture) = self.pressed.take() else {
                    return false;
                };
                let steady = capture.origin.distance(*pos) <= max_click_dist;
                if capture.click && steady && self.button_at(ctx, *pos) == Some(capture.button) {
                    self.closes.push(capture.button.tab);
                }
                true
            }
            Event::PointerMoved(pos) => {
                if let Some(capture) = &mut self.pressed
                    && capture.origin.distance(*pos) > max_click_dist
                {
                    capture.click = false;
                }
                false
            }
            Event::PointerGone | Event::WindowFocused(false) => {
                if let Some(capture) = &mut self.pressed {
                    capture.click = false;
                }
                false
            }
            _ => false,
        }
    }

    /// The button under `pos`, unless something drawn over it is.
    fn button_at(&self, ctx: &Context, pos: Pos2) -> Option<Button> {
        let layer = ctx.layer_id_at(pos)?;
        self.drawn
            .iter()
            .find(|button| button.layer == layer && button.rect.contains(pos))
            .copied()
    }
}

#[cfg(test)]
mod tests {
    use egui::{Id, Key, Modifiers, Order, Plugin as _, pos2, vec2};

    use super::*;
    use crate::core_client::features::FeatureId;

    const BROWSER: CoreTab = CoreTab::Feature(FeatureId::Browser);
    const ARTIFACTS: CoreTab = CoreTab::Feature(FeatureId::Artifacts);
    const MAX: f32 = 6.0;

    /// Two buttons side by side, 40 wide and 24 tall, in a layer the context has drawn.
    struct Bar {
        ctx: Context,
        layer: LayerId,
        plugin: ShiftClose,
    }

    fn run(ctx: &Context, mut show: impl FnMut(&Context)) {
        let mut output = ctx.run_ui(RawInput::default(), |ui| show(ui.ctx()));
        output.textures_delta.clear();
    }

    fn area(ctx: &Context, id: &'static str, order: Order, at: Pos2, size: egui::Vec2) -> LayerId {
        egui::Area::new(Id::unique(id))
            .order(order)
            .fixed_pos(at)
            .show(ctx, |ui| {
                ui.allocate_space(size);
            })
            .response
            .layer_id
    }

    fn bar_layer() -> LayerId {
        LayerId::new(Order::Middle, Id::unique("bar"))
    }

    fn new_bar() -> Bar {
        let ctx = Context::default();
        let layer = bar_layer();
        for _ in 0..2 {
            run(&ctx, |ctx| {
                area(ctx, "bar", Order::Middle, pos2(0.0, 0.0), vec2(100.0, 40.0));
            });
        }
        let mut plugin = ShiftClose::default();
        plugin.note(
            BROWSER,
            Rect::from_min_size(pos2(0.0, 0.0), vec2(40.0, 24.0)),
            layer,
        );
        plugin.note(
            ARTIFACTS,
            Rect::from_min_size(pos2(48.0, 0.0), vec2(40.0, 24.0)),
            layer,
        );
        Bar { ctx, layer, plugin }
    }

    impl Bar {
        /// Two frames, as a window draws them before a button is let go: the bar and `extra`.
        fn frames(&self, mut extra: impl FnMut(&Context)) {
            for _ in 0..2 {
                run(&self.ctx, |ctx| {
                    area(ctx, "bar", Order::Middle, pos2(0.0, 0.0), vec2(100.0, 40.0));
                    extra(ctx);
                });
            }
        }

        fn filter(&mut self, events: Vec<Event>) -> Vec<Event> {
            let mut input = RawInput {
                events,
                ..RawInput::default()
            };
            self.plugin.input_hook(&self.ctx, &mut input);
            input.events
        }

        fn closes(&mut self) -> Vec<CoreTab> {
            self.plugin.take_closes()
        }
    }

    fn button(pos: Pos2, pressed: bool, shift: bool) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: if shift {
                Modifiers::SHIFT
            } else {
                Modifiers::NONE
            },
        }
    }

    const ON_BROWSER: Pos2 = pos2(20.0, 12.0);
    const ON_ARTIFACTS: Pos2 = pos2(68.0, 12.0);

    fn has_primary_button(events: &[Event]) -> bool {
        events.iter().any(|event| {
            matches!(
                event,
                Event::PointerButton {
                    button: PointerButton::Primary,
                    ..
                }
            )
        })
    }

    // Given: a bar of two tab buttons
    // When: a Shift+click, with pointer moves, a key, text, an IME commit, a right button and
    //       a modifier change around it, is filtered
    // Then: the primary press and release are gone and the tab is to be closed; every other
    //       event is kept, in its order
    #[test]
    fn only_the_primary_press_and_release_of_a_shift_click_are_taken() {
        let mut bar = new_bar();
        let others = vec![
            Event::PointerMoved(ON_BROWSER),
            Event::ModifiersChanged(Modifiers::SHIFT),
            Event::Key {
                key: Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::SHIFT,
            },
            Event::Text("a".into()),
            Event::Ime(egui::ImeEvent::Commit("あ".into())),
            Event::PointerButton {
                pos: ON_BROWSER,
                button: PointerButton::Secondary,
                pressed: true,
                modifiers: Modifiers::SHIFT,
            },
        ];
        let mut events = others[..4].to_vec();
        events.push(button(ON_BROWSER, true, true));
        events.push(others[4].clone());
        events.push(button(ON_BROWSER, false, true));
        events.push(others[5].clone());

        let kept = bar.filter(events);

        assert!(!has_primary_button(&kept), "{kept:?}");
        assert_eq!(kept.len(), others.len());
        for (kept, expected) in kept.iter().zip(&others) {
            assert_eq!(format!("{kept:?}"), format!("{expected:?}"));
        }
        assert_eq!(bar.closes(), [BROWSER]);
    }

    // Given: the same bar
    // When: a click without Shift, a Shift+click beside the buttons, and a Shift press after a
    //       plain one are filtered
    // Then: all of them are passed on and nothing is to be closed
    #[test]
    fn other_clicks_are_left_to_egui() {
        let mut bar = new_bar();
        for events in [
            vec![
                button(ON_BROWSER, true, false),
                button(ON_BROWSER, false, false),
            ],
            vec![
                button(pos2(90.0, 30.0), true, true),
                button(pos2(90.0, 30.0), false, true),
            ],
            vec![
                button(ON_BROWSER, true, false),
                button(ON_BROWSER, false, true),
            ],
        ] {
            let kept = bar.filter(events.clone());
            assert_eq!(kept.len(), events.len(), "{events:?}");
        }
        assert!(bar.closes().is_empty());
    }

    // Given: a Shift press on a tab
    // When: the pointer goes beyond the click distance and comes back, in one input and over
    //       several, and when it goes exactly as far as the distance
    // Then: the release is taken and nothing closes after going beyond, and a tab closes after
    //       going no further than the distance
    #[test]
    fn a_pointer_that_went_too_far_never_makes_a_click_again() {
        for events in [
            vec![
                button(ON_BROWSER, true, true),
                Event::PointerMoved(ON_BROWSER + vec2(MAX + 0.5, 0.0)),
                Event::PointerMoved(ON_BROWSER),
                button(ON_BROWSER, false, true),
            ],
            vec![
                button(ON_BROWSER, true, true),
                Event::PointerMoved(ON_BROWSER + vec2(0.0, 80.0)),
                Event::PointerMoved(ON_BROWSER),
                button(ON_BROWSER, false, true),
            ],
        ] {
            let mut bar = new_bar();
            let kept = bar.filter(events);
            assert!(!has_primary_button(&kept), "{kept:?}");
            assert!(bar.closes().is_empty());
        }

        let mut bar = new_bar();
        let mut kept = bar.filter(vec![button(ON_BROWSER, true, true)]);
        kept.extend(bar.filter(vec![Event::PointerMoved(ON_BROWSER + vec2(0.0, 40.0))]));
        kept.extend(bar.filter(vec![Event::PointerMoved(ON_BROWSER)]));
        kept.extend(bar.filter(vec![button(ON_BROWSER, false, true)]));
        assert!(!has_primary_button(&kept), "{kept:?}");
        assert!(bar.closes().is_empty());

        let mut bar = new_bar();
        let kept = bar.filter(vec![
            button(ON_BROWSER, true, true),
            Event::PointerMoved(ON_BROWSER + vec2(MAX, 0.0)),
            button(ON_BROWSER + vec2(MAX, 0.0), false, true),
        ]);
        assert!(!has_primary_button(&kept), "{kept:?}");
        assert_eq!(bar.closes(), [BROWSER]);
    }

    // Given: a Shift press on a tab
    // When: the button is released beyond the distance without a move, outside the button, over
    //       the other button, or over a different tab that has taken the place
    // Then: the release is taken and nothing closes
    #[test]
    fn a_release_elsewhere_is_taken_and_closes_nothing() {
        let mut bar = new_bar();
        for release in [pos2(20.0, 12.0 + MAX + 1.0), pos2(41.0, 12.0)] {
            let kept = bar.filter(vec![
                button(ON_BROWSER, true, true),
                button(release, false, true),
            ]);
            assert!(!has_primary_button(&kept), "{release:?}");
        }
        let kept = bar.filter(vec![
            button(ON_ARTIFACTS, true, true),
            Event::PointerMoved(ON_BROWSER),
            button(ON_BROWSER, false, true),
        ]);
        assert!(!has_primary_button(&kept));
        assert!(bar.closes().is_empty());

        // The button under the pointer is another tab's by the time of the release.
        bar.filter(vec![button(ON_BROWSER, true, true)]);
        bar.plugin.begin_frame();
        let layer = bar.layer;
        bar.plugin.note(
            ARTIFACTS,
            Rect::from_min_size(pos2(0.0, 0.0), vec2(40.0, 24.0)),
            layer,
        );
        let kept = bar.filter(vec![button(ON_BROWSER, false, true)]);
        assert!(!has_primary_button(&kept));
        assert!(bar.closes().is_empty());

        // And with the tab gone altogether.
        bar.plugin.begin_frame();
        let layer = bar.layer;
        bar.plugin.note(
            ARTIFACTS,
            Rect::from_min_size(pos2(48.0, 0.0), vec2(40.0, 24.0)),
            layer,
        );
        bar.filter(vec![button(ON_ARTIFACTS, true, true)]);
        bar.plugin.begin_frame();
        let kept = bar.filter(vec![button(ON_ARTIFACTS, false, true)]);
        assert!(!has_primary_button(&kept));
        assert!(bar.closes().is_empty());
    }

    // Given: a Shift press on a tab
    // When: a modal, or a popup over the tab, is drawn before the release, and when only a
    //       popup beside the tab is
    // Then: over the tab the release is taken and nothing closes; beside it the tab closes. A
    //       modal that is already open takes no press
    #[test]
    fn what_is_drawn_over_the_tab_after_the_press_stops_the_close() {
        let mut bar = new_bar();
        bar.filter(vec![button(ON_BROWSER, true, true)]);
        bar.frames(|ctx| {
            egui::Modal::new(Id::unique("modal")).show(ctx, |ui| {
                ui.label("modal");
            });
        });
        let kept = bar.filter(vec![button(ON_BROWSER, false, true)]);
        assert!(!has_primary_button(&kept));
        assert!(bar.closes().is_empty());

        // The modal is still open: a new press is left to egui (which the modal blocks).
        let kept = bar.filter(vec![button(ON_BROWSER, true, true)]);
        assert!(has_primary_button(&kept));
        assert!(bar.closes().is_empty());

        let mut bar = new_bar();
        bar.filter(vec![button(ON_BROWSER, true, true)]);
        bar.frames(|ctx| {
            area(
                ctx,
                "popup",
                Order::Foreground,
                pos2(10.0, 4.0),
                vec2(20.0, 10.0),
            );
        });
        let kept = bar.filter(vec![button(ON_BROWSER, false, true)]);
        assert!(!has_primary_button(&kept));
        assert!(bar.closes().is_empty());

        let mut bar = new_bar();
        bar.filter(vec![button(ON_BROWSER, true, true)]);
        bar.frames(|ctx| {
            area(
                ctx,
                "popup",
                Order::Foreground,
                pos2(60.0, 40.0),
                vec2(20.0, 10.0),
            );
        });
        let kept = bar.filter(vec![button(ON_BROWSER, false, true)]);
        assert!(!has_primary_button(&kept));
        assert_eq!(bar.closes(), [BROWSER]);
    }

    // Given: a Shift press on a tab
    // When: Shift is let go before the release; the pointer leaves or the window loses focus
    //       before it; the release never comes and another press does
    // Then: letting go of Shift still closes; leaving or losing focus closes nothing and the
    //       late release is taken; a press after a lost release is neither taken by the old
    //       one nor does the old one close anything
    #[test]
    fn a_press_ends_with_its_own_release_whatever_happens_between() {
        let mut bar = new_bar();
        let kept = bar.filter(vec![
            button(ON_BROWSER, true, true),
            Event::ModifiersChanged(Modifiers::NONE),
            button(ON_BROWSER, false, false),
        ]);
        assert!(!has_primary_button(&kept));
        assert_eq!(bar.closes(), [BROWSER]);

        for interruption in [Event::PointerGone, Event::WindowFocused(false)] {
            let kept = bar.filter(vec![
                button(ON_BROWSER, true, true),
                interruption,
                button(ON_BROWSER, false, true),
            ]);
            assert!(!has_primary_button(&kept));
            assert!(bar.closes().is_empty());
        }

        bar.filter(vec![button(ON_BROWSER, true, true)]);
        let kept = bar.filter(vec![
            button(ON_ARTIFACTS, true, false),
            button(ON_ARTIFACTS, false, false),
        ]);
        assert_eq!(kept.len(), 2, "the press after a lost release was taken");
        assert!(bar.closes().is_empty());
    }
}
