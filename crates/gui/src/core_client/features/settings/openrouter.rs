//! What the OpenRouter form adds: the optional Management key under ACCOUNT and the balance its
//! reading names. OpenRouter reports one amount, the account balance when a Management key is
//! set, else what the key's own spending limit has left, else nothing; the balance stop rule is
//! judged on whichever it is.
use super::provider_form::{FormKind, ProviderForm};
use crate::theme::{
    text::muted,
    tokens::*,
    widgets::{ghost, soft_frame},
};
use workbench_protocol::namespaces::diagnostics::{ProviderQuota, QuotaState};
use workbench_protocol::namespaces::settings::CredentialRef;

const MANAGEMENT_HELP: &str = "Optional. Used only to read the account credit balance.";

/// What the balance rule of an OpenRouter provider is judged on now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OpenRouterBalance {
    /// The account balance, read with a Management key.
    Account(String),
    /// What the spending limit of the API key has left.
    KeyLimit(String),
    /// Nothing is read: no balance, no key limit, or a reading that is not in yet.
    Missing { loading: bool },
}

impl OpenRouterBalance {
    /// What the balance rule is judged on, for the line under its field.
    pub(super) const fn judged_on(&self) -> Option<&'static str> {
        match self {
            Self::Account(_) => Some("Judged on: account balance"),
            Self::KeyLimit(_) => Some("Judged on: key limit remaining"),
            Self::Missing { .. } => None,
        }
    }
}

/// The balance the reading of provider `name` names, in whole dollars. Only a reading that succeeded
/// (`Ready`) names one: a failed, stale or not yet arrived reading names nothing, so a rule is never
/// taken to be judged on a value the core does not judge on.
pub(super) fn openrouter_balance(
    quotas: &[ProviderQuota],
    name: Option<&str>,
) -> OpenRouterBalance {
    let quota = name.and_then(|name| quotas.iter().find(|quota| quota.profile == name));
    let amount = |id: &str| {
        quota
            .filter(|quota| quota.state == QuotaState::Ready)?
            .windows
            .iter()
            .find(|window| window.id == id)?
            .usage_label
            .as_deref()
            .map(|label| whole_dollars(label.strip_suffix(" remaining").unwrap_or(label)))
    };
    if let Some(amount) = amount("balance") {
        OpenRouterBalance::Account(amount)
    } else if let Some(amount) = amount("key_limit") {
        OpenRouterBalance::KeyLimit(amount)
    } else {
        OpenRouterBalance::Missing {
            loading: quota.is_some_and(|quota| quota.state == QuotaState::Loading),
        }
    }
}

/// `amount` ("$12.40", "-$1.20") in whole dollars, rounded down as the stop rule compares it: a
/// balance of $4.99 is "$4" and below a floor of $5. What is not an amount is returned as it is.
fn whole_dollars(amount: &str) -> String {
    let (negative, digits) = match amount.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, amount),
    };
    let cents = digits.strip_prefix('$').and_then(|number| {
        let (dollars, cents) = number.split_once('.')?;
        (cents.len() == 2).then_some(())?;
        dollars
            .parse::<i64>()
            .ok()?
            .checked_mul(100)?
            .checked_add(cents.parse::<i64>().ok()?)
    });
    match cents {
        Some(cents) => {
            let cents = if negative { -cents } else { cents };
            let dollars = cents.div_euclid(100);
            if dollars < 0 {
                format!("-${}", -dollars)
            } else {
                format!("${dollars}")
            }
        }
        None => amount.to_owned(),
    }
}

impl ProviderForm {
    /// The Management key field under the API key of an OpenRouter provider, and the balance the
    /// provider reports. The key is typed here and stored when the form is saved; a saved one is
    /// only said to be stored, and can be replaced by typing another or removed.
    pub(super) fn draw_management_key(&mut self, ui: &mut egui::Ui, balance: &OpenRouterBalance) {
        if self.kind != FormKind::Openrouter {
            return;
        }
        ui.add_space(SP_2);
        soft_frame(palette().SURFACE_RAISED)
            .stroke(egui::Stroke::new(1.0, palette().BORDER))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let label = ui
                    .horizontal(|ui| {
                        let label = ui.label("Management key");
                        ui.label(muted("(optional)"));
                        label
                    })
                    .inner;
                self.draw_management_field(ui, label.id);
                ui.add(egui::Label::new(muted(MANAGEMENT_HELP)).wrap());
            });
        if self.original.is_some() {
            draw_balance(ui, balance);
        }
    }

    fn draw_management_field(&mut self, ui: &mut egui::Ui, label: egui::Id) {
        let hint = match &self.management_credential {
            Some(CredentialRef::Keyring { .. }) => {
                "\u{2022}\u{2022}\u{2022}\u{2022} stored \u{b7} paste a new key to replace"
            }
            Some(CredentialRef::Env { .. }) => {
                "Read from an environment variable \u{b7} paste a key to store instead"
            }
            None => "Paste Management key",
        };
        let id = egui::Id::unique(("provider-management-key", self.serial));
        let mut output = egui::TextEdit::singleline(self.management_key.text_mut())
            .id(id)
            .password(true)
            .hint_text(hint)
            .desired_width(ui.available_width())
            .background_color(palette().INPUT)
            .show(ui);
        output.response.response.clone().labelled_by(label);
        // As for the API key: nothing typed stays in the undo history of the field.
        output.state.clear_undoer();
        output.state.store(ui.ctx(), output.response.id);
        let removable = self.management_credential.is_some() && self.management_key.is_blank();
        if let Some(CredentialRef::Env { var }) = &self.management_credential {
            ui.add(egui::Label::new(muted(format!("Environment variable: {var}"))).wrap());
        }
        if removable
            && ui
                .add(ghost("Remove Management key"))
                .on_hover_text("The key stays stored until you save; saving removes it.")
                .clicked()
        {
            self.management_credential = None;
        }
    }
}

/// The balance line under the Management key: the account balance, what the key limit has left
/// (not the account balance), or a dash.
fn draw_balance(ui: &mut egui::Ui, balance: &OpenRouterBalance) {
    ui.add_space(SP_1);
    let (label, amount, note) = match balance {
        OpenRouterBalance::Account(amount) => (
            "Account balance",
            Some(amount.as_str()),
            Some("total_credits \u{2212} total_usage"),
        ),
        OpenRouterBalance::KeyLimit(amount) => (
            "Key limit remaining",
            Some(amount.as_str()),
            Some("limit_remaining of this API key \u{2014} not the account balance"),
        ),
        OpenRouterBalance::Missing { .. } => ("Balance", None, None),
    };
    ui.horizontal(|ui| {
        ui.label(label);
        match (amount, balance) {
            (Some(amount), _) => {
                ui.label(crate::theme::text::medium(amount));
            }
            (None, OpenRouterBalance::Missing { loading: true }) => {
                ui.label(muted("Loading\u{2026}"));
            }
            (None, _) => {
                ui.label(muted("\u{2013}"));
            }
        }
    });
    if let Some(note) = note {
        ui.add(egui::Label::new(muted(note)).wrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::namespaces::diagnostics::{QuotaProvider, QuotaWindow};

    fn quota(state: QuotaState, windows: Vec<QuotaWindow>) -> ProviderQuota {
        ProviderQuota {
            profile: "or".into(),
            provider: QuotaProvider::Openrouter,
            state,
            fetched_at_ms: Some(1),
            windows,
            issue: None,
            hidden_from_status_bar: false,
            routing: None,
        }
    }

    fn window(id: &str, usage: &str) -> QuotaWindow {
        QuotaWindow {
            id: id.into(),
            label: id.into(),
            remaining_basis_points: None,
            resets_at_ms: None,
            duration_seconds: None,
            usage_label: Some(usage.into()),
        }
    }

    // Given: amounts as the reading words them
    // When: they are shown
    // Then: they are whole dollars, rounded down so that they agree with the stop rule, and what
    //       is not an amount is left alone
    #[test]
    fn amounts_are_whole_dollars_rounded_down() {
        for (amount, shown) in [
            ("$12.40", "$12"),
            ("$4.99", "$4"),
            ("$5.00", "$5"),
            ("$0.01", "$0"),
            ("-$1.20", "-$2"),
            ("-$0.50", "-$1"),
            ("unknown", "unknown"),
            ("$1,000.00", "$1,000.00"),
        ] {
            assert_eq!(whole_dollars(amount), shown, "{amount}");
        }
    }

    // Given: the readings an OpenRouter profile can have
    // When: the form reads the balance it judges on
    // Then: the account balance wins over the key limit, each shows its amount without the
    //       "remaining" the window adds, and anything else (no window, another profile, not
    //       saved yet) names nothing
    #[test]
    fn the_balance_is_the_account_balance_then_the_key_limit_then_nothing() {
        let account = quota(
            QuotaState::Ready,
            vec![
                window("key_limit", "$3.80 remaining"),
                window("balance", "$12.40 remaining"),
            ],
        );
        let key_only = quota(
            QuotaState::Ready,
            vec![window("key_limit", "$3.80 remaining")],
        );
        let nothing = quota(QuotaState::Ready, Vec::new());
        let loading = quota(QuotaState::Loading, Vec::new());
        assert_eq!(
            openrouter_balance(&[account], Some("or")),
            OpenRouterBalance::Account("$12".into())
        );
        assert_eq!(
            openrouter_balance(std::slice::from_ref(&key_only), Some("or")),
            OpenRouterBalance::KeyLimit("$3".into())
        );
        assert_eq!(
            openrouter_balance(&[nothing], Some("or")),
            OpenRouterBalance::Missing { loading: false }
        );
        assert_eq!(
            openrouter_balance(&[loading], Some("or")),
            OpenRouterBalance::Missing { loading: true }
        );
        // A reading that failed keeps its last windows, but is not what the core judges on.
        for state in [QuotaState::Stale, QuotaState::Unavailable] {
            let failed = quota(state, vec![window("balance", "$12.40 remaining")]);
            assert_eq!(
                openrouter_balance(&[failed], Some("or")),
                OpenRouterBalance::Missing { loading: false }
            );
        }
        assert_eq!(
            openrouter_balance(std::slice::from_ref(&key_only), Some("another")),
            OpenRouterBalance::Missing { loading: false }
        );
        assert_eq!(
            openrouter_balance(&[key_only], None),
            OpenRouterBalance::Missing { loading: false }
        );
    }
}
