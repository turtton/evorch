//! The notification of what a provider save did to the routes (#1989): the counts, the rows
//! behind "Show details", and a footer link that opens it again until it is dismissed.
//!
//! One operation is adopted at most once, at its first end, and never over a later save: a
//! dismissed notification does not come back for a result that arrives late.
use crate::theme::{
    icons,
    text::{medium, muted},
    tokens::*,
    widgets::{ghost, ghost_icon_button, icon_button, surface_frame},
};
use std::collections::BTreeMap;
use workbench_protocol::{
    ids::OperationId,
    namespaces::settings::{
        ReportScope, RouteAppendReport, RouteAppendSkipped, RouteAppendSummary, RouteAppended,
        RouteEditSkipReason,
    },
};

const WIDTH: f32 = 560.0;
/// The list of rows scrolls beyond this.
const DETAILS_HEIGHT: f32 = 360.0;
const HIDDEN: &str = "(hidden)";

enum Details {
    Loading,
    Arrived(Box<RouteAppendReport>),
    Unavailable,
}

struct Notice {
    id: OperationId,
    provider: String,
    summary: RouteAppendSummary,
    details: Details,
    /// The notification itself is on screen; the footer link stays when it is not.
    shown: bool,
    expanded: bool,
}

#[derive(Default)]
pub(super) struct RouteNotices {
    sends: u64,
    /// The provider saves sent and not ended: when each was sent, and of which provider.
    sent: BTreeMap<OperationId, (u64, String)>,
    /// When the save of the last adopted notification was sent; dismissing keeps it.
    adopted: u64,
    notice: Option<Notice>,
    /// The operation whose report is to be asked for.
    read: Option<OperationId>,
}

impl RouteNotices {
    pub(super) fn sent(&mut self, id: OperationId, provider: &str) {
        self.sends += 1;
        self.sent.insert(id, (self.sends, provider.to_owned()));
    }

    /// The save `id` will not end here (the core refused the command).
    pub(super) fn forget(&mut self, id: &OperationId) {
        self.sent.remove(id);
    }

    /// The first end of the provider save `id`.
    pub(super) fn ended(&mut self, id: &OperationId, summary: Option<RouteAppendSummary>) {
        let Some((sent, provider)) = self.sent.remove(id) else {
            return;
        };
        let Some(summary) = summary.filter(RouteAppendSummary::is_noteworthy) else {
            return;
        };
        if sent <= self.adopted {
            return;
        }
        self.adopted = sent;
        self.notice = Some(Notice {
            id: id.clone(),
            provider,
            summary,
            details: Details::Loading,
            shown: true,
            expanded: false,
        });
        self.read = Some(id.clone());
    }

    pub(super) fn take_read(&mut self) -> Option<OperationId> {
        self.read.take()
    }

    /// The answer to the read for `id`; `None` when the core has no report any more. It is
    /// taken only by the notification of the same operation.
    pub(super) fn report_arrived(&mut self, id: &OperationId, report: Option<RouteAppendReport>) {
        let Some(notice) = self.notice.as_mut().filter(|notice| &notice.id == id) else {
            return;
        };
        notice.details = match report {
            Some(report) if &report.operation_id == id => Details::Arrived(Box::new(report)),
            _ => Details::Unavailable,
        };
    }

    /// The reads of the old connection are not answered: ask again.
    pub(super) fn reconnected(&mut self) {
        if let Some(notice) = &self.notice
            && matches!(notice.details, Details::Loading)
        {
            self.read = Some(notice.id.clone());
        }
    }

    /// The link of the settings footer, while a notification is not dismissed.
    pub(super) fn footer_link(&mut self, ui: &mut egui::Ui) {
        let Some(notice) = &mut self.notice else {
            return;
        };
        let counts = if notice.summary.catalog_unavailable {
            "not checked".to_owned()
        } else {
            counts(notice.summary)
        };
        if ui.link(format!("Routes: {counts}")).clicked() {
            notice.shown = true;
            notice.expanded = true;
        }
    }

    pub(super) fn show(&mut self, ctx: &egui::Context) {
        let Some(notice) = self.notice.as_mut().filter(|notice| notice.shown) else {
            return;
        };
        let mut dismiss = false;
        // Above the settings modal, which is drawn in the foreground order.
        egui::Area::new(egui::Id::unique("route-append-notice"))
            .order(egui::Order::Tooltip)
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-SP_4, -56.0))
            .show(ctx, |ui| {
                surface_frame(palette().SURFACE_RAISED).show(ui, |ui| {
                    let width = (ctx.viewport_rect().width() - SP_4 * 4.0).clamp(0.0, WIDTH);
                    ui.set_width(width);
                    dismiss = body(ui, notice);
                });
            });
        if dismiss {
            self.notice = None;
        }
    }
}

/// Whether it was dismissed.
fn body(ui: &mut egui::Ui, notice: &mut Notice) -> bool {
    let mut dismiss = false;
    ui.horizontal(|ui| {
        ui.label(medium(format!("Provider '{}' saved", notice.provider)));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if icon_button(ui, icons::X, "Close notification").clicked() {
                notice.shown = false;
            }
            if ui.add(ghost("Dismiss")).clicked() {
                dismiss = true;
            }
        });
    });
    if notice.summary.catalog_unavailable {
        ui.colored_label(
            palette().WARNING_FG,
            "Routes were not checked: models.dev data is not available yet",
        );
        return dismiss;
    }
    let mut line = counts(notice.summary);
    if notice.summary.skipped > 0 {
        line.push_str(". Skipped routes keep working as before.");
    }
    ui.label(line);
    let (icon, toggle) = if notice.expanded {
        (icons::CARET_DOWN, "Hide details")
    } else {
        (icons::CARET_RIGHT, "Show details")
    };
    if ghost_icon_button(ui, icon, toggle).clicked() {
        notice.expanded = !notice.expanded;
    }
    if !notice.expanded {
        return dismiss;
    }
    ui.separator();
    match &notice.details {
        Details::Loading => {
            ui.label(muted("Loading details…"));
        }
        Details::Unavailable => {
            ui.label(muted("Details are no longer available"));
        }
        Details::Arrived(report) => {
            egui::ScrollArea::vertical()
                .max_height(DETAILS_HEIGHT.min(ui.ctx().viewport_rect().height() / 2.0))
                .show(ui, |ui| rows(ui, report));
        }
    }
    dismiss
}

fn rows(ui: &mut egui::Ui, report: &RouteAppendReport) {
    for row in &report.added {
        ui.horizontal_top(|ui| {
            ui.colored_label(palette().SUCCESS, "Added");
            ui.add(egui::Label::new(added_text(row)).wrap());
        });
    }
    for row in &report.skipped {
        ui.horizontal_top(|ui| {
            ui.colored_label(palette().WARNING_FG, "Skipped");
            ui.vertical(|ui| {
                ui.add(egui::Label::new(skipped_text(row)).wrap());
                ui.add(egui::Label::new(muted(reason_text(row))).wrap());
                if let Some(remedy) = remedy(row.reason) {
                    ui.add(egui::Label::new(remedy).wrap());
                }
            });
        });
    }
    let omitted = u64::from(report.omitted_added) + u64::from(report.omitted_skipped);
    if omitted > 0 {
        ui.label(muted(format!("and {omitted} more")));
    }
}

fn counts(summary: RouteAppendSummary) -> String {
    let routes = if summary.added == 1 {
        "route"
    } else {
        "routes"
    };
    format!(
        "{} {routes} updated, {} skipped",
        summary.added, summary.skipped
    )
}

fn shown(name: Option<&str>) -> &str {
    name.unwrap_or(HIDDEN)
}

fn route_text(route: Option<&str>, scope: &ReportScope) -> String {
    let route = shown(route);
    match scope {
        ReportScope::Default => format!("route {route}"),
        ReportScope::Named(name) => format!("route {route} (profile {name})"),
        ReportScope::Withheld => format!("route {route} (profile {HIDDEN})"),
    }
}

fn added_text(row: &RouteAppended) -> String {
    format!(
        "{} on {} to {} (last)",
        shown(row.model.as_deref()),
        shown(row.provider.as_deref()),
        route_text(row.route.as_deref(), &row.scope)
    )
}

fn models_text(row: &RouteAppendSkipped) -> String {
    if row.models.is_empty() {
        return HIDDEN.to_owned();
    }
    let models = row.models.join(", ");
    match row.models_withheld {
        0 => models,
        more => format!("{models} and {more} more"),
    }
}

fn skipped_text(row: &RouteAppendSkipped) -> String {
    format!(
        "{} on {} was not added to {}",
        models_text(row),
        shown(row.provider.as_deref()),
        route_text(row.route.as_deref(), &row.scope)
    )
}

fn reason_text(row: &RouteAppendSkipped) -> String {
    let route = shown(row.route.as_deref());
    match row.reason {
        RouteEditSkipReason::IncludedFile => {
            format!("Defined in {}", shown(row.file.as_deref()))
        }
        RouteEditSkipReason::NameConflict => {
            format!("Route '{route}' is also defined in another layer")
        }
        RouteEditSkipReason::UneditableForm => {
            "This route's TOML form cannot be extended automatically".to_owned()
        }
        RouteEditSkipReason::SeveralModelsMatch => format!(
            "Several models of {} match ({})",
            shown(row.provider.as_deref()),
            models_text(row)
        ),
        RouteEditSkipReason::CandidateLimit => {
            format!("Route '{route}' already has 32 candidates")
        }
        RouteEditSkipReason::SizeLimit => {
            "Adding it would make config.toml or the Routing screen too large".to_owned()
        }
        RouteEditSkipReason::ConfigChanged => {
            "An included file changed while saving, so this route was not updated".to_owned()
        }
    }
}

fn remedy(reason: RouteEditSkipReason) -> Option<&'static str> {
    match reason {
        RouteEditSkipReason::IncludedFile => Some("Edit that file."),
        RouteEditSkipReason::NameConflict | RouteEditSkipReason::UneditableForm => {
            Some("Add the model in the Routing tab.")
        }
        RouteEditSkipReason::SeveralModelsMatch => Some("Choose one in the Routing tab."),
        RouteEditSkipReason::ConfigChanged => {
            Some("Check the route in the Routing tab and add the model there if needed.")
        }
        RouteEditSkipReason::CandidateLimit | RouteEditSkipReason::SizeLimit => None,
    }
}

#[cfg(test)]
mod tests;
