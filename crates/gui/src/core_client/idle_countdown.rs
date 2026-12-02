//! The time left before an idle conversation is compacted, as the core planned it.
//!
//! The core sends one planned moment per reservation (`RunSummary::idle_compact_due_at`) and
//! sends nothing as it comes closer: the minutes are counted down here, for display only.
//! Nothing on this screen decides whether a compaction starts.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use egui::Ui;
use workbench_protocol::wire::UnixMillis;

use crate::theme::{icons, text::muted, tokens::*};

const MINUTE_MS: u64 = 60_000;
/// Never asks for a repaint sooner than this, whatever the remainder.
const MIN_REPAINT: Duration = Duration::from_millis(250);

/// What the hover of the countdown says. The delay is counted from the last request; the
/// idle minute is a separate condition.
pub(crate) const HINT: &str = "This conversation is compacted when it is still waiting for input at this time, before its prompt cache expires. The time counts from the last request, and nothing starts before the conversation has been idle for a minute. Sending a message cancels it.";

/// Whole minutes left, rounded up, while there is time left.
pub(crate) fn minutes_left(due: UnixMillis, now_ms: u64) -> Option<u64> {
    let left = due.0.checked_sub(now_ms).filter(|left| *left > 0)?;
    Some(left.div_ceil(MINUTE_MS))
}

/// `12m`, or `None` when nothing is planned or the time has come.
pub(crate) fn short_label(due: Option<UnixMillis>, now_ms: u64) -> Option<String> {
    minutes_left(due?, now_ms).map(|minutes| format!("{minutes}m"))
}

/// How long until the label changes, so the screen is drawn again then and not before.
pub(crate) fn next_change(due: UnixMillis, now_ms: u64) -> Option<Duration> {
    let left = due.0.checked_sub(now_ms).filter(|left| *left > 0)?;
    let minutes = left.div_ceil(MINUTE_MS);
    let until = left - (minutes - 1) * MINUTE_MS;
    Some(Duration::from_millis(until).max(MIN_REPAINT))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// Draws the countdown if one is planned: `compact in 12m`, or `12m` where `full` is off
/// (the narrow Agents card). Nothing is drawn otherwise.
pub(crate) fn show(ui: &mut Ui, due: Option<UnixMillis>, full: bool) {
    show_at(ui, due, full, now_ms());
}

fn show_at(ui: &mut Ui, due: Option<UnixMillis>, full: bool, now_ms: u64) {
    let (Some(due), Some(short)) = (due, short_label(due, now_ms)) else {
        return;
    };
    let text = if full {
        format!("compact in {short}")
    } else {
        short
    };
    let label = text.clone();
    let response = ui.add(
        egui::Label::new(muted(icons::with_icon(icons::MOON, text)).size(FONT_SMALL))
            .sense(egui::Sense::hover())
            .wrap_mode(egui::TextWrapMode::Extend),
    );
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, label.clone()));
    response.on_hover_text(HINT);
    if let Some(after) = next_change(due, now_ms) {
        ui.ctx().request_repaint_after(after);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000;

    // Given: a planned moment 12 minutes (and a bit) away
    // When: the label is asked for as it comes closer
    // Then: it counts whole minutes rounded up, and disappears at the planned moment
    #[test]
    fn the_label_counts_minutes_up_and_hides_when_due() {
        let due = UnixMillis(NOW + 11 * MINUTE_MS + 1);
        assert_eq!(short_label(Some(due), NOW).as_deref(), Some("12m"));
        assert_eq!(short_label(Some(due), NOW + 1).as_deref(), Some("11m"));
        assert_eq!(
            short_label(Some(UnixMillis(NOW + 1)), NOW).as_deref(),
            Some("1m")
        );
        assert_eq!(short_label(Some(UnixMillis(NOW)), NOW), None);
        assert_eq!(short_label(Some(UnixMillis(NOW - 5)), NOW), None);
        assert_eq!(short_label(None, NOW), None);
    }

    // Given: a label that reads 12m
    // When: the next change is asked for
    // Then: it is the time until the minute rolls over, and not a repaint every frame
    #[test]
    fn the_next_change_is_the_next_minute_boundary() {
        let due = UnixMillis(NOW + 11 * MINUTE_MS + 20_000);
        assert_eq!(next_change(due, NOW), Some(Duration::from_millis(20_000)));
        assert_eq!(next_change(UnixMillis(NOW + 10), NOW), Some(MIN_REPAINT));
        assert_eq!(next_change(UnixMillis(NOW), NOW), None);
    }

    // Given: the hover text
    // When: it is read
    // Then: it counts from the last request and never from the start of the wait
    #[test]
    fn the_hint_counts_from_the_last_request() {
        assert!(HINT.contains("last request"));
        assert!(!HINT.contains("waiting for input from"));
        assert!(!HINT.contains("start of the wait"));
    }

    // Given: a planned moment, drawn in the full and the short form
    // When: the frame is run
    // Then: the full form reads `compact in 12m` and the short one `12m`; none draws nothing
    #[test]
    fn the_widget_draws_the_planned_time_only() {
        use egui_kittest::{Harness, kittest::Queryable};
        let due = Some(UnixMillis(NOW + 11 * MINUTE_MS + 1));
        let mut harness = Harness::new_ui(|ui| {
            show_at(ui, due, true, NOW);
            show_at(ui, due, false, NOW);
            show_at(ui, None, true, NOW);
        });
        harness.run_steps(2);
        harness.get_by_label("compact in 12m");
        harness.get_by_label("12m");
        assert_eq!(harness.query_all_by_label_contains("compact in").count(), 1);
        if let Ok(path) = std::env::var("EVORCH_CORE_CLIENT_CAPTURE") {
            let path = std::path::PathBuf::from(path);
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            harness
                .render()
                .unwrap()
                .save(path.with_file_name(format!("{stem}-countdown.png")))
                .unwrap();
        }
    }
}
