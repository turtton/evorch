//! The verdict of a profile's stop rules on its latest quota reading.
//!
//! The judgment looks only at a [`QuotaBasis`], which an adapter builds from the whole reading
//! before the shown windows are cut down. There is no table of provider kinds here: what a
//! provider lets a rule judge on is decided where its response is parsed.
use config::ProviderProfileConfig;
use providers::provider::format_usd_cents;
use workbench_protocol::namespaces::diagnostics::{
    ProviderQuota, QuotaBalanceRule, QuotaRouting, QuotaRoutingState, QuotaState, QuotaUsedRule,
};

/// What a stop rule may judge on, kept in the host and never sent to a client.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuotaBasis {
    /// The highest used share, in basis points, among the windows whose period and scope the
    /// response fixes by its structure and whose value is valid.
    pub used_bp: Option<u16>,
    /// Some judged window has an invalid value, or no window is judged at all.
    pub used_unknown: bool,
    /// The balance in whole cents, for a profile whose response carries one.
    pub balance_cents: Option<i64>,
}

/// Collects a [`QuotaBasis`] from the windows an adapter judges on.
#[derive(Debug, Default)]
pub(super) struct BasisBuilder {
    used_bp: Option<u16>,
    unknown: bool,
    judged: usize,
    balance_cents: Option<i64>,
}

impl BasisBuilder {
    /// A window a rule may judge on, given its remaining share in basis points (`None`: the
    /// value is not valid).
    pub(super) fn judged(&mut self, remaining_basis_points: Option<u16>) {
        self.judged += 1;
        match remaining_basis_points.filter(|bp| *bp <= 10_000) {
            Some(remaining) => {
                let used = 10_000 - remaining;
                self.used_bp = Some(self.used_bp.map_or(used, |best| best.max(used)));
            }
            None => self.unknown = true,
        }
    }

    pub(super) fn balance(&mut self, cents: Option<i64>) {
        self.balance_cents = self.balance_cents.or(cents);
    }

    pub(super) fn finish(self) -> QuotaBasis {
        QuotaBasis {
            used_bp: self.used_bp,
            used_unknown: self.unknown || self.judged == 0,
            balance_cents: self.balance_cents,
        }
    }
}

/// The stop rules applied to one profile.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rules {
    pub used_percent: Option<u8>,
    pub balance_usd: Option<u32>,
}

impl Rules {
    pub(super) fn of(profile: &ProviderProfileConfig) -> Self {
        Self {
            used_percent: profile.stop_at_quota_used_percent,
            balance_usd: profile.stop_below_balance_usd,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.used_percent.is_none() && self.balance_usd.is_none()
    }
}

/// The routing view of a profile and the reason new runs avoid it, when they do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Verdict {
    pub routing: QuotaRouting,
    pub stop_reason: Option<String>,
}

/// Judges `view` against `rules`. `None` when there is no rule. A reading that is not fresh
/// (loading, failed, stale) decides nothing: the profile is not stopped.
pub(super) fn judge(view: &ProviderQuota, basis: &QuotaBasis, rules: &Rules) -> Option<Verdict> {
    if rules.is_empty() {
        return None;
    }
    let fresh = view.state == QuotaState::Ready;
    let mut reasons = Vec::new();
    let used = rules.used_percent.map(|threshold| {
        let bp = basis.used_bp.filter(|_| fresh);
        let (state, shown) = match bp {
            Some(bp) if u32::from(bp) >= u32::from(threshold) * 100 => {
                reasons.push(format!("quota {}% ≥ {threshold}%", bp / 100));
                (QuotaRoutingState::Stopped, Some(bp))
            }
            Some(bp) if !basis.used_unknown => (QuotaRoutingState::Open, Some(bp)),
            _ => (QuotaRoutingState::Undetermined, None),
        };
        QuotaUsedRule {
            threshold_percent: threshold,
            state,
            used_basis_points: shown,
        }
    });
    let balance = rules.balance_usd.map(|threshold| {
        let cents = basis.balance_cents.filter(|_| fresh);
        let (state, shown) = match cents {
            Some(cents) if cents < i64::from(threshold) * 100 => {
                reasons.push(format!(
                    "balance {} < {}",
                    format_usd_cents(cents),
                    format_usd_cents(i64::from(threshold) * 100)
                ));
                (QuotaRoutingState::Stopped, Some(cents))
            }
            Some(cents) => (QuotaRoutingState::Open, Some(cents)),
            None => (QuotaRoutingState::Undetermined, None),
        };
        QuotaBalanceRule {
            threshold_usd: threshold,
            state,
            balance_cents: shown,
        }
    });
    let state = QuotaRouting::combined_state(used.as_ref(), balance.as_ref());
    Some(Verdict {
        routing: QuotaRouting {
            waiting: 0,
            state,
            used,
            balance,
        },
        stop_reason: (!reasons.is_empty()).then(|| reasons.join("; ")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use QuotaRoutingState::{Open, Stopped, Undetermined};
    use workbench_protocol::namespaces::diagnostics::QuotaProvider;

    fn view(state: QuotaState) -> ProviderQuota {
        ProviderQuota {
            profile: "p".into(),
            provider: QuotaProvider::Codex,
            state,
            fetched_at_ms: None,
            windows: vec![],
            issue: None,
            hidden_from_status_bar: false,
            routing: None,
        }
    }

    fn used(percent: u8) -> Rules {
        Rules {
            used_percent: Some(percent),
            balance_usd: None,
        }
    }

    fn balance(usd: u32) -> Rules {
        Rules {
            used_percent: None,
            balance_usd: Some(usd),
        }
    }

    fn basis(used_bp: Option<u16>, used_unknown: bool, cents: Option<i64>) -> QuotaBasis {
        QuotaBasis {
            used_bp,
            used_unknown,
            balance_cents: cents,
        }
    }

    fn state_of(verdict: Option<Verdict>) -> QuotaRoutingState {
        verdict.expect("a rule is applied").routing.state
    }

    // Given: a threshold of 90% / When: the used share is 8999 and 9000 basis points
    // Then: 8999 (shown as 89%) passes and 9000 (shown as 90%) stops, as the shown number says
    #[test]
    fn the_used_threshold_is_met_exactly_at_the_shown_percent() {
        let ready = view(QuotaState::Ready);
        assert_eq!(
            state_of(judge(&ready, &basis(Some(8999), false, None), &used(90))),
            Open
        );
        let stopped = judge(&ready, &basis(Some(9000), false, None), &used(90)).unwrap();
        assert_eq!(stopped.routing.state, Stopped);
        assert_eq!(stopped.stop_reason.as_deref(), Some("quota 90% ≥ 90%"));
        let full = judge(&ready, &basis(Some(10_000), false, None), &used(100)).unwrap();
        assert_eq!(full.routing.state, Stopped);
        assert_eq!(
            state_of(judge(&ready, &basis(Some(9999), false, None), &used(100))),
            Open
        );
    }

    // Given: a window at or over the threshold and another whose value is invalid
    // Then: the known one stops the profile; below the threshold the invalid one leaves it undecided
    #[test]
    fn an_unknown_window_only_matters_below_the_threshold() {
        let ready = view(QuotaState::Ready);
        assert_eq!(
            state_of(judge(&ready, &basis(Some(9500), true, None), &used(90))),
            Stopped
        );
        let undecided = judge(&ready, &basis(Some(1000), true, None), &used(90)).unwrap();
        assert_eq!(undecided.routing.state, Undetermined);
        assert_eq!(undecided.routing.used.unwrap().used_basis_points, None);
        assert_eq!(undecided.stop_reason, None);
        assert_eq!(
            state_of(judge(&ready, &basis(None, true, None), &used(90))),
            Undetermined
        );
    }

    // Given: balances around a $5 floor / When: judged
    // Then: $5.00 passes, $4.99 stops, a negative balance stops even at a floor of $0, a missing
    //       balance decides nothing, and the reason shows both amounts in cents
    #[test]
    fn the_balance_floor_is_compared_in_cents() {
        let ready = view(QuotaState::Ready);
        let at = |cents| judge(&ready, &basis(None, true, Some(cents)), &balance(5)).unwrap();
        assert_eq!(at(500).routing.state, Open);
        assert_eq!(at(499).routing.state, Stopped);
        assert_eq!(
            at(320).stop_reason.as_deref(),
            Some("balance $3.20 < $5.00")
        );
        assert_eq!(
            state_of(judge(&ready, &basis(None, true, Some(-1)), &balance(0))),
            Stopped
        );
        assert_eq!(
            state_of(judge(&ready, &basis(None, true, Some(0)), &balance(0))),
            Open
        );
        assert_eq!(
            state_of(judge(&ready, &basis(None, true, None), &balance(5))),
            Undetermined
        );
    }

    // Given: both rules / When: one stops, one is undecided, both open
    // Then: any stop wins, an undecided one keeps the profile undecided, and the reasons are joined
    #[test]
    fn rules_combine_by_or() {
        let ready = view(QuotaState::Ready);
        let both = Rules {
            used_percent: Some(90),
            balance_usd: Some(5),
        };
        let stopped = judge(&ready, &basis(Some(9100), false, Some(300)), &both).unwrap();
        assert_eq!(stopped.routing.state, Stopped);
        assert_eq!(
            stopped.stop_reason.as_deref(),
            Some("quota 91% ≥ 90%; balance $3.00 < $5.00")
        );
        assert_eq!(
            state_of(judge(&ready, &basis(Some(100), true, Some(300)), &both)),
            Stopped
        );
        assert_eq!(
            state_of(judge(&ready, &basis(Some(100), false, None), &both)),
            Undetermined
        );
        assert_eq!(
            state_of(judge(&ready, &basis(Some(100), false, Some(900)), &both)),
            Open
        );
    }

    // Given: a reading that is loading, failed or stale, whatever the last basis said
    // Then: nothing is judged and the profile is not stopped; no rule gives no verdict at all
    #[test]
    fn a_reading_that_is_not_fresh_decides_nothing() {
        for state in [
            QuotaState::Loading,
            QuotaState::Unavailable,
            QuotaState::Stale,
        ] {
            let verdict = judge(
                &view(state),
                &basis(Some(10_000), false, Some(-100)),
                &used(90),
            )
            .unwrap();
            assert_eq!(verdict.routing.state, Undetermined, "{state:?}");
            assert_eq!(verdict.stop_reason, None);
        }
        assert_eq!(
            judge(
                &view(QuotaState::Ready),
                &basis(Some(10_000), false, None),
                &Rules::default()
            ),
            None
        );
    }

    // Given: judged windows reported by an adapter
    // Then: the basis keeps the highest used share, marks invalid values and the lack of any judged window
    #[test]
    fn a_basis_keeps_the_highest_used_share() {
        let mut builder = BasisBuilder::default();
        builder.judged(Some(7000));
        builder.judged(Some(2000));
        builder.judged(Some(5000));
        assert_eq!(builder.finish(), basis(Some(8000), false, None));
        let mut builder = BasisBuilder::default();
        builder.judged(None);
        builder.judged(Some(10_000));
        assert_eq!(builder.finish(), basis(Some(0), true, None));
        assert_eq!(BasisBuilder::default().finish(), basis(None, true, None));
    }
}
