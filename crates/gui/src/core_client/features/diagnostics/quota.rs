//! Quota state and footer rendering, isolated from Live/scoped usage (E4 PR3).
use super::{FeatureContext, FeatureReply, Pending, Visibility};
use crate::panes::usage_widgets::section;
use crate::theme::{
    text::muted,
    tokens::{FONT_SMALL, palette},
};
use std::time::{Duration, Instant};
use workbench_protocol::{
    events::UiEvent,
    namespaces::diagnostics::{self as wire, DiagnosticsEvent, DiagnosticsQuery, DiagnosticsReply},
    queries::{Query, QueryReply},
};

const RETRY: Duration = Duration::from_secs(30);

pub struct Quotas {
    pub(super) snapshot: wire::ProviderQuotas,
    dirty: bool,
    in_flight: bool,
    next: Option<Instant>,
}
impl Default for Quotas {
    fn default() -> Self {
        Self {
            snapshot: wire::ProviderQuotas::default(),
            dirty: true,
            in_flight: false,
            next: None,
        }
    }
}
impl Quotas {
    pub(super) fn maintain(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        visibility: Visibility,
        next_tag: &mut u64,
        pending: &mut std::collections::BTreeMap<u64, Pending>,
    ) {
        if !visibility.available || !self.take_due(Instant::now()) {
            return;
        }
        *next_tag += 1;
        pending.insert(*next_tag, Pending::Quota);
        ctx.query(
            *next_tag,
            Query::Diagnostics(DiagnosticsQuery::GetProviderQuotas(
                wire::GetProviderQuotas {},
            )),
        );
    }
    fn take_due(&mut self, now: Instant) -> bool {
        if !self.dirty || self.in_flight || self.next.is_some_and(|next| now < next) {
            return false;
        }
        self.dirty = false;
        self.in_flight = true;
        self.next = None;
        true
    }
    pub(super) fn event(&mut self, event: &UiEvent) {
        if matches!(
            event,
            UiEvent::Diagnostics(DiagnosticsEvent::ProviderQuotasChanged {})
        ) {
            self.dirty = true;
        }
    }
    pub(super) fn reply(&mut self, reply: FeatureReply) {
        self.in_flight = false;
        if let FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::ProviderQuotas(
            snapshot,
        )))) = reply
        {
            self.snapshot = snapshot;
        } else {
            // Do not surface a transport/server error's arbitrary text as a tooltip.
            self.dirty = true;
            self.next = Some(Instant::now() + RETRY);
        }
    }
    pub fn refresh_in(&self, now: Instant) -> Option<Duration> {
        (self.dirty && !self.in_flight).then(|| {
            self.next
                .map_or(Duration::ZERO, |next| next.saturating_duration_since(now))
        })
    }
    pub fn profiles(&self) -> &[wire::ProviderQuota] {
        &self.snapshot.profiles
    }
}

pub fn footer(ui: &mut egui::Ui, profiles: &[wire::ProviderQuota]) {
    for quota in profiles {
        let warning = matches!(
            quota.state,
            wire::QuotaState::Stale | wire::QuotaState::Unavailable
        );
        let label = chip_text(quota);
        let text = if warning {
            egui::RichText::new(&label).color(palette().WARNING)
        } else {
            muted(&label)
        };
        let response = ui.add(egui::Label::new(text.size(FONT_SMALL)).sense(egui::Sense::hover()));
        crate::theme::widgets::accessible(&response, &format!("Quota {}", quota.profile));
        response.on_hover_text(tooltip(quota));
    }
}
/// The text of a footer chip: the profile and each window's remaining ratio.
fn chip_text(quota: &wire::ProviderQuota) -> String {
    let warning = matches!(
        quota.state,
        wire::QuotaState::Stale | wire::QuotaState::Unavailable
    );
    let values = quota
        .windows
        .iter()
        .map(|w| {
            format!(
                "{} {}",
                w.label,
                w.remaining_basis_points.map_or_else(
                    || balance_amount(quota.provider, w).unwrap_or("—").into(),
                    |p| format!("{:.0}%", f64::from(p) / 100.0)
                )
            )
        })
        .collect::<Vec<_>>()
        .join(" · ");
    let value = if values.is_empty() { "—" } else { &values };
    format!(
        "{} {value}{}",
        quota.profile,
        if warning { " ⚠" } else { "" }
    )
}
/// A balance has no ratio, so its amount is what the chip shows. Only Neuralwatt reports
/// one; the amounts other providers attach to a window stay in the tooltip.
fn balance_amount(provider: wire::QuotaProvider, window: &wire::QuotaWindow) -> Option<&str> {
    (provider == wire::QuotaProvider::Neuralwatt && window.id == "balance")
        .then_some(window.usage_label.as_deref())
        .flatten()
}

/// The allowance OpenCode Go and Neuralwatt report for each profile. It comes from the
/// provider, not from the ledger, so it is shown without any recorded usage.
pub fn provider_quota_table(ui: &mut egui::Ui, quotas: &[wire::ProviderQuota]) {
    let reported: Vec<_> = quotas
        .iter()
        .filter(|quota| {
            matches!(
                quota.provider,
                wire::QuotaProvider::OpencodeGo | wire::QuotaProvider::Neuralwatt
            )
        })
        .collect();
    if reported.is_empty() {
        return;
    }
    section(
        ui,
        "Provider quota",
        "What the provider reports as left in each profile's allowance",
    );
    egui::Grid::new("usage-provider-quota")
        .striped(true)
        .spacing(egui::vec2(16.0, 4.0))
        .show(ui, |ui| {
            for title in [
                "Profile",
                "Window",
                "Remaining",
                "Amount",
                "Resets",
                "Status",
            ] {
                ui.label(muted(title));
            }
            ui.end_row();
            for quota in reported {
                let status = provider_quota_status(quota);
                if quota.windows.is_empty() {
                    ui.label(&quota.profile);
                    for _ in 0..4 {
                        ui.label("—");
                    }
                    ui.label(&status);
                    ui.end_row();
                }
                for window in &quota.windows {
                    ui.label(&quota.profile);
                    ui.label(&window.label);
                    ui.label(window.remaining_basis_points.map_or_else(
                        || "—".to_owned(),
                        |basis_points| format!("{:.1}%", f64::from(basis_points) / 100.0),
                    ));
                    ui.label(window.usage_label.as_deref().unwrap_or("—"));
                    ui.label(
                        window
                            .resets_at_ms
                            .and_then(|ms| i64::try_from(ms).ok())
                            .and_then(chrono::DateTime::from_timestamp_millis)
                            .map_or_else(
                                || "—".to_owned(),
                                |at| {
                                    at.with_timezone(&chrono::Local)
                                        .format("%m-%d %H:%M")
                                        .to_string()
                                },
                            ),
                    );
                    ui.label(&status);
                    ui.end_row();
                }
            }
        });
}

fn provider_quota_status(quota: &wire::ProviderQuota) -> String {
    let state = match quota.state {
        wire::QuotaState::Loading => "Loading",
        wire::QuotaState::Ready => "Updated",
        wire::QuotaState::Stale => "Stale",
        wire::QuotaState::Unavailable => "Unavailable",
    };
    match quota.issue {
        Some(issue) => format!("{state}: {}", issue_text(issue.code)),
        None => state.to_owned(),
    }
}

fn tooltip(quota: &wire::ProviderQuota) -> String {
    let mut text = format!("{} quota", quota.profile);
    if quota.state == wire::QuotaState::Loading {
        text.push_str("\nLoading automatically…");
    }
    if quota.state == wire::QuotaState::Stale {
        text.push_str("\nLast successful value (stale)");
    }
    if let Some(issue) = quota.issue {
        text.push('\n');
        text.push_str(issue_text(issue.code));
    }
    for w in &quota.windows {
        if let Some(amount) = balance_amount(quota.provider, w) {
            text.push_str(&format!("\n{}: {amount}", w.label));
            continue;
        }
        text.push_str(&format!(
            "\n{}: {} remaining",
            w.label,
            w.remaining_basis_points.map_or_else(
                || "unknown".into(),
                |p| format!("{:.1}%", f64::from(p) / 100.0)
            )
        ));
        if let Some(usage) = &w.usage_label {
            text.push_str(&format!(" ({usage})"));
        }
        if let Some(at) = w
            .resets_at_ms
            .and_then(|ms| i64::try_from(ms).ok())
            .and_then(chrono::DateTime::from_timestamp_millis)
        {
            text.push_str(&format!(
                "; resets {}",
                at.with_timezone(&chrono::Local).format("%m-%d %H:%M")
            ));
        }
    }
    text
}
fn issue_text(code: wire::QuotaIssueCode) -> &'static str {
    use wire::QuotaIssueCode::*;
    match code {
        Credentials => "Quota credentials are unavailable.",
        ReauthenticationRequired => "Sign in again to read quota.",
        Timeout => "Quota request timed out; retrying automatically.",
        Network => "Quota service could not be reached; retrying automatically.",
        Http => "Quota service rejected the request; retrying automatically.",
        Protocol => "Quota service returned an unsupported response.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notifications_during_a_query_coalesce_and_off_replaces_the_list() {
        let mut quotas = Quotas::default();
        let now = Instant::now();
        assert!(quotas.take_due(now));
        for _ in 0..8 {
            quotas.event(&UiEvent::Diagnostics(
                DiagnosticsEvent::ProviderQuotasChanged {},
            ));
        }
        assert!(!quotas.take_due(now + Duration::from_secs(1)));
        quotas.reply(FeatureReply::Query(Ok(QueryReply::Diagnostics(
            DiagnosticsReply::ProviderQuotas(wire::ProviderQuotas::default()),
        ))));
        assert!(quotas.take_due(now + Duration::from_secs(1)));
        quotas.reply(FeatureReply::Query(Ok(QueryReply::Diagnostics(
            DiagnosticsReply::ProviderQuotas(wire::ProviderQuotas::default()),
        ))));
        assert!(quotas.profiles().is_empty());
        assert!(!quotas.take_due(now + RETRY));
    }
    #[test]
    fn footer_chips_tooltip_and_off_list_are_drawn_from_core_snapshot() {
        use egui_kittest::{Harness, kittest::Queryable};
        let profiles = vec![
            wire::ProviderQuota {
                profile: "work".into(),
                provider: wire::QuotaProvider::Codex,
                state: wire::QuotaState::Stale,
                fetched_at_ms: Some(1),
                windows: vec![wire::QuotaWindow {
                    id: "primary".into(),
                    label: "5h".into(),
                    remaining_basis_points: Some(7500),
                    resets_at_ms: None,
                    duration_seconds: Some(18000),
                    usage_label: None,
                }],
                issue: Some(wire::QuotaIssue {
                    code: wire::QuotaIssueCode::Timeout,
                    http_status: None,
                }),
            },
            wire::ProviderQuota {
                profile: "personal".into(),
                provider: wire::QuotaProvider::Kimi,
                state: wire::QuotaState::Unavailable,
                fetched_at_ms: None,
                windows: vec![],
                issue: Some(wire::QuotaIssue {
                    code: wire::QuotaIssueCode::Credentials,
                    http_status: None,
                }),
            },
        ];
        let mut screen = Harness::builder()
            .with_size(egui::vec2(1000.0, 220.0))
            .build_ui_state(
                |ui, profiles| {
                    ui.ctx().global_style_mut(|style| {
                        style.interaction.tooltip_delay = 0.0;
                        style.interaction.show_tooltips_only_when_still = false;
                    });
                    footer(ui, profiles);
                },
                profiles,
            );
        screen.run_steps(2);
        screen.get_by_label("Quota work").hover();
        screen.run_steps(2);
        screen.get_by_label_contains("75.0% remaining");
        screen.get_by_label_contains(issue_text(wire::QuotaIssueCode::Timeout));
        screen.get_by_label("Quota personal");
        assert!(screen.query_by_label("Refresh").is_none());
        screen.state_mut().clear();
        screen.run_steps(2);
        assert!(screen.query_by_label("Quota work").is_none());
        assert!(screen.query_by_label("Quota personal").is_none());
    }

    fn window(
        id: &str,
        label: &str,
        basis_points: Option<u16>,
        usage: Option<&str>,
    ) -> wire::QuotaWindow {
        wire::QuotaWindow {
            id: id.into(),
            label: label.into(),
            remaining_basis_points: basis_points,
            resets_at_ms: None,
            duration_seconds: None,
            usage_label: usage.map(str::to_owned),
        }
    }

    fn ready(
        profile: &str,
        provider: wire::QuotaProvider,
        windows: Vec<wire::QuotaWindow>,
    ) -> wire::ProviderQuota {
        wire::ProviderQuota {
            profile: profile.into(),
            provider,
            state: wire::QuotaState::Ready,
            fetched_at_ms: Some(1),
            windows,
            issue: None,
        }
    }

    // Given: the footer chip of each provider / When: a window has an amount but no ratio
    // Then: only the Neuralwatt balance shows its amount; Claude extra usage and Cursor stay unchanged
    #[test]
    fn only_the_neuralwatt_balance_shows_an_amount_without_a_ratio() {
        use egui_kittest::{Harness, kittest::Queryable};
        let profiles = vec![
            ready(
                "nw",
                wire::QuotaProvider::Neuralwatt,
                vec![
                    window(
                        "subscription",
                        "Subscription",
                        Some(3049),
                        Some("6.0977 / 20 kWh remaining"),
                    ),
                    window("balance", "Balance", None, Some("$32.68 remaining")),
                ],
            ),
            ready(
                "claude",
                wire::QuotaProvider::Claude,
                vec![window(
                    "extra",
                    "Extra usage",
                    None,
                    Some("$ 3.00 used; cap unavailable"),
                )],
            ),
            ready(
                "cursor",
                wire::QuotaProvider::Cursor,
                vec![window(
                    "window-0",
                    "Spend",
                    None,
                    Some("3.00 used; limit unavailable"),
                )],
            ),
        ];
        let mut screen = Harness::builder()
            .with_size(egui::vec2(1400.0, 220.0))
            .build_ui_state(|ui, profiles| footer(ui, profiles), profiles);
        screen.run_steps(2);
        screen.get_by_label("Quota nw");
        assert_eq!(
            screen.state().iter().map(chip_text).collect::<Vec<_>>(),
            [
                "nw Subscription 30% · Balance $32.68 remaining",
                "claude Extra usage —",
                "cursor Spend —",
            ]
        );
        screen.get_by_label("Quota claude");
        screen.get_by_label("Quota cursor");
    }

    // Given: provider quota snapshots / When: the Usage table is drawn
    // Then: OpenCode Go and Neuralwatt rows show window, ratio, amount and state; other providers are not listed
    #[test]
    fn the_usage_table_lists_only_the_hosted_gateway_allowances() {
        use egui_kittest::{Harness, kittest::Queryable};
        let mut stale = ready(
            "go",
            wire::QuotaProvider::OpencodeGo,
            vec![window("rolling", "5h", Some(7000), None)],
        );
        stale.state = wire::QuotaState::Stale;
        stale.issue = Some(wire::QuotaIssue {
            code: wire::QuotaIssueCode::Http,
            http_status: Some(403),
        });
        let profiles = vec![
            stale,
            ready(
                "nw",
                wire::QuotaProvider::Neuralwatt,
                vec![window("balance", "Balance", None, Some("$32.68 remaining"))],
            ),
            ready(
                "work",
                wire::QuotaProvider::Codex,
                vec![window("primary", "5h", Some(2500), None)],
            ),
        ];
        let mut screen = Harness::builder()
            .with_size(egui::vec2(1200.0, 400.0))
            .build_ui_state(|ui, profiles| provider_quota_table(ui, profiles), profiles);
        screen.run_steps(2);
        screen.get_by_label("Provider quota");
        screen.get_by_label("go");
        screen.get_by_label("70.0%");
        screen.get_by_label_contains("Stale: Quota service rejected the request");
        screen.get_by_label("nw");
        screen.get_by_label("$32.68 remaining");
        screen.get_by_label("Updated");
        assert!(
            screen.query_by_label("work").is_none(),
            "Codex keeps its own table"
        );
        screen.state_mut().clear();
        screen.run_steps(2);
        assert!(screen.query_by_label("Provider quota").is_none());
    }

    #[test]
    fn reset_discards_replies_from_the_previous_connection() {
        use super::super::{DiagnosticsFeature, Feature};
        let mut feature = DiagnosticsFeature::default();
        let old = feature.tag(Pending::Quota);
        feature.reset();
        let snapshot = wire::ProviderQuotas {
            profiles: vec![wire::ProviderQuota {
                profile: "old-account".into(),
                provider: wire::QuotaProvider::Codex,
                state: wire::QuotaState::Loading,
                fetched_at_ms: None,
                windows: vec![],
                issue: None,
            }],
        };
        feature.reply(
            old,
            FeatureReply::Query(Ok(QueryReply::Diagnostics(
                DiagnosticsReply::ProviderQuotas(snapshot),
            ))),
        );
        assert!(feature.quotas.profiles().is_empty());
        assert!(feature.tag(Pending::Quota) > old);
    }

    #[test]
    fn tooltip_uses_only_fixed_issue_text() {
        for code in [
            wire::QuotaIssueCode::Credentials,
            wire::QuotaIssueCode::ReauthenticationRequired,
            wire::QuotaIssueCode::Timeout,
            wire::QuotaIssueCode::Network,
            wire::QuotaIssueCode::Http,
            wire::QuotaIssueCode::Protocol,
        ] {
            let q = wire::ProviderQuota {
                profile: "work".into(),
                provider: wire::QuotaProvider::Codex,
                state: wire::QuotaState::Unavailable,
                fetched_at_ms: None,
                windows: vec![],
                issue: Some(wire::QuotaIssue {
                    code,
                    http_status: None,
                }),
            };
            assert!(tooltip(&q).contains(issue_text(code)));
        }
    }
}
