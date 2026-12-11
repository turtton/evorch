//! CPU, memory and disk bars at the right end of the footer, drawn like the quota bars. The
//! readings are the core's: they arrive as `SystemStats` and nothing here measures the machine.

pub mod stats;

use crate::panes::quota_footer::remaining_fill;
use crate::theme::text::muted;
use stats::{Usage, cpu_ratio, format_bytes};
use workbench_protocol::namespaces::diagnostics::SystemStats;

pub fn usage_label(today_cost: Option<String>) -> String {
    today_cost.map_or_else(|| "Usage".to_owned(), |cost| format!("{cost} today"))
}

/// A bar that fills as the machine gets busier, so the colour thresholds of the quota bars
/// (which warn as the remaining share falls) read the free share.
fn used_fill(ratio: f64) -> egui::Color32 {
    remaining_fill((1.0 - ratio) * 100.0)
}

fn percent(ratio: f64) -> f64 {
    ratio * 100.0
}

fn usage_line(usage: Usage) -> String {
    format!(
        "{} of {} used ({:.0}%)",
        format_bytes(usage.used),
        format_bytes(usage.total),
        percent(usage.ratio())
    )
}

/// The label, fill share and tooltip lines of each bar the reading has. A part the core could not
/// read has no bar: it is not drawn as an empty one.
fn bars(stats: &SystemStats) -> Vec<(&'static str, f64, Vec<String>)> {
    let mut bars = Vec::new();
    if let Some(points) = stats.cpu_basis_points {
        let ratio = cpu_ratio(points);
        bars.push((
            "CPU",
            ratio,
            vec![
                "CPU · load averaged over all cores".to_owned(),
                format!("{:.0}% in use", percent(ratio)),
            ],
        ));
    }
    if let Some(memory) = stats.memory.map(Usage::from) {
        bars.push((
            "Mem",
            memory.ratio(),
            vec!["Memory · system-wide".to_owned(), usage_line(memory)],
        ));
    }
    if let Some(storage) = stats.disk.map(Usage::from) {
        bars.push((
            "Disk",
            storage.ratio(),
            vec![
                "Storage · filesystem holding the core's data directory".to_owned(),
                usage_line(storage),
            ],
        ));
    }
    bars
}

/// Draws the bars of `stats` into a row laid out right to left, the last bar first. Returns
/// whether any bar was drawn.
fn show_bars(ui: &mut egui::Ui, stats: &SystemStats) -> bool {
    let bars = bars(stats);
    let drawn = !bars.is_empty();
    // The row is laid out right to left, so the last bar is added first, and each
    // bar before its label, which reads as "label: bar" in the order of `bars`.
    for (label, ratio, details) in bars.into_iter().rev() {
        let tooltip = |ui: &mut egui::Ui| {
            for line in &details {
                ui.label(line);
            }
        };
        // The ratio is clamped to 0..=1, which f32 represents.
        #[allow(clippy::cast_possible_truncation)]
        let fraction = ratio as f32;
        ui.add(
            egui::ProgressBar::new(fraction)
                .fill(used_fill(ratio))
                .desired_width(54.0)
                .desired_height(7.0),
        )
        .on_hover_ui(tooltip);
        ui.label(muted(label)).on_hover_ui(tooltip);
    }
    drawn
}

/// Lays out one footer row: `left` fills the row, and at its right end sit `status`, then a
/// divider and the bars of `stats` when there are any. `status` is drawn at the right edge when
/// no bar is, and both it and `left` have explicit ids, so the widget ids in them (an open
/// menu, say) survive the first reading arriving. Both closures get `context`, which only one
/// of them borrows at a time.
pub fn with_right_stats<C>(
    ui: &mut egui::Ui,
    stats: Option<&SystemStats>,
    context: &mut C,
    status: impl FnOnce(&mut egui::Ui, &mut C),
    left: impl FnOnce(&mut egui::Ui, &mut C),
) {
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if stats.is_some_and(|stats| show_bars(ui, stats)) {
                ui.separator();
            }
            ui.scope_builder(
                egui::UiBuilder::new()
                    .scope_id(ui.scope_id().with("system-footer-status"))
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
                |ui| status(ui, context),
            );
            ui.scope_builder(
                egui::UiBuilder::new()
                    .scope_id(ui.scope_id().with("system-footer-left"))
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| left(ui, context),
            );
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::tokens::palette;
    use egui_kittest::kittest::Queryable as _;
    use workbench_protocol::namespaces::diagnostics::ByteUsage;

    fn snapshot(storage: bool) -> SystemStats {
        SystemStats {
            cpu_basis_points: Some(2500),
            memory: Some(ByteUsage {
                used_bytes: 1 << 30,
                total_bytes: 4 << 30,
            }),
            disk: storage.then_some(ByteUsage {
                used_bytes: 90,
                total_bytes: 100,
            }),
        }
    }

    // Given: readings with and without a disk part
    // When: the bars are built / Then: a missing part has no bar, and the disk tooltip names the core's file system and its usage only
    #[test]
    fn a_missing_part_has_no_bar_and_the_disk_tooltip_names_the_core_file_system() {
        let labels = |stats: SystemStats| {
            bars(&stats)
                .into_iter()
                .map(|(label, ..)| label)
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(snapshot(false)), ["CPU", "Mem"]);
        assert_eq!(labels(snapshot(true)), ["CPU", "Mem", "Disk"]);
        let no_cpu = SystemStats {
            cpu_basis_points: None,
            ..snapshot(true)
        };
        assert_eq!(labels(no_cpu), ["Mem", "Disk"]);
        let nothing = SystemStats {
            cpu_basis_points: None,
            memory: None,
            disk: None,
        };
        assert!(bars(&nothing).is_empty());

        let all = bars(&snapshot(true));
        let (_, ratio, details) = &all[2];
        assert!((ratio - 0.9).abs() < 1e-9);
        assert_eq!(
            details,
            &[
                "Storage · filesystem holding the core's data directory".to_owned(),
                "90 B of 100 B used (90%)".to_owned(),
            ],
            "no path or mount is shown"
        );
        assert!(
            all[1]
                .2
                .join("\n")
                .contains("1.0 GiB of 4.0 GiB used (25%)")
        );
    }

    // Given: a measured zero and a missing part
    // When: the bars are built / Then: only the measured zero is drawn, as an empty bar
    #[test]
    fn a_measured_zero_is_a_bar_and_a_missing_part_is_not() {
        let stats = SystemStats {
            cpu_basis_points: Some(0),
            memory: None,
            disk: Some(ByteUsage {
                used_bytes: 0,
                total_bytes: 10,
            }),
        };
        let drawn = bars(&stats);
        assert_eq!(
            drawn.iter().map(|(label, ..)| *label).collect::<Vec<_>>(),
            ["CPU", "Disk"]
        );
        assert!(drawn.iter().all(|(_, ratio, _)| ratio.abs() < f64::EPSILON));
    }

    // Given: a footer row with the three bars
    // When: it is laid out / Then: each label sits left of its own bar, reading "label: bar" in order
    #[test]
    fn each_label_precedes_its_bar() {
        let reading = snapshot(true);
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(900.0, 100.0))
            .build_ui(|ui| {
                with_right_stats(
                    ui,
                    Some(&reading),
                    &mut (),
                    |_, ()| {},
                    |ui, ()| {
                        ui.label("left");
                    },
                );
            });
        harness.run();
        let labels: Vec<f32> = ["CPU", "Mem", "Disk"]
            .into_iter()
            .map(|label| harness.get_by_label(label).rect().left())
            .collect();
        let mut bars: Vec<f32> = harness
            .query_all_by_role(egui::accesskit::Role::ProgressIndicator)
            .map(|bar| bar.rect().left())
            .collect();
        bars.sort_by(f32::total_cmp);
        assert_eq!(bars.len(), 3);
        for index in 0..3 {
            assert!(labels[index] < bars[index], "label {index} before its bar");
            if let Some(next) = labels.get(index + 1) {
                assert!(bars[index] < *next, "bar {index} before the next label");
            }
        }
    }

    // Given: busy and idle readings / When: filled / Then: the colour warns as the free share falls
    #[test]
    fn fill_warns_as_usage_rises() {
        let p = palette();
        assert_eq!(used_fill(0.1), p.SUCCESS);
        assert_eq!(used_fill(0.6), p.WARNING_FG);
        assert_eq!(used_fill(0.95), p.ERROR_FG);
    }

    // Given: a footer row with left content and a reading
    // When: it is laid out in a wide panel / Then: the bars end at the right edge and the left content stays at the left
    #[test]
    fn stats_sit_at_the_right_end_of_the_row() {
        const WIDTH: f32 = 900.0;
        let rects = std::cell::Cell::new(None);
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(WIDTH, 100.0))
            .build_ui(|ui| {
                crate::theme::install(ui.ctx());
                let reading = snapshot(true);
                let mut left = egui::Rect::NOTHING;
                with_right_stats(
                    ui,
                    Some(&reading),
                    &mut (),
                    |_, ()| {},
                    |ui, ()| {
                        left = ui.label("left").rect;
                    },
                );
                rects.set(Some((left, ui.min_rect())));
            });
        harness.run();
        let (left, row) = rects.get().expect("row drawn");
        assert!(left.left() < 20.0, "left content stays left: {left:?}");
        assert!(
            row.right() > WIDTH - 20.0,
            "the bars reach the right edge: {row:?}"
        );
    }

    // Given: a footer row with left content, a status group and a reading
    // When: it is laid out, with and without a reading
    // Then: the status group is right before the bars, with the left content before it; with no
    //       bar it is at the right edge
    #[test]
    fn the_status_group_sits_between_the_left_content_and_the_bars() {
        const WIDTH: f32 = 900.0;
        let rects = std::cell::Cell::new(None);
        let reading = std::cell::Cell::new(Some(snapshot(true)));
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(WIDTH, 100.0))
            .build_ui(|ui| {
                let stats = reading.take();
                let (mut left, mut status) = (egui::Rect::NOTHING, egui::Rect::NOTHING);
                with_right_stats(
                    ui,
                    stats.as_ref(),
                    &mut (),
                    |ui, ()| status = ui.label("status").rect,
                    |ui, ()| left = ui.label("left").rect,
                );
                rects.set(Some((left, status)));
                reading.set(stats);
            });
        harness.run();
        let (left, status) = rects.get().expect("row drawn");
        let cpu = harness.get_by_label("CPU").rect();
        assert!(left.right() < status.left(), "{left:?} {status:?}");
        assert!(status.right() < cpu.left(), "{status:?} {cpu:?}");

        reading.set(None);
        harness.run();
        let (_, status) = rects.get().expect("row drawn");
        assert!(status.right() > WIDTH - 20.0, "no bars: {status:?}");

        reading.set(Some(SystemStats {
            cpu_basis_points: None,
            memory: None,
            disk: None,
        }));
        harness.run();
        let (_, status) = rects.get().expect("row drawn");
        assert!(status.right() > WIDTH - 20.0, "nothing read: {status:?}");
    }

    // Given: a settings-style menu in the left content, opened before any reading exists
    // When: the first reading arrives and the bars appear / Then: the menu is still open
    #[test]
    fn open_menu_survives_the_first_reading() {
        let reading = std::cell::Cell::new(None);
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(900.0, 200.0))
            .build_ui(|ui| {
                let snapshot = reading.take();
                with_right_stats(
                    ui,
                    snapshot.as_ref(),
                    &mut (),
                    |_, ()| {},
                    |ui, ()| {
                        ui.menu_button("Menu", |ui| {
                            let _ = ui.button("Entry");
                        });
                    },
                );
                reading.set(snapshot);
            });
        harness.get_by_label("Menu").click();
        harness.run();
        assert!(harness.query_by_label("Entry").is_some(), "the menu opened");
        reading.set(Some(snapshot(true)));
        harness.run();
        assert!(harness.query_by_label("CPU").is_some(), "the bars appeared");
        assert!(
            harness.query_by_label("Entry").is_some(),
            "the menu stayed open"
        );
    }
}
