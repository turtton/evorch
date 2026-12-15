//! Quota state and footer rendering, isolated from Live/scoped usage (E4 PR3).
use super::{FeatureContext, FeatureReply, Pending, Visibility};
use crate::panes::provider_widgets::manage_usage_link;
use crate::panes::quota_footer::remaining_fill;
use crate::panes::usage_widgets::section;
use crate::theme::{
    text::muted,
    tokens::{FONT_SMALL, palette},
};
use std::time::Duration;
use web_time::Instant;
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
    hidden: bool,
}
impl Default for Quotas {
    fn default() -> Self {
        Self {
            snapshot: wire::ProviderQuotas::default(),
            dirty: true,
            in_flight: false,
            next: None,
            hidden: false,
        }
    }
}
impl Quotas {
    pub(super) fn hide_chrome_reads(&mut self, hidden: bool) {
        self.hidden = hidden;
    }

    pub(super) fn maintain(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        visibility: Visibility,
        next_tag: &mut u64,
        pending: &mut std::collections::BTreeMap<u64, Pending>,
    ) {
        if self.hidden || !visibility.available || !self.take_due(Instant::now()) {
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
        (!self.hidden && self.dirty && !self.in_flight).then(|| {
            self.next
                .map_or(Duration::ZERO, |next| next.saturating_duration_since(now))
        })
    }
    pub fn profiles(&self) -> &[wire::ProviderQuota] {
        &self.snapshot.profiles
    }
}

/// The services in footer order; each shows one of its profiles.
const SERVICES: [(wire::QuotaProvider, &str); 7] = [
    (wire::QuotaProvider::Codex, "Codex"),
    (wire::QuotaProvider::Claude, "Claude"),
    (wire::QuotaProvider::Cursor, "Cursor"),
    (wire::QuotaProvider::Kimi, "Kimi"),
    (wire::QuotaProvider::OpencodeGo, "OpenCode Go"),
    (wire::QuotaProvider::Neuralwatt, "Neuralwatt"),
    (wire::QuotaProvider::Openrouter, "OpenRouter"),
];

fn service_name(provider: wire::QuotaProvider) -> &'static str {
    SERVICES
        .iter()
        .find(|(p, _)| *p == provider)
        .map_or("Quota", |(_, name)| name)
}

/// Whether the status bar shows any of `profiles`: one that is read only to judge new runs
/// is not shown.
pub fn any_in_footer(profiles: &[wire::ProviderQuota]) -> bool {
    profiles.iter().any(|q| !q.hidden_from_status_bar)
}

/// One entry per service: its selected profile's windows as bars. A service with several
/// profiles shows a picker that lists them all; the choice lives in this GUI's memory only.
pub fn footer(ui: &mut egui::Ui, profiles: &[wire::ProviderQuota]) {
    let mut first = true;
    for (provider, service) in SERVICES {
        let group: Vec<_> = profiles
            .iter()
            .filter(|q| q.provider == provider && !q.hidden_from_status_bar)
            .collect();
        if group.is_empty() {
            continue;
        }
        if !first {
            ui.separator();
        }
        first = false;
        service_footer(ui, service, &group);
    }
}

fn service_footer(ui: &mut egui::Ui, service: &str, group: &[&wire::ProviderQuota]) {
    let selection_id = ui.scope_id().with(("selected_quota_profile", service));
    let quota = ui
        .data(|data| data.get_temp::<String>(selection_id))
        .and_then(|name| group.iter().copied().find(|q| q.profile == name))
        .unwrap_or(group[0]);
    // The shown profile becomes the choice, so one that is hidden and shown again does not
    // take the footer back from the fallback.
    ui.data_mut(|data| data.insert_temp(selection_id, quota.profile.clone()));
    let summary = format!("{service} · {} · {}", quota.profile, summary(quota));
    let stale = if quota.state == wire::QuotaState::Stale {
        " · stale"
    } else {
        ""
    };
    let title = if group.len() == 1 {
        format!("{service}{stale}")
    } else {
        format!("{service} · {}{stale}", quota.profile)
    };
    let text = if matches!(
        quota.state,
        wire::QuotaState::Stale | wire::QuotaState::Unavailable
    ) {
        egui::RichText::new(title).color(palette().WARNING)
    } else {
        muted(title)
    }
    .size(FONT_SMALL);
    let stop = stop_reason(quota);
    if let Some(reason) = &stop {
        ui.label(
            egui::RichText::new(STOP_MARK)
                .color(palette().WARNING_FG)
                .size(FONT_SMALL),
        )
        .on_hover_text(format!("Stopped for new runs: {reason}"));
    }
    let codex = quota.provider == wire::QuotaProvider::Codex;
    // A Codex profile's details end with the way to its ChatGPT usage page, so they open on a
    // click, where the link can be pressed, instead of on hover.
    let response = if group.len() == 1 && !codex {
        ui.add(egui::Label::new(text).sense(egui::Sense::hover()))
    } else {
        ui.menu_button(text, |ui| {
            crate::theme::widgets::readable_selection(ui);
            if group.len() == 1 {
                for line in tooltip(quota).lines() {
                    ui.label(muted(line).size(FONT_SMALL));
                }
            } else {
                profile_list(ui, group, quota, service, selection_id);
            }
            if codex {
                ui.separator();
                manage_usage_link(ui);
            }
        })
        .response
    };
    // The bars carry no text, so the title's accessible name keeps the textual summary.
    if group.len() == 1 && !codex {
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &summary));
    } else {
        crate::theme::widgets::accessible(&response, &summary);
    }
    let details = tooltip(quota);
    if group.len() == 1 && !codex {
        // A popover already lists these details.
        response.on_hover_text(&details);
    }
    if reports_no_amount(quota) {
        ui.label(muted(NO_AMOUNT).size(FONT_SMALL))
            .on_hover_text(&details);
    }
    if codex_numbers_unavailable(quota) {
        ui.label(muted(USAGE_NUMBERS_UNAVAILABLE).size(FONT_SMALL))
            .on_hover_text(&details);
    }
    for window in quota.windows.iter().filter(|w| !is_code_review(w)) {
        let Some(points) = window.remaining_basis_points else {
            if let Some(amount) = balance_amount(quota.provider, window) {
                ui.label(muted(format!("{} {amount}", window.label)).size(FONT_SMALL))
                    .on_hover_text(&details);
            }
            continue;
        };
        ui.label(muted(&window.label).size(FONT_SMALL))
            .on_hover_text(&details);
        let percent = f64::from(points.min(10000)) / 100.0;
        let bar = ui.add(
            egui::ProgressBar::new(f32::from(points.min(10000)) / 10000.0)
                .fill(remaining_fill(percent))
                .desired_width(54.0)
                .desired_height(7.0),
        );
        let name = format!("{service} {} {} remaining", quota.profile, window.label);
        bar.widget_info(|| {
            let mut info = egui::WidgetInfo::labeled(egui::Role::ProgressIndicator, true, &name);
            info.value = Some(percent);
            info
        });
        bar.on_hover_text(&details);
    }
}

/// The profiles of one service in its picker, each with its details; choosing one shows it.
fn profile_list(
    ui: &mut egui::Ui,
    group: &[&wire::ProviderQuota],
    shown: &wire::ProviderQuota,
    service: &str,
    selection_id: egui::Id,
) {
    egui::ScrollArea::vertical()
        .max_height(360.0)
        .show(ui, |ui| {
            for (index, profile) in group.iter().enumerate() {
                if index > 0 {
                    ui.separator();
                }
                let mark = if stop_reason(profile).is_some() {
                    format!("{STOP_MARK} ")
                } else {
                    String::new()
                };
                let label = format!("{mark}{} · {service}", profile.profile);
                if ui
                    .selectable_label(profile.profile == shown.profile, label)
                    .clicked()
                {
                    ui.data_mut(|data| {
                        data.insert_temp(selection_id, profile.profile.clone());
                    });
                    ui.close();
                }
                for line in tooltip(profile).lines().skip(1) {
                    ui.label(muted(line).size(FONT_SMALL));
                }
            }
        });
}

/// What a Codex profile says when its usage numbers could not be read. They are read on a
/// best-effort basis, so this is neither 0% nor a reason to sign in again.
const USAGE_NUMBERS_UNAVAILABLE: &str = "Usage numbers unavailable";

/// A Codex stop rule while the numbers it is judged on are unavailable.
const CANT_JUDGE_WITHOUT_NUMBERS: &str = "Can't judge: usage numbers unavailable";

const CODEX_BEST_EFFORT: &str = "Usage numbers unavailable. evorch reads them on a best-effort basis; your ChatGPT settings always show your usage.";

/// Whether `quota` is a Codex profile whose usage numbers could not be read.
pub(crate) fn codex_numbers_unavailable(quota: &wire::ProviderQuota) -> bool {
    quota.provider == wire::QuotaProvider::Codex && quota.state == wire::QuotaState::Unavailable
}

/// Whether the stop rule of `quota` cannot be judged because its Codex numbers are unavailable.
fn codex_rule_unjudged(quota: &wire::ProviderQuota) -> bool {
    codex_numbers_unavailable(quota)
        && quota
            .routing
            .as_ref()
            .is_some_and(|routing| routing.state == wire::QuotaRoutingState::Undetermined)
}

/// "75% 5h · 40% 7d", with the state when there is nothing to show or it is stale.
fn summary(quota: &wire::ProviderQuota) -> String {
    let parts: Vec<_> = quota
        .windows
        .iter()
        .filter(|w| !is_code_review(w))
        .map(|w| {
            w.remaining_basis_points.map_or_else(
                || match balance_amount(quota.provider, w) {
                    Some(amount) => format!("{} {amount}", w.label),
                    None => format!("{} unknown", w.label),
                },
                |p| format!("{:.0}% {}", f64::from(p) / 100.0, w.label),
            )
        })
        .collect();
    let usage = match (quota.state, parts.is_empty()) {
        (wire::QuotaState::Loading, _) => "loading…".to_owned(),
        (_, true) if reports_no_amount(quota) => NO_AMOUNT.to_owned(),
        (_, true) if codex_numbers_unavailable(quota) => USAGE_NUMBERS_UNAVAILABLE.to_owned(),
        (_, true) => "unavailable".to_owned(),
        (_, false) => parts.join(" · "),
    };
    if quota.state == wire::QuotaState::Stale {
        format!("{usage} · stale")
    } else {
        usage
    }
}

/// A balance has no ratio, so its amount is what the chip shows. Neuralwatt reports one, and
/// OpenRouter reports the account balance or the key limit; the amounts other providers attach
/// to a window stay in the tooltip.
fn balance_amount(provider: wire::QuotaProvider, window: &wire::QuotaWindow) -> Option<&str> {
    let is_amount = match provider {
        wire::QuotaProvider::Neuralwatt => window.id == "balance",
        wire::QuotaProvider::Openrouter => matches!(window.id.as_str(), "balance" | "key_limit"),
        _ => false,
    };
    is_amount.then_some(window.usage_label.as_deref()).flatten()
}

/// What an OpenRouter profile shows when its reading succeeded but names no amount (a key
/// without a limit, or an account that reports no credits).
const NO_AMOUNT: &str = "–";

fn reports_no_amount(quota: &wire::ProviderQuota) -> bool {
    quota.provider == wire::QuotaProvider::Openrouter
        && quota.state == wire::QuotaState::Ready
        && quota.windows.is_empty()
}

/// The allowance OpenCode Go and Neuralwatt report for each profile. It comes from the
/// provider, not from the ledger, so it is shown without any recorded usage.
pub fn provider_quota_table(ui: &mut egui::Ui, quotas: &[wire::ProviderQuota]) {
    let reported: Vec<_> = quotas
        .iter()
        .filter(|quota| {
            quota.routing.is_some()
                || matches!(
                    quota.provider,
                    wire::QuotaProvider::OpencodeGo
                        | wire::QuotaProvider::Neuralwatt
                        | wire::QuotaProvider::Openrouter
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
    let now_ms = now_ms();
    let mut next_reset = false;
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
                "Routing",
            ] {
                ui.label(muted(title));
            }
            ui.end_row();
            for quota in reported {
                let status = provider_quota_status(quota);
                let routing = if codex_rule_unjudged(quota) {
                    CANT_JUDGE_WITHOUT_NUMBERS.to_owned()
                } else {
                    routing_text(quota.routing.as_ref())
                };
                // The routing verdict belongs to the profile, so only its first row carries it.
                let mut routing_cell = Some(&routing);
                if quota.windows.is_empty() {
                    ui.label(&quota.profile);
                    for _ in 0..4 {
                        ui.label("—");
                    }
                    ui.label(&status);
                    ui.label(routing_cell.take().map_or("", String::as_str));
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
                    let resets = ui.label(resets_in(window.resets_at_ms, now_ms));
                    if let Some(at) = window.resets_at_ms {
                        next_reset |= at > now_ms;
                        if let Some(at) = absolute_reset(at) {
                            resets.on_hover_text(at);
                        }
                    }
                    ui.label(&status);
                    ui.label(routing_cell.take().map_or("", String::as_str));
                    ui.end_row();
                }
            }
        });
    if next_reset {
        ui.ctx().request_repaint_after(RESET_REPAINT);
    }
}

/// How often the table is drawn again while a reset is still ahead, so the time left does
/// not stand still.
const RESET_REPAINT: Duration = Duration::from_secs(30);

fn now_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or_default()
}

/// The time left until a window resets, `1d 7h 3m`; `now` once the reset time has passed
/// (the snapshot is then older than the reset), `—` when the provider names none.
fn resets_in(resets_at_ms: Option<u64>, now_ms: u64) -> String {
    let Some(at) = resets_at_ms else {
        return "—".into();
    };
    let left = Duration::from_millis(at.saturating_sub(now_ms));
    if left.as_secs() == 0 {
        "now".into()
    } else {
        crate::format::duration(left)
    }
}

/// The reset time of a window as local `%m-%d %H:%M`, for the hover.
fn absolute_reset(resets_at_ms: u64) -> Option<String> {
    let at = chrono::DateTime::from_timestamp_millis(i64::try_from(resets_at_ms).ok()?)?;
    Some(
        at.with_timezone(&chrono::Local)
            .format("%m-%d %H:%M")
            .to_string(),
    )
}

/// The mark that says new runs avoid a profile.
const STOP_MARK: &str = "■";

/// `$3.20` or `-$1.20`.
pub fn usd(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let magnitude = cents.unsigned_abs();
    format!("{sign}${}.{:02}", magnitude / 100, magnitude % 100)
}

/// Why each stopped rule of the profile stops new runs, joined, when any does.
fn stop_reason(quota: &wire::ProviderQuota) -> Option<String> {
    routing_stop_reason(quota.routing.as_ref()?)
}

fn routing_stop_reason(routing: &wire::QuotaRouting) -> Option<String> {
    let mut reasons = Vec::new();
    if let Some(used) = routing
        .used
        .filter(|rule| rule.state == wire::QuotaRoutingState::Stopped)
    {
        let percent = used.used_basis_points.map_or(0, |bp| bp / 100);
        reasons.push(format!("{percent}% ≥ {}%", used.threshold_percent));
    }
    if let Some(balance) = routing
        .balance
        .filter(|rule| rule.state == wire::QuotaRoutingState::Stopped)
    {
        reasons.push(format!(
            "{} < {}",
            usd(balance.balance_cents.unwrap_or_default()),
            usd(i64::from(balance.threshold_usd) * 100)
        ));
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

/// What the Routing column says of a profile: whether new runs avoid it, and why.
fn routing_text(routing: Option<&wire::QuotaRouting>) -> String {
    let Some(routing) = routing else {
        return "No stop rule".to_owned();
    };
    match routing.state {
        wire::QuotaRoutingState::Open => "Open".to_owned(),
        wire::QuotaRoutingState::Undetermined => "Can't judge · not stopped".to_owned(),
        wire::QuotaRoutingState::Stopped => format!(
            "Stopped · {}",
            routing_stop_reason(routing).unwrap_or_default()
        ),
    }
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
    tooltip_at(quota, now_ms())
}

fn tooltip_at(quota: &wire::ProviderQuota, now_ms: u64) -> String {
    let mut text = format!("{} · {} quota", service_name(quota.provider), quota.profile);
    if let Some(reason) = stop_reason(quota) {
        text.push_str(&format!("\nStopped for new runs: {reason}"));
    }
    if quota.state == wire::QuotaState::Loading {
        text.push_str("\nLoading automatically…");
    }
    if quota.state == wire::QuotaState::Stale {
        text.push_str("\nLast successful value (stale)");
    }
    if codex_numbers_unavailable(quota) {
        // Not the failure's own sentence: it may say to sign in again, and a Codex quota read
        // never changes the sign-in.
        text.push('\n');
        text.push_str(CODEX_BEST_EFFORT);
        if codex_rule_unjudged(quota) {
            text.push_str(&format!("\nStop rule: {CANT_JUDGE_WITHOUT_NUMBERS}"));
        }
    } else if let Some(issue) = quota.issue {
        text.push('\n');
        text.push_str(issue_text(issue.code));
    }
    for w in &quota.windows {
        let name = if is_code_review(w) {
            format!("Code review ({})", w.label)
        } else {
            w.label.clone()
        };
        text.push_str(&format!(
            "\n{name}: {} remaining",
            w.remaining_basis_points.map_or_else(
                || "unknown".into(),
                |p| format!("{:.1}%", f64::from(p) / 100.0)
            )
        ));
        if let Some(usage) = &w.usage_label {
            text.push_str(&format!(" ({usage})"));
        }
        if let Some(at) = w.resets_at_ms {
            let left = resets_in(Some(at), now_ms);
            if left == "now" {
                text.push_str("; resets now");
            } else {
                text.push_str(&format!("; resets in {left}"));
            }
            if let Some(absolute) = absolute_reset(at) {
                text.push_str(&format!(" ({absolute})"));
            }
        }
    }
    text
}
/// Codex's code review allowance: its own window, often as long as the weekly one, so it
/// stays out of the footer bars and is named in the details.
fn is_code_review(window: &wire::QuotaWindow) -> bool {
    window.id == "code_review"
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
    // Given: a fixed clock and reset times before it, at it, just after it, in minutes,
    //        in hours and in days, and none
    // When: each is formatted
    // Then: the time left reads as `1d 7h 3m`; a past or imminent (under a second) reset
    //       reads `now` and a missing one `—`
    #[test]
    fn the_time_to_a_reset_is_a_duration_and_a_passed_or_missing_one_is_told_apart() {
        const NOW: u64 = 1_700_000_000_000;
        let left = |ms: u64| resets_in(Some(NOW + ms), NOW);
        assert_eq!(left((24 + 7) * 3_600_000 + 3 * 60_000), "1d 7h 3m");
        assert_eq!(left(2 * 86_400_000), "2d");
        assert_eq!(left(5 * 3_600_000 + 30 * 60_000), "5h 30m");
        assert_eq!(left(3_599_000), "59m 59s");
        assert_eq!(left(45_000), "45s");
        assert_eq!(left(1_000), "1s");
        assert_eq!(left(999), "now");
        assert_eq!(left(0), "now");
        assert_eq!(resets_in(Some(NOW - 60_000), NOW), "now");
        assert_eq!(resets_in(None, NOW), "—");
    }

    // Given: a window resetting in 1d 7h 3m and one whose reset has passed
    // When: the details are built at a fixed clock
    // Then: they say how long is left and keep the absolute time; a passed reset says now
    #[test]
    fn the_details_tell_the_time_left_and_keep_the_absolute_reset_time() {
        const NOW: u64 = 1_700_000_000_000;
        let mut ahead = window("7d", Some(4000));
        ahead.resets_at_ms = Some(NOW + (31 * 60 + 3) * 60_000);
        let mut passed = window("5h", Some(7500));
        passed.resets_at_ms = Some(NOW - 1);
        let quota = ready("work", wire::QuotaProvider::Claude, vec![ahead, passed]);
        let details = tooltip_at(&quota, NOW);
        let absolute = absolute_reset(NOW + (31 * 60 + 3) * 60_000).unwrap();
        assert!(
            details.contains(&format!("; resets in 1d 7h 3m ({absolute})")),
            "{details}"
        );
        assert!(details.contains("; resets now ("), "{details}");
    }

    fn window(label: &str, remaining: Option<u16>) -> wire::QuotaWindow {
        wire::QuotaWindow {
            id: label.into(),
            label: label.into(),
            remaining_basis_points: remaining,
            resets_at_ms: None,
            duration_seconds: None,
            usage_label: None,
        }
    }
    fn ready(
        profile: &str,
        provider: wire::QuotaProvider,
        windows: Vec<wire::QuotaWindow>,
    ) -> wire::ProviderQuota {
        wire::ProviderQuota {
            hidden_from_status_bar: false,
            routing: None,
            profile: profile.into(),
            provider,
            state: wire::QuotaState::Ready,
            fetched_at_ms: Some(1),
            windows,
            issue: None,
        }
    }
    fn screen(
        profiles: Vec<wire::ProviderQuota>,
    ) -> egui_kittest::Harness<'static, Vec<wire::ProviderQuota>> {
        egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(1000.0, 420.0))
            .build_ui_state(
                |ui, profiles| {
                    ui.ctx().global_style_mut(|style| {
                        style.interaction.tooltip_delay = 0.0;
                        style.interaction.show_tooltips_only_when_still = false;
                    });
                    ui.horizontal(|ui| footer(ui, profiles));
                },
                profiles,
            )
    }
    /// Every bar of the footer as (accessible name, remaining percent).
    fn bars(screen: &egui_kittest::Harness<'_, Vec<wire::ProviderQuota>>) -> Vec<(String, f64)> {
        use egui_kittest::kittest::{NodeT, Queryable};
        screen
            .query_all_by_role(egui::accesskit::Role::ProgressIndicator)
            .map(|bar| {
                let node = bar.accesskit_node();
                (
                    node.label().unwrap_or_default(),
                    node.numeric_value().unwrap_or(f64::NAN),
                )
            })
            .collect()
    }

    // Given: two Codex profiles and one Kimi profile
    // When: the footer is drawn / Then: one entry per service, the first Codex profile chosen,
    // and its windows drawn as bars instead of percentage text
    #[test]
    fn footer_groups_profiles_by_service_and_draws_bars_of_the_chosen_one() {
        use egui_kittest::kittest::Queryable;
        let mut screen = screen(vec![
            ready(
                "personal",
                wire::QuotaProvider::Kimi,
                vec![window("7d", Some(4000))],
            ),
            ready(
                "work",
                wire::QuotaProvider::Codex,
                vec![window("5h", Some(7550)), window("7d", Some(1500))],
            ),
            ready(
                "spare",
                wire::QuotaProvider::Codex,
                vec![window("5h", Some(2000))],
            ),
        ]);
        screen.run_steps(2);
        let codex = screen.get_by_label("Codex · work · 76% 5h · 15% 7d");
        let kimi = screen.get_by_label("Kimi · personal · 40% 7d");
        assert!(
            codex.rect().left() < kimi.rect().left(),
            "services in a fixed order"
        );
        assert!(screen.query_by_label_contains("Codex · spare").is_none());
        // The percentage is only in the accessible summary, not drawn as text.
        assert_eq!(screen.query_all_by_label_contains("76%").count(), 1);
        assert_eq!(
            bars(&screen),
            vec![
                ("Codex work 5h remaining".to_owned(), 75.5),
                ("Codex work 7d remaining".to_owned(), 15.0),
                ("Kimi personal 7d remaining".to_owned(), 40.0),
            ]
        );
    }

    // Given: windows that carry an amount but no ratio / When: the summary and footer are drawn
    // Then: only the Neuralwatt balance shows its amount; Claude extra usage and Cursor stay
    // exactly as before (no bar, no amount, "unknown" in the summary)
    #[test]
    fn only_the_neuralwatt_balance_shows_an_amount_without_a_ratio() {
        use egui_kittest::kittest::Queryable;
        let with_usage = |id: &str, label: &str, ratio: Option<u16>, usage: &str| {
            let mut w = window(label, ratio);
            w.id = id.into();
            w.usage_label = Some(usage.into());
            w
        };
        let nw = ready(
            "nw",
            wire::QuotaProvider::Neuralwatt,
            vec![
                with_usage(
                    "subscription",
                    "Subscription",
                    Some(3049),
                    "6.0977 / 20 kWh remaining",
                ),
                with_usage("balance", "Balance", None, "$32.68 remaining"),
            ],
        );
        let claude = ready(
            "claude",
            wire::QuotaProvider::Claude,
            vec![with_usage(
                "extra",
                "Extra usage",
                None,
                "$ 3.00 used; cap unavailable",
            )],
        );
        let cursor = ready(
            "cursor",
            wire::QuotaProvider::Cursor,
            vec![with_usage(
                "window-0",
                "Spend",
                None,
                "3.00 used; limit unavailable",
            )],
        );
        assert_eq!(summary(&nw), "30% Subscription · Balance $32.68 remaining");
        assert_eq!(summary(&claude), "Extra usage unknown");
        assert_eq!(summary(&cursor), "Spend unknown");
        let mut screen = screen(vec![nw, claude, cursor]);
        screen.run_steps(2);
        screen.get_by_label("Neuralwatt · nw · 30% Subscription · Balance $32.68 remaining");
        screen.get_by_label("Balance $32.68 remaining");
        assert!(screen.query_by_label_contains("3.00 used").is_none());
        assert!(
            screen
                .query_by_label_contains("limit unavailable")
                .is_none()
        );
        assert_eq!(
            bars(&screen),
            vec![("Neuralwatt nw Subscription remaining".to_owned(), 30.49)]
        );
    }

    // Given: OpenRouter profiles that report an account balance, a key limit, or neither
    // When: the footer is drawn / Then: the amount of the window is shown for the first two, and
    // "–" for the third; a failed or still loading reading is not "–"
    #[test]
    fn openrouter_shows_a_balance_a_key_limit_or_a_dash() {
        use egui_kittest::kittest::Queryable;
        let amount = |id: &str, label: &str, usage: &str| {
            let mut w = window(label, None);
            w.id = id.into();
            w.usage_label = Some(usage.into());
            w
        };
        let balance = ready(
            "account",
            wire::QuotaProvider::Openrouter,
            vec![amount("balance", "Balance", "$17.50 remaining")],
        );
        let limit = ready(
            "limited",
            wire::QuotaProvider::Openrouter,
            vec![amount("key_limit", "Key limit", "$3.80 remaining")],
        );
        let none = ready("unlimited", wire::QuotaProvider::Openrouter, vec![]);
        let mut failed = ready("failed", wire::QuotaProvider::Openrouter, vec![]);
        failed.state = wire::QuotaState::Unavailable;
        assert_eq!(summary(&balance), "Balance $17.50 remaining");
        assert_eq!(summary(&limit), "Key limit $3.80 remaining");
        assert_eq!(summary(&none), "–");
        assert_eq!(summary(&failed), "unavailable");

        for (profile, text) in [
            (balance, "Balance $17.50 remaining"),
            (limit, "Key limit $3.80 remaining"),
            (none, "–"),
        ] {
            let mut screen = screen(vec![profile]);
            screen.run_steps(2);
            screen.get_by_label(text);
        }
        let mut screen = screen(vec![failed]);
        screen.run_steps(2);
        assert!(screen.query_by_label("–").is_none());
    }

    // Given: provider quota snapshots / When: the Usage table is drawn
    // Then: OpenCode Go and Neuralwatt rows show window, ratio, amount and state; other
    // providers are not listed
    #[test]
    fn the_usage_table_lists_only_the_hosted_gateway_allowances() {
        use egui_kittest::kittest::Queryable;
        let mut stale = ready(
            "go",
            wire::QuotaProvider::OpencodeGo,
            vec![window("5h", Some(7000))],
        );
        stale.state = wire::QuotaState::Stale;
        stale.issue = Some(wire::QuotaIssue {
            code: wire::QuotaIssueCode::Http,
            http_status: Some(403),
        });
        let mut balance = window("Balance", None);
        balance.usage_label = Some("$32.68 remaining".into());
        let profiles = vec![
            stale,
            ready("nw", wire::QuotaProvider::Neuralwatt, vec![balance]),
            ready(
                "work",
                wire::QuotaProvider::Codex,
                vec![window("5h", Some(2500))],
            ),
        ];
        let mut screen = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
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

    fn routed(
        mut quota: wire::ProviderQuota,
        state: wire::QuotaRoutingState,
        used: Option<(u16, wire::QuotaRoutingState)>,
        balance: Option<(i64, wire::QuotaRoutingState)>,
    ) -> wire::ProviderQuota {
        quota.routing = Some(wire::QuotaRouting {
            waiting: 0,
            state,
            used: used.map(|(bp, state)| wire::QuotaUsedRule {
                threshold_percent: 90,
                state,
                used_basis_points: Some(bp),
            }),
            balance: balance.map(|(cents, state)| wire::QuotaBalanceRule {
                threshold_usd: 5,
                state,
                balance_cents: Some(cents),
            }),
        });
        quota
    }

    // Given: a stopped profile, an open one and one that is read only for its rule
    // When: the footer is drawn
    // Then: the stopped one carries the ■ mark, with the reason in the details and on the mark's hover;
    //       a profile hidden from the status bar is not drawn, and a bar of only hidden profiles is not shown
    #[test]
    fn the_footer_marks_a_stopped_profile_and_leaves_out_a_hidden_one() {
        use egui_kittest::kittest::Queryable;
        use wire::QuotaRoutingState::{Open, Stopped};
        let stopped = routed(
            ready(
                "work",
                wire::QuotaProvider::Codex,
                vec![window("5h", Some(800))],
            ),
            Stopped,
            Some((9200, Stopped)),
            None,
        );
        let open = routed(
            ready(
                "nw",
                wire::QuotaProvider::Neuralwatt,
                vec![window("5h", Some(5000))],
            ),
            Open,
            None,
            Some((900, Open)),
        );
        let mut hidden = ready(
            "quiet",
            wire::QuotaProvider::Claude,
            vec![window("5h", Some(1000))],
        );
        hidden.hidden_from_status_bar = true;
        assert!(any_in_footer(&[stopped.clone(), hidden.clone()]));
        assert!(!any_in_footer(&[hidden.clone()]));
        assert_eq!(
            tooltip_at(&stopped, 0).lines().nth(1),
            Some("Stopped for new runs: 92% ≥ 90%")
        );
        assert!(!tooltip_at(&open, 0).contains("Stopped"));
        let mut screen = screen(vec![stopped, open, hidden]);
        screen.run_steps(2);
        screen.get_by_label(STOP_MARK);
        assert_eq!(screen.query_all_by_label(STOP_MARK).count(), 1);
        screen.get_by_label("Codex · work · 8% 5h");
        screen.get_by_label("Neuralwatt · nw · 50% 5h");
        assert!(screen.query_by_label_contains("Claude").is_none());
    }

    // Given: profiles with every kind of routing verdict, and an unjudged Neuralwatt one
    // When: the Usage table is drawn
    // Then: the Routing column of a profile's first row says Stopped with the reason, Open,
    //       Can't judge · not stopped or No stop rule, and a profile with a verdict is listed
    //       whatever its provider
    #[test]
    fn the_routing_column_tells_stopped_open_undecided_and_no_rule_apart() {
        use egui_kittest::kittest::Queryable;
        use wire::QuotaRoutingState::{Open, Stopped, Undetermined};
        let two = |name: &str, provider| {
            ready(
                name,
                provider,
                vec![window("5h", Some(500)), window("7d", Some(900))],
            )
        };
        let profiles = vec![
            routed(
                two("hot", wire::QuotaProvider::Codex),
                Stopped,
                Some((9500, Stopped)),
                None,
            ),
            routed(
                two("calm", wire::QuotaProvider::Claude),
                Open,
                Some((100, Open)),
                None,
            ),
            routed(
                ready(
                    "poor",
                    wire::QuotaProvider::Neuralwatt,
                    vec![window("Balance", None)],
                ),
                Stopped,
                None,
                Some((320, Stopped)),
            ),
            {
                let mut blind = two("blind", wire::QuotaProvider::Kimi);
                blind.routing = Some(wire::QuotaRouting {
                    waiting: 0,
                    state: Undetermined,
                    used: Some(wire::QuotaUsedRule {
                        threshold_percent: 90,
                        state: Undetermined,
                        used_basis_points: None,
                    }),
                    balance: None,
                });
                blind
            },
            ready(
                "free",
                wire::QuotaProvider::Neuralwatt,
                vec![window("Balance", None)],
            ),
            ready(
                "plain",
                wire::QuotaProvider::Codex,
                vec![window("5h", Some(2500))],
            ),
        ];
        let mut screen = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(1400.0, 500.0))
            .build_ui_state(|ui, profiles| provider_quota_table(ui, profiles), profiles);
        screen.run_steps(2);
        screen.get_by_label("Routing");
        screen.get_by_label("Stopped · 95% ≥ 90%");
        screen.get_by_label("Stopped · $3.20 < $5.00");
        screen.get_by_label("Open");
        screen.get_by_label("Can't judge · not stopped");
        screen.get_by_label("No stop rule");
        assert_eq!(
            screen.query_all_by_label("Open").count(),
            1,
            "a profile's verdict is on its first row only"
        );
        assert!(
            screen.query_by_label("plain").is_none(),
            "no verdict and no allowance of its own: not listed"
        );
    }

    // Given: a service with two profiles / When: its picker is opened and the other one chosen
    // Then: the menu lists every profile of that service only, and the footer then shows the
    // chosen profile's bars on later frames
    #[test]
    fn picker_lists_the_services_profiles_and_keeps_the_choice() {
        use egui_kittest::kittest::Queryable;
        let mut screen = screen(vec![
            ready(
                "work",
                wire::QuotaProvider::Claude,
                vec![window("5h", Some(7500))],
            ),
            ready(
                "spare",
                wire::QuotaProvider::Claude,
                vec![window("5h", Some(1000))],
            ),
            ready(
                "solo",
                wire::QuotaProvider::Cursor,
                vec![window("month", Some(9000))],
            ),
        ]);
        screen.run_steps(2);
        screen.get_by_label("Claude · work · 75% 5h").click();
        screen.run_steps(2);
        screen.get_by_label("work · Claude");
        screen.get_by_label("spare · Claude");
        assert!(screen.query_by_label("solo · Cursor").is_none());
        screen.get_by_label("spare · Claude").click();
        screen.run_steps(4);
        assert!(
            screen.query_by_label("work · Claude").is_none(),
            "menu closed"
        );
        screen.get_by_label("Claude · spare · 10% 5h");
        assert_eq!(
            bars(&screen),
            vec![
                ("Claude spare 5h remaining".to_owned(), 10.0),
                ("Cursor solo month remaining".to_owned(), 90.0),
            ]
        );
        // A chosen profile that disappears falls back to the first remaining one, and that
        // fallback stays the choice when the hidden profile is shown again.
        let spare = screen
            .state()
            .iter()
            .find(|q| q.profile == "spare")
            .cloned()
            .unwrap();
        screen.state_mut().retain(|q| q.profile != "spare");
        screen.run_steps(2);
        screen.get_by_label("Claude · work · 75% 5h");
        screen.state_mut().insert(1, spare);
        screen.run_steps(2);
        screen.get_by_label("Claude · work · 75% 5h");
        assert!(screen.query_by_label_contains("Claude · spare").is_none());
    }

    // Given: Codex with a weekly window and a code review window of the same 7d length
    // When: drawn / Then: only the weekly one is a bar and in the summary; the details name
    // the code review allowance
    #[test]
    fn codex_code_review_window_is_named_in_details_and_not_drawn_as_a_bar() {
        use egui_kittest::kittest::Queryable;
        let mut review = window("7d", Some(9000));
        review.id = "code_review".into();
        let mut weekly = window("7d", Some(4000));
        weekly.id = "secondary".into();
        let mut primary = window("5h", Some(7500));
        primary.id = "primary".into();
        let codex = ready(
            "work",
            wire::QuotaProvider::Codex,
            vec![primary, weekly, review],
        );
        let details = tooltip(&codex);
        assert!(details.contains("\n7d: 40.0% remaining"), "{details}");
        assert!(
            details.contains("\nCode review (7d): 90.0% remaining"),
            "{details}"
        );
        let mut screen = screen(vec![codex]);
        screen.run_steps(2);
        screen.get_by_label("Codex · work · 75% 5h · 40% 7d");
        assert_eq!(
            bars(&screen),
            vec![
                ("Codex work 5h remaining".to_owned(), 75.0),
                ("Codex work 7d remaining".to_owned(), 40.0),
            ]
        );
        // A Codex profile's details open on a click (they hold the usage page link).
        screen
            .get_by_label("Codex · work · 75% 5h · 40% 7d")
            .click();
        screen.run_steps(2);
        screen.get_by_label_contains("Code review (7d): 90.0% remaining");
    }

    // Given: a stale and an unavailable profile / When: hovered and then the list emptied
    // Then: the tooltip has the values and fixed issue text; nothing stays after the list is off
    #[test]
    fn footer_tooltip_and_off_list_are_drawn_from_core_snapshot() {
        use egui_kittest::kittest::Queryable;
        let mut stale = ready(
            "work",
            wire::QuotaProvider::Codex,
            vec![window("5h", Some(7500)), window("review", None)],
        );
        stale.state = wire::QuotaState::Stale;
        stale.issue = Some(wire::QuotaIssue {
            code: wire::QuotaIssueCode::Timeout,
            http_status: None,
        });
        let unavailable = wire::ProviderQuota {
            hidden_from_status_bar: false,
            routing: None,
            profile: "personal".into(),
            provider: wire::QuotaProvider::Kimi,
            state: wire::QuotaState::Unavailable,
            fetched_at_ms: None,
            windows: vec![],
            issue: Some(wire::QuotaIssue {
                code: wire::QuotaIssueCode::Credentials,
                http_status: None,
            }),
        };
        let mut screen = screen(vec![stale, unavailable]);
        screen.run_steps(2);
        screen
            .get_by_label("Codex · work · 75% 5h · review unknown · stale")
            .click();
        screen.run_steps(2);
        screen.get_by_label_contains("5h: 75.0% remaining");
        screen.get_by_label_contains("review: unknown remaining");
        screen.get_by_label_contains(issue_text(wire::QuotaIssueCode::Timeout));
        screen.get_by_label("Kimi · personal · unavailable");
        assert_eq!(
            bars(&screen).len(),
            1,
            "a window without a percentage has no bar"
        );
        assert!(screen.query_by_label("Refresh").is_none());
        screen.state_mut().clear();
        screen.run_steps(2);
        assert!(screen.query_by_label_contains("Codex").is_none());
        assert!(screen.query_by_label_contains("Kimi").is_none());
    }

    #[test]
    fn reset_discards_replies_from_the_previous_connection() {
        use super::super::{DiagnosticsFeature, Feature};
        let mut feature = DiagnosticsFeature::default();
        let old = feature.tag(Pending::Quota);
        feature.reset();
        let snapshot = wire::ProviderQuotas {
            profiles: vec![wire::ProviderQuota {
                hidden_from_status_bar: false,
                routing: None,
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
    fn tooltip_names_the_issue_in_fixed_text_and_never_the_http_status() {
        // Given: every issue code, the HTTP one carrying the status the core saw (Codex says
        // its own sentence instead, see below)
        for code in [
            wire::QuotaIssueCode::Credentials,
            wire::QuotaIssueCode::ReauthenticationRequired,
            wire::QuotaIssueCode::Timeout,
            wire::QuotaIssueCode::Network,
            wire::QuotaIssueCode::Http,
            wire::QuotaIssueCode::Protocol,
        ] {
            let q = wire::ProviderQuota {
                hidden_from_status_bar: false,
                routing: None,
                profile: "work".into(),
                provider: wire::QuotaProvider::Kimi,
                state: wire::QuotaState::Unavailable,
                fetched_at_ms: None,
                windows: vec![],
                issue: Some(wire::QuotaIssue {
                    code,
                    http_status: (code == wire::QuotaIssueCode::Http).then_some(503),
                }),
            };
            let text = tooltip(&q);
            assert!(text.contains(issue_text(code)), "{code:?}: {text}");
            assert!(!text.contains("503"), "{code:?}: {text}");
        }
    }

    fn opened_urls(screen: &egui_kittest::Harness<'_, Vec<wire::ProviderQuota>>) -> Vec<String> {
        screen
            .output()
            .platform_output
            .commands
            .iter()
            .filter_map(|command| match command {
                egui::OutputCommand::OpenUrl(open) => Some(open.url.clone()),
                _ => None,
            })
            .collect()
    }

    /// A Codex profile whose usage numbers could not be read, with a quota-used rule that
    /// cannot be judged without them.
    fn codex_unavailable() -> wire::ProviderQuota {
        wire::ProviderQuota {
            state: wire::QuotaState::Unavailable,
            fetched_at_ms: None,
            issue: Some(wire::QuotaIssue {
                code: wire::QuotaIssueCode::ReauthenticationRequired,
                http_status: Some(401),
            }),
            routing: Some(wire::QuotaRouting {
                waiting: 0,
                state: wire::QuotaRoutingState::Undetermined,
                used: Some(wire::QuotaUsedRule {
                    threshold_percent: 80,
                    state: wire::QuotaRoutingState::Undetermined,
                    used_basis_points: None,
                }),
                balance: None,
            }),
            ..ready("codex", wire::QuotaProvider::Codex, Vec::new())
        }
    }

    // Given: a Codex profile with its windows read
    // When: its footer title is clicked
    // Then: a popover lists the windows and ends with the link to the ChatGPT usage page, which
    //       opens that page
    #[test]
    fn a_codex_quota_opens_on_a_click_with_a_link_to_its_usage_page() {
        use egui_kittest::kittest::Queryable;
        let mut screen = screen(vec![ready(
            "codex",
            wire::QuotaProvider::Codex,
            vec![window("5h", Some(7600))],
        )]);
        screen.run_steps(2);
        assert!(screen.query_by_label("Manage usage").is_none());
        screen.get_by_label("Codex · codex · 76% 5h").click();
        screen.run_steps(4);
        screen.get_by_label("5h: 76.0% remaining");
        screen.get_by_label("Manage usage").click();
        screen.step();
        assert_eq!(
            opened_urls(&screen),
            vec!["https://chatgpt.com/settings/usage".to_owned()]
        );
    }

    // Given: a Codex profile whose usage numbers could not be read, with a stop rule
    // When: the footer is drawn and its popover opened
    // Then: it says the numbers are unavailable (not 0%, not a sign-in request), that its stop
    //       rule cannot be judged, and links the ChatGPT usage page
    #[test]
    fn codex_numbers_that_cannot_be_read_are_unavailable_and_never_ask_to_sign_in() {
        use egui_kittest::kittest::Queryable;
        let quota = codex_unavailable();
        let details = tooltip(&quota);
        assert!(details.contains(CODEX_BEST_EFFORT), "{details}");
        assert!(
            details.contains("Stop rule: Can't judge: usage numbers unavailable"),
            "{details}"
        );
        assert!(!details.contains("Sign in again"), "{details}");
        assert_eq!(summary(&quota), "Usage numbers unavailable");

        let mut screen = screen(vec![quota]);
        screen.run_steps(2);
        screen.get_by_label("Usage numbers unavailable");
        assert!(screen.query_by_label_contains("0%").is_none());
        screen
            .get_by_label("Codex · codex · Usage numbers unavailable")
            .click();
        screen.run_steps(4);
        screen.get_by_label(CODEX_BEST_EFFORT);
        screen.get_by_label("Manage usage");
        assert!(screen.query_by_label_contains("Sign in again").is_none());
    }

    // Given: the same profile in the Usage tab's provider quota table
    // When: it is drawn / Then: its routing cell says why the rule cannot be judged
    #[test]
    fn the_quota_table_says_a_codex_rule_cannot_be_judged_without_numbers() {
        use egui_kittest::kittest::Queryable;
        let mut screen = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1000.0, 420.0))
            .build_ui_state(
                |ui, quotas: &mut Vec<wire::ProviderQuota>| provider_quota_table(ui, quotas),
                vec![codex_unavailable()],
            );
        screen.run_steps(2);
        screen.get_by_label("Can't judge: usage numbers unavailable");
        assert!(screen.query_by_label("Can't judge · not stopped").is_none());
    }
}
