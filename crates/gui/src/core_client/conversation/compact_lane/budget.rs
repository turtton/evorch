use crate::theme::tokens::{SP_1, SP_2, TOUCH_TARGET, WEB_CONTROL};

pub(in crate::core_client::conversation) const MIN_INLINE_INPUT: f32 = 96.0;
const COMFORTABLE_INPUT: f32 = 140.0;

pub(in crate::core_client::conversation) fn inline_side_reclaim(inner_width: f32) -> f32 {
    if inner_width < 280.0 {
        SP_2 - SP_1
    } else {
        0.0
    }
}

pub(in crate::core_client::conversation) struct Height {
    pub stacked: bool,
    pub send_fits: bool,
    pub input: f32,
    pub summary: bool,
}

pub(in crate::core_client::conversation) fn height(
    after_notices: f32,
    wanted: f32,
    min_input: f32,
    preferred_question: f32,
    find: f32,
) -> Height {
    let actions = SP_1 + WEB_CONTROL;
    let stacked = after_notices >= WEB_CONTROL + actions;
    let extra = if stacked { actions } else { 0.0 };
    let free = after_notices - extra;
    let question = preferred_question.min((free - WEB_CONTROL).max(0.0));
    let input = wanted.min((free - question).max(min_input));
    let summary = free - question - input.max(WEB_CONTROL) >= summary_room(find);
    Height {
        stacked,
        send_fits: free >= WEB_CONTROL,
        input,
        summary,
    }
}

pub(in crate::core_client::conversation) fn summary_room(find: f32) -> f32 {
    TOUCH_TARGET + SP_1 + find
}

#[derive(Clone, Copy)]
pub(in crate::core_client::conversation) struct Inline {
    pub settings: bool,
    pub expand: bool,
    pub paste: bool,
    pub input: f32,
}

pub(in crate::core_client::conversation) fn inline(
    width: f32,
    send: f32,
    paste: f32,
    gap: f32,
    settings_open: bool,
) -> Inline {
    let mut input = (width - send - gap).max(0.0);
    let mut offer = |width: f32, reserve: f32| {
        if width <= 0.0 || input - width - gap < reserve {
            return false;
        }
        input -= width + gap;
        true
    };
    let settings = offer(
        WEB_CONTROL,
        if settings_open {
            MIN_INLINE_INPUT
        } else {
            COMFORTABLE_INPUT
        },
    );
    let expand = offer(WEB_CONTROL, COMFORTABLE_INPUT);
    let paste = offer(paste, COMFORTABLE_INPUT);
    Inline {
        settings,
        expand,
        paste,
        input,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_height_keeps_the_stack_threshold_and_never_spends_reserved_space_twice() {
        for height_px in 100..=900 {
            for notices in [0.0, 22.0, 40.0, 85.0, 150.0] {
                let available = height_px as f32 - 70.0 - notices;
                for wanted in [32.0, 40.0, 85.0, 108.0] {
                    for question in [0.0, TOUCH_TARGET] {
                        for find in [0.0, 38.0] {
                            let fit = height(available, wanted, 32.0, question, find);
                            assert_eq!(fit.stacked, available >= 2.0 * WEB_CONTROL + SP_1);
                            assert!(fit.input >= 32.0 && fit.input <= wanted);
                            let editor_and_actions = fit.input.max(WEB_CONTROL)
                                + if fit.stacked { WEB_CONTROL + SP_1 } else { 0.0 };
                            if fit.send_fits {
                                assert!(editor_and_actions <= available);
                            }
                            if fit.summary {
                                assert!(editor_and_actions + summary_room(find) <= available);
                            }
                        }
                    }
                }
            }
        }
    }

    // Given: the Web's controls drawn WEB_CONTROL wide with a gap of SP_1 between them
    // Then: each takes presses as far as a touch target, and two neighbours' areas meet at the
    //       middle of the gap without overlapping
    #[test]
    fn control_hit_areas_are_touch_targets_that_split_the_gap_between_neighbours() {
        use crate::theme::tokens::WEB_HIT_SLOP;
        assert_eq!(WEB_CONTROL + 2.0 * WEB_HIT_SLOP, TOUCH_TARGET);
        assert_eq!(2.0 * WEB_HIT_SLOP, SP_1);
    }

    #[test]
    fn inline_optional_buttons_never_steal_the_readable_input() {
        for width_px in 280..=900 {
            let inner = width_px as f32 - 58.0;
            let width = inner + 2.0 * inline_side_reclaim(inner);
            let send = WEB_CONTROL;
            for open in [false, true] {
                let row = inline(width, send, WEB_CONTROL, SP_1, open);
                let mandatory = send + SP_1;
                let optional = [row.settings, row.expand, row.paste]
                    .into_iter()
                    .map(|on| if on { WEB_CONTROL + SP_1 } else { 0.0 })
                    .sum::<f32>();
                assert_eq!(row.input + mandatory + optional, width);
                if width - mandatory >= MIN_INLINE_INPUT {
                    assert!(row.input >= MIN_INLINE_INPUT);
                }
                if row.expand || row.paste || row.settings && !open {
                    assert!(row.input >= COMFORTABLE_INPUT);
                }
            }
        }
    }
}
