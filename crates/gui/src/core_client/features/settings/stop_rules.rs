//! The stop rules of a provider: the two fields under REQUESTS in its form, and the state each
//! provider of the list shows under its name. A rule stops *new* runs from picking the provider;
//! it never stops a run that is going, and it never stops a provider whose quota cannot be judged.
use super::openrouter::OpenRouterBalance;
use super::provider_form::{FormKind, ProviderForm};
use crate::panes::provider_widgets::manage_usage_link;
use crate::theme::{
    icons,
    text::muted,
    tokens::*,
    widgets::{info_mark, reason_label},
};
use workbench_protocol::namespaces::diagnostics::{self as wire, QuotaRoutingState};
use workbench_protocol::namespaces::settings::ProviderView;

const STOP_PERCENT_LABEL: &str = "Stop new runs at quota used";
const STOP_BALANCE_LABEL: &str = "Stop new runs when balance is below";

const STOP_PERCENT_HELP: &str = "New runs avoid this provider while its most used quota window is at or above this percent. Runs already going and runs that name a provider are not stopped. Leave empty to never stop on quota. A saved change takes effect once the settings are applied.";
const STOP_BALANCE_HELP: &str = "New runs avoid this provider while its balance is below this many dollars. Runs already going and runs that name a provider are not stopped. Leave empty to never stop on balance. A saved change takes effect once the settings are applied.";

/// Why the quota-used field refuses its text.
pub(super) const STOP_PERCENT_REASON: &str =
    "Enter a whole number from 1 to 100, or leave it empty to never stop on quota.";

/// Why the balance field refuses its text.
pub(super) const STOP_BALANCE_REASON: &str =
    "Enter a whole number of dollars, or leave it empty to never stop on balance.";

const BALANCE_UNJUDGED: &str =
    "Can't judge: this provider reports no balance. New runs are never stopped by balance.";

/// Why an OpenRouter provider's balance rule cannot be judged while its reading names no amount.
const OPENROUTER_NO_BALANCE: &str = "Can't judge: no account balance or key limit is available. New runs are never stopped by balance.";

/// The note under the Show quota switch while it is off and a stop rule is set.
const QUOTA_STILL_FETCHED: &str =
    "Quota is still fetched to enforce the stop rule; only the status-bar display is hidden.";

/// Why a Codex quota-used rule is not judged now: the usage numbers, read on a best-effort
/// basis, could not be read. The rule is kept and judged again once they are.
const CODEX_NUMBERS_UNJUDGED: &str = "Can't judge: usage numbers unavailable. New runs are not stopped by this rule until usage can be read.";

impl FormKind {
    /// Whether a stop rule on quota used is judged for the kind: it reports usage windows with a
    /// period the core can tell. (Cursor's have none; Neuralwatt's usage is shown only.)
    pub(super) const fn judges_quota_used(self) -> bool {
        matches!(
            self,
            Self::Kimi | Self::OpencodeGo | Self::Codex | Self::ClaudeSubscription
        )
    }

    /// Whether a stop rule on balance is judged for the kind. (OpenRouter's is judged on the
    /// account balance or, without a Management key, what the key limit has left.)
    pub(super) const fn judges_balance(self) -> bool {
        matches!(self, Self::Neuralwatt | Self::Openrouter)
    }

    fn percent_unjudged(self, quota_fetched: bool) -> &'static str {
        match self {
            Self::ClaudeSubscription if !quota_fetched => {
                "Can't judge: this Claude plan runs on the agent-sdk backend, which does not report quota. New runs are never stopped by quota used."
            }
            Self::Neuralwatt => {
                "Can't judge: this provider's usage is shown only. New runs are never stopped by quota used; use the balance rule."
            }
            Self::Openrouter => {
                "Can't judge: OpenRouter reports a balance, not a quota used. New runs are never stopped by quota used; use the balance rule."
            }
            Self::Cursor => {
                "Can't judge: this provider's usage windows have no fixed period. New runs are never stopped by quota used."
            }
            _ => {
                "Can't judge: this provider reports no quota. New runs are never stopped by quota."
            }
        }
    }
}

/// The percent a quota-used text stands for: none for an empty text, else a whole number from 1
/// to 100. Anything else gets the reason it is refused for.
pub(super) fn parse_stop_percent(text: &str) -> Result<Option<u8>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| text.parse::<u8>().ok())
        .flatten()
        .filter(|percent| (1..=100).contains(percent))
        .map(Some)
        .ok_or_else(|| STOP_PERCENT_REASON.to_owned())
}

/// The dollars a balance text stands for: none for an empty text, else a whole number.
pub(super) fn parse_stop_balance(text: &str) -> Result<Option<u32>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| text.parse::<u32>().ok())
        .flatten()
        .map(Some)
        .ok_or_else(|| STOP_BALANCE_REASON.to_owned())
}

/// What one of the two fields is, as it is drawn.
struct Field<'a> {
    label: &'static str,
    help: &'static str,
    text: &'a mut String,
    /// Drawn before and after the text box.
    affix: (&'static str, &'static str),
    /// Why the provider cannot be judged by this rule: the field is off and says so.
    unjudged: Option<&'static str>,
    /// A line under the field: what the rule is judged on, or why it cannot be now.
    note: Option<&'static str>,
    /// Why the field is off for now (a save is running).
    busy: Option<&'static str>,
    error: Option<&'a str>,
}

fn stop_field(ui: &mut egui::Ui, field: Field<'_>) {
    let label = ui
        .horizontal(|ui| {
            let label = ui.label(field.label);
            info_mark(ui, &format!("About {}", field.label), field.help);
            label
        })
        .inner;
    let enabled = field.unjudged.is_none();
    // A field that cannot be judged shows nothing of what the file may hold for it: it is never
    // written from here.
    let mut empty = String::new();
    let text = if enabled { field.text } else { &mut empty };
    let (before, after) = field.affix;
    let response = ui
        .horizontal(|ui| {
            if !before.is_empty() {
                ui.label(muted(before));
            }
            let width = (ui.available_width() - 32.0).max(60.0);
            let response = ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(text)
                    .hint_text(if enabled {
                        "Empty to never stop"
                    } else {
                        "—"
                    })
                    .desired_width(width)
                    .background_color(palette().INPUT),
            );
            if !after.is_empty() {
                ui.label(muted(after));
            }
            response
        })
        .inner
        .labelled_by(label.id);
    if let Some(reason) = field.unjudged {
        response.on_disabled_hover_text(reason);
        ui.add(egui::Label::new(muted(reason)).wrap());
    } else if let Some(busy) = field.busy {
        response.on_disabled_hover_text(busy);
    }
    if let Some(note) = field.note {
        ui.add(egui::Label::new(muted(note)).wrap());
    }
    if let Some(error) = field.error {
        reason_label(ui, palette().ERROR_FG, error);
    }
}

impl ProviderForm {
    /// Whether the quota of the provider this form saves is fetched, so that a rule can be
    /// judged. It follows the save target: a form that edits a saved provider uses what the core
    /// reported for it (its backend decides), a form that saves a new one (Add, Duplicate, Keep as
    /// new) uses the default of its kind, where a Claude plan starts on the agent-sdk backend.
    pub(super) fn quota_fetched(&self) -> bool {
        match (&self.original, self.source_quota_fetched) {
            (Some(_), Some(fetched)) => fetched,
            _ => self.kind.quota_supported() && self.kind != FormKind::ClaudeSubscription,
        }
    }

    /// Whether a stop rule on quota used is judged for this provider: its kind reports usage
    /// windows and its quota is fetched.
    pub(super) fn judges_quota_used(&self) -> bool {
        self.kind.judges_quota_used() && self.quota_fetched()
    }

    /// Drops the typed quota used rule when the provider this form saves cannot judge it, after
    /// the form became a new provider (Duplicate, Keep as new). Nothing else is touched.
    pub(super) fn drop_unjudged_stop_percent(&mut self) {
        if !self.judges_quota_used() {
            self.stop_percent.clear();
        }
    }

    /// Whether the form error is one of the stop rule fields', shown under that field.
    pub(super) fn error_is_stop_rule(&self) -> bool {
        matches!(
            self.error.as_deref(),
            Some(STOP_PERCENT_REASON | STOP_BALANCE_REASON)
        )
    }

    /// The two stop rules, under the request limit: new runs avoid the provider while its quota
    /// used is at or above the first, or its balance below the second. `usage_unavailable` says
    /// that the saved Codex provider's usage numbers could not be read.
    pub(super) fn draw_stop_rules(
        &mut self,
        ui: &mut egui::Ui,
        balance: &OpenRouterBalance,
        usage_unavailable: bool,
    ) {
        let kind = self.kind;
        let percent_unjudged =
            (!self.judges_quota_used()).then(|| kind.percent_unjudged(self.quota_fetched()));
        let percent_error = self
            .error
            .clone()
            .filter(|error| error == STOP_PERCENT_REASON);
        let balance_error = self
            .error
            .clone()
            .filter(|error| error == STOP_BALANCE_REASON);
        // OpenRouter's rule is judged on what its reading names. With nothing read the field is
        // off, as for a kind that cannot judge it; a rule it holds is not shown, is never written
        // from here and so stays as it is.
        let (balance_unjudged, balance_note) = match (kind, balance) {
            (FormKind::Openrouter, OpenRouterBalance::Missing { .. }) => {
                (Some(OPENROUTER_NO_BALANCE), None)
            }
            (FormKind::Openrouter, reading) => (None, reading.judged_on()),
            (kind, _) => ((!kind.judges_balance()).then_some(BALANCE_UNJUDGED), None),
        };
        stop_field(
            ui,
            Field {
                label: STOP_PERCENT_LABEL,
                help: STOP_PERCENT_HELP,
                text: &mut self.stop_percent,
                affix: ("", "%"),
                unjudged: percent_unjudged,
                note: None,
                busy: None,
                error: percent_error.as_deref(),
            },
        );
        if usage_unavailable
            && kind == FormKind::Codex
            && percent_unjudged.is_none()
            && !self.stop_percent.trim().is_empty()
        {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(CODEX_NUMBERS_UNJUDGED)
                        .size(FONT_SMALL)
                        .color(palette().WARNING_FG),
                );
                manage_usage_link(ui);
            });
        }
        stop_field(
            ui,
            Field {
                label: STOP_BALANCE_LABEL,
                help: STOP_BALANCE_HELP,
                text: &mut self.stop_balance,
                affix: ("$", ""),
                unjudged: balance_unjudged,
                note: balance_note,
                busy: None,
                error: balance_error.as_deref(),
            },
        );
    }

    /// Whether a rule the kind judges is typed in the form.
    pub(super) fn has_stop_rule(&self) -> bool {
        (self.judges_quota_used() && !self.stop_percent.trim().is_empty())
            || (self.kind.judges_balance() && !self.stop_balance.trim().is_empty())
    }

    /// The note under the Show quota switch: with the switch off and a stop rule set, the quota is
    /// still fetched to enforce the rule.
    pub(super) fn draw_quota_note(&self, ui: &mut egui::Ui) {
        if self.show_quota || !self.has_stop_rule() {
            return;
        }
        ui.add(egui::Label::new(muted(format!("{} {QUOTA_STILL_FETCHED}", icons::INFO))).wrap());
    }

    /// The percent the field stands for, for the kinds that judge it (otherwise nothing is sent).
    pub(super) fn stop_percent_input(&self) -> Result<Option<u8>, String> {
        if self.judges_quota_used() {
            parse_stop_percent(&self.stop_percent)
        } else {
            Ok(None)
        }
    }

    /// The dollars the field stands for, for the kinds that judge it. While an OpenRouter field is
    /// off (nothing is judged) the text is neither read nor checked: the rule the provider already
    /// has is what is sent, or none for a new one.
    pub(super) fn stop_balance_input(&self) -> Result<Option<u32>, String> {
        if self.kind == FormKind::Openrouter && self.balance_unjudged {
            return Ok(self.saved_stop_balance);
        }
        if self.kind.judges_balance() {
            parse_stop_balance(&self.stop_balance)
        } else {
            Ok(None)
        }
    }
}

/// What the list says of a provider's stop rule, under its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StopLine {
    /// The provider's quota is not one a rule can judge.
    CantJudge,
    /// New runs avoid it now; the reason is a short sentence, and `waiting` runs wait for it to lift.
    Stopped { reason: String, waiting: u32 },
    /// A rule is set and the judge has no value for it now (or has not seen the rule yet).
    CantJudgeNotStopped,
    /// A rule is set and does not stop the provider now.
    Open,
    /// No rule is set.
    NoRule,
}

/// The state of `provider` from the quotas the footer holds and the rules it has saved. A
/// missing observation is never read as "no rule".
pub(super) fn stop_line(provider: &ProviderView, quotas: &[wire::ProviderQuota]) -> StopLine {
    if !provider.quota_supported {
        return StopLine::CantJudge;
    }
    let routing = quotas
        .iter()
        .find(|quota| quota.profile == provider.name)
        .and_then(|quota| quota.routing.as_ref());
    match routing {
        Some(routing) => match routing.state {
            QuotaRoutingState::Stopped => StopLine::Stopped {
                reason: stopped_reason(routing),
                waiting: routing.waiting,
            },
            QuotaRoutingState::Undetermined => StopLine::CantJudgeNotStopped,
            QuotaRoutingState::Open => StopLine::Open,
        },
        None if provider.stop_at_quota_used_percent.is_some()
            || provider.stop_below_balance_usd.is_some() =>
        {
            StopLine::CantJudgeNotStopped
        }
        None => StopLine::NoRule,
    }
}

fn stopped_reason(routing: &wire::QuotaRouting) -> String {
    let mut reasons = Vec::new();
    if let Some(used) = routing
        .used
        .filter(|rule| rule.state == QuotaRoutingState::Stopped)
    {
        let percent = used.used_basis_points.map_or(0, |bp| bp / 100);
        reasons.push(format!("quota {percent}% ≥ {}%", used.threshold_percent));
    }
    if let Some(balance) = routing
        .balance
        .filter(|rule| rule.state == QuotaRoutingState::Stopped)
    {
        reasons.push(format!(
            "balance {} < {}",
            crate::core_client::features::diagnostics::quota::usd(
                balance.balance_cents.unwrap_or_default()
            ),
            crate::core_client::features::diagnostics::quota::usd(
                i64::from(balance.threshold_usd) * 100
            ),
        ));
    }
    reasons.join("; ")
}

impl StopLine {
    /// The second line of the row, and its colour, for a provider of `kind` whose default model is
    /// `model`. The state comes before the model so a narrow row, which cuts the end of the line,
    /// still says it.
    pub(super) fn row_line(&self, kind: &str, model: &str) -> (String, egui::Color32) {
        let state = match self {
            Self::Stopped { reason, waiting } => {
                let line = match waiting {
                    0 => format!("■ Stopped: {reason}"),
                    waiting => format!("■ Stopped · {waiting} waiting: {reason}"),
                };
                return (line, palette().WARNING_FG);
            }
            Self::Open => None,
            Self::CantJudge => Some("Can't judge"),
            Self::CantJudgeNotStopped => Some("Can't judge · not stopped"),
            Self::NoRule => Some("No stop rule"),
        };
        let mut parts = vec![kind];
        parts.extend(state);
        if !model.is_empty() {
            parts.push(model);
        }
        (parts.join(" · "), palette().TEXT_MUTED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::provider_defaults::NewProviderDefaults;
    use workbench_protocol::namespaces::diagnostics::{
        ProviderQuota, QuotaBalanceRule, QuotaProvider, QuotaRouting, QuotaState, QuotaUsedRule,
    };
    use workbench_protocol::namespaces::settings::ProviderKind;

    fn view(kind: ProviderKind, quota_supported: bool) -> ProviderView {
        ProviderView {
            kind,
            quota_supported,
            ..super::super::tests::provider("p")
        }
    }

    fn quota(routing: Option<QuotaRouting>) -> ProviderQuota {
        ProviderQuota {
            profile: "p".into(),
            provider: QuotaProvider::Codex,
            state: QuotaState::Ready,
            fetched_at_ms: Some(1),
            windows: Vec::new(),
            issue: None,
            hidden_from_status_bar: false,
            routing,
        }
    }

    fn used(state: QuotaRoutingState, bp: Option<u16>) -> QuotaRouting {
        QuotaRouting {
            waiting: 0,
            state,
            used: Some(QuotaUsedRule {
                threshold_percent: 90,
                state,
                used_basis_points: bp,
            }),
            balance: None,
        }
    }

    // Given: each of the six states of a provider the list can find itself in
    // When: the list reads its stop line
    // Then: a kind with no quota says it can't judge, a stopped one says why, an undetermined one
    //       says it can't judge and is not stopped, an open one is an ordinary row, and a rule the
    //       judge has not shown yet is never read as "no rule"
    #[test]
    fn the_list_tells_the_six_stop_states_apart() {
        use QuotaRoutingState::{Open, Stopped, Undetermined};
        let codex = view(ProviderKind::OpenaiCodex, true);
        let ruled = ProviderView {
            stop_at_quota_used_percent: Some(90),
            ..codex.clone()
        };
        let none: &[ProviderQuota] = &[];
        assert_eq!(
            stop_line(&view(ProviderKind::Openai, false), none),
            StopLine::CantJudge
        );
        assert_eq!(
            stop_line(&codex, &[quota(Some(used(Stopped, Some(9_200))))]),
            StopLine::Stopped {
                reason: "quota 92% ≥ 90%".into(),
                waiting: 0,
            }
        );
        assert_eq!(
            stop_line(&ruled, &[quota(Some(used(Undetermined, None)))]),
            StopLine::CantJudgeNotStopped
        );
        assert_eq!(
            stop_line(&ruled, &[quota(Some(used(Open, Some(100))))]),
            StopLine::Open
        );
        assert_eq!(stop_line(&ruled, none), StopLine::CantJudgeNotStopped);
        assert_eq!(
            stop_line(&ruled, &[quota(None)]),
            StopLine::CantJudgeNotStopped
        );
        assert_eq!(stop_line(&codex, none), StopLine::NoRule);
        assert_eq!(stop_line(&codex, &[quota(None)]), StopLine::NoRule);
    }

    // Given: a provider that was stopped
    // When: the next quota snapshot has the fetch failed (undetermined)
    // Then: the stop mark goes and the line says it can't judge, not that there is no rule
    #[test]
    fn a_failed_fetch_after_a_stop_reads_as_cant_judge() {
        use QuotaRoutingState::{Stopped, Undetermined};
        let ruled = ProviderView {
            stop_at_quota_used_percent: Some(90),
            ..view(ProviderKind::OpenaiCodex, true)
        };
        let stopped = [quota(Some(used(Stopped, Some(9_200))))];
        assert!(matches!(
            stop_line(&ruled, &stopped),
            StopLine::Stopped { .. }
        ));
        let failed = [quota(Some(used(Undetermined, None)))];
        assert_eq!(stop_line(&ruled, &failed), StopLine::CantJudgeNotStopped);
    }

    #[test]
    fn a_balance_stop_names_both_amounts_and_a_second_reason_is_joined() {
        let routing = QuotaRouting {
            waiting: 0,
            state: QuotaRoutingState::Stopped,
            used: Some(QuotaUsedRule {
                threshold_percent: 90,
                state: QuotaRoutingState::Stopped,
                used_basis_points: Some(9_050),
            }),
            balance: Some(QuotaBalanceRule {
                threshold_usd: 5,
                state: QuotaRoutingState::Stopped,
                balance_cents: Some(320),
            }),
        };
        assert_eq!(
            stopped_reason(&routing),
            "quota 90% ≥ 90%; balance $3.20 < $5.00"
        );
    }

    #[test]
    fn the_row_line_keeps_the_usual_line_except_for_a_stop() {
        let line = |state: StopLine, model: &str| state.row_line("Codex", model).0;
        assert_eq!(line(StopLine::Open, "gpt-5"), "Codex · gpt-5");
        assert_eq!(line(StopLine::Open, ""), "Codex");
        assert_eq!(
            line(
                StopLine::Stopped {
                    reason: "quota 92% ≥ 90%".into(),
                    waiting: 0
                },
                "gpt-5"
            ),
            "■ Stopped: quota 92% ≥ 90%"
        );
        let waiting = StopLine::Stopped {
            reason: "quota 92% ≥ 90%".into(),
            waiting: 3,
        };
        let (text, color) = waiting.row_line("Codex", "gpt-5");
        assert_eq!(text, "■ Stopped · 3 waiting: quota 92% ≥ 90%");
        assert_eq!(color, palette().WARNING_FG);
        assert_eq!(
            line(StopLine::NoRule, "gpt-5"),
            "Codex · No stop rule · gpt-5"
        );
        assert_eq!(
            line(StopLine::CantJudge, "gpt-5"),
            "Codex · Can't judge · gpt-5"
        );
        assert_eq!(
            line(StopLine::CantJudgeNotStopped, ""),
            "Codex · Can't judge · not stopped"
        );
    }

    #[test]
    fn a_percent_is_a_whole_number_from_one_to_a_hundred_and_a_balance_whole_dollars() {
        assert_eq!(parse_stop_percent(""), Ok(None));
        assert_eq!(parse_stop_percent(" 90 "), Ok(Some(90)));
        assert_eq!(parse_stop_percent("1"), Ok(Some(1)));
        assert_eq!(parse_stop_percent("100"), Ok(Some(100)));
        for bad in ["0", "101", "256", "-1", "9.5", "ninety", "%"] {
            assert_eq!(
                parse_stop_percent(bad),
                Err(STOP_PERCENT_REASON.to_owned()),
                "{bad}"
            );
        }
        assert_eq!(parse_stop_balance(""), Ok(None));
        assert_eq!(parse_stop_balance("0"), Ok(Some(0)));
        assert_eq!(parse_stop_balance("5"), Ok(Some(5)));
        assert_eq!(parse_stop_balance("4294967295"), Ok(Some(u32::MAX)));
        for bad in ["-1", "3.20", "$5", "4294967296", "x"] {
            assert_eq!(
                parse_stop_balance(bad),
                Err(STOP_BALANCE_REASON.to_owned()),
                "{bad}"
            );
        }
    }

    // Given: a form of every kind with both fields typed
    // When: it becomes the input
    // Then: a rule goes only for a kind the core accepts it for, so the core never refuses a form
    //       for a field the screen had turned off
    #[test]
    fn a_form_sends_only_the_rules_its_kind_judges_and_the_core_accepts_them() {
        for kind in [
            FormKind::Custom,
            FormKind::Openai,
            FormKind::ClaudeApi,
            FormKind::Kimi,
            FormKind::OpencodeGo,
            FormKind::Neuralwatt,
            FormKind::Codex,
            FormKind::ClaudeSubscription,
            FormKind::Cursor,
        ] {
            let mut form = ProviderForm::new(
                kind,
                NewProviderDefaults {
                    name: "p".into(),
                    base_url: "https://x.test".into(),
                    models: vec!["m".into()],
                    default_model: "m".into(),
                    credential_env: None,
                },
            );
            form.env_credential = true;
            form.original = Some("p".into());
            form.source_quota_fetched = Some(kind.quota_supported());
            form.env_var = "KEY".into();
            form.stop_percent = "90".into();
            form.stop_balance = "5".into();
            let input = form.to_input().expect("a form with valid rules");
            let (percent, usd) = input.stop_rules();
            assert_eq!(percent.is_some(), kind.judges_quota_used(), "{kind:?}");
            assert_eq!(usd.is_some(), kind.judges_balance(), "{kind:?}");
            let provider_kind = input.provider_kind();
            assert_eq!(provider_kind.judges_quota_used(), kind.judges_quota_used());
            assert_eq!(provider_kind.judges_balance(), kind.judges_balance());
        }
    }

    // Given: a saved Kimi provider with a rule
    // When: its form is opened and edited
    // Then: the field holds the rule, and emptying it is an edit
    #[test]
    fn a_saved_rule_opens_in_the_form_and_emptying_it_is_an_edit() {
        let saved = ProviderView {
            stop_at_quota_used_percent: Some(85),
            ..view(ProviderKind::KimiSubscription, true)
        };
        let opened = ProviderForm::from_view(&saved).expect("an editable provider");
        assert_eq!(opened.stop_percent, "85");
        assert_eq!(opened.stop_percent_input(), Ok(Some(85)));
        let mut form = opened.clone();
        assert!(!form.edited_from(&opened));
        form.stop_percent.clear();
        assert!(form.edited_from(&opened));
        assert_eq!(form.stop_percent_input(), Ok(None));
    }

    // Given: a Claude subscription that fetches no quota (the agent-sdk backend, which a new one
    //        starts on) and one on the native backend
    // When: each form is opened (or created), a quota-used rule is typed, and the form is sent
    // Then: only the native one judges the rule: the other sends none, has no rule to note, and
    //       says why the field is off
    #[test]
    fn a_claude_plan_that_fetches_no_quota_judges_no_rule() {
        let defaults = || NewProviderDefaults {
            name: "claude".into(),
            base_url: "https://api.anthropic.com".into(),
            models: vec!["m".into()],
            default_model: "m".into(),
            credential_env: None,
        };
        let fresh = ProviderForm::new(FormKind::ClaudeSubscription, defaults());
        let sdk = ProviderForm::from_view(&view(ProviderKind::AnthropicSubscription, false))
            .expect("an editable provider");
        let native = ProviderForm::from_view(&view(ProviderKind::AnthropicSubscription, true))
            .expect("an editable provider");
        let mut forms = [fresh, sdk, native.clone()];
        for (form, judged) in forms.iter_mut().zip([false, false, true]) {
            form.stop_percent = "90".into();
            form.show_quota = false;
            assert_eq!(form.judges_quota_used(), judged);
            assert_eq!(form.has_stop_rule(), judged);
            assert_eq!(form.stop_percent_input(), Ok(judged.then_some(90)));
        }

        // The native form saved as a new provider (Duplicate, Keep as new) is a new Claude plan,
        // which starts on the agent-sdk backend: it follows the save target, not its source.
        let mut copy = native.clone();
        copy.stop_percent = "70".into();
        assert!(copy.judges_quota_used());
        copy.original = None;
        assert!(!copy.judges_quota_used());
        assert_eq!(copy.stop_percent_input(), Ok(None));
        copy.drop_unjudged_stop_percent();
        assert_eq!(copy.stop_percent, "");

        // A Codex plan (its quota is always fetched) keeps its rule as a new provider.
        let mut codex = ProviderForm::from_view(&view(ProviderKind::OpenaiCodex, true))
            .expect("an editable provider");
        codex.stop_percent = "70".into();
        codex.original = None;
        codex.drop_unjudged_stop_percent();
        assert_eq!(codex.stop_percent, "70");
        assert_eq!(codex.stop_percent_input(), Ok(Some(70)));
        assert!(
            FormKind::ClaudeSubscription
                .percent_unjudged(false)
                .contains("agent-sdk")
        );
    }
}
