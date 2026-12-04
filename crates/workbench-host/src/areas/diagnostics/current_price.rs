//! Ledger rows priced at the prices in force when a read began (the usage summary's
//! `current` cost).
//!
//! A request is priced exactly as the recorder prices it when it completes: the
//! profile's schedule for its provider/profile/model, the tier its own input size
//! selects and the speed of its service tier. Only the prices differ from the recorded
//! ones. A roll-up has lost the size and the service tier of its requests, so a day is
//! priced at the standard base prices per token kind; pricing a day's summed input as
//! one huge request would select a tier that no request was in.
use super::micro_usd;
use config::types::provider::{ModelPricing, PriceSchedule};
use recorder::pricing::{TokenUsage, UsagePricing, speed};
use std::collections::HashMap;
use storage::usage::{UsageDailyRow, UsageRequestRow};
use workbench_protocol::namespaces::diagnostics::CurrentCost;

type Key<'a> = (&'a str, Option<&'a str>, &'a str);

/// Prices rows from one snapshot of the prices. The schedule of a provider, profile and
/// model is resolved once (resolving reads the catalog), however many rows share it.
pub(super) struct CurrentPricer<'a> {
    pricing: &'a UsagePricing,
    schedules: HashMap<Key<'a>, Option<PriceSchedule>>,
}

impl<'a> CurrentPricer<'a> {
    pub(super) fn new(pricing: &'a UsagePricing) -> Self {
        Self {
            pricing,
            schedules: HashMap::new(),
        }
    }

    fn schedule(&mut self, key: Key<'a>) -> Option<&PriceSchedule> {
        let pricing = self.pricing;
        self.schedules
            .entry(key)
            .or_insert_with(|| pricing.pricing(key.0, key.1, key.2))
            .as_ref()
    }

    /// One request. A request whose provider reported no usage has no tokens to price and
    /// stays unknown (the totals count it in `unreported_requests`).
    pub(super) fn request(&mut self, row: &'a UsageRequestRow) -> CurrentCost {
        let record = &row.record;
        let mut cost = CurrentCost::default();
        if !record.usage_reported {
            return cost;
        }
        let usage = TokenUsage {
            input: record.input_tokens,
            output: record.output_tokens,
            cache_read: record.cache_read_tokens,
            cache_write: record.cache_write_tokens,
        };
        let speed = speed(
            record
                .service_tier
                .as_deref()
                .and_then(event_bus::ServiceTier::parse),
        );
        let key = (
            record.provider.as_str(),
            record.profile.as_deref(),
            record.model.as_str(),
        );
        let Some(schedule) = self.schedule(key) else {
            cost.unpriced_tokens = all_tokens(&usage);
            return cost;
        };
        match usage.request_cost(Some(schedule), speed) {
            Some(known) => {
                cost.cost_micro_usd = micro_usd(known);
                cost.priced_requests = 1;
                cost.partial_requests = u64::from(misses_a_price(
                    &usage,
                    schedule.rates_for(usage.input, speed),
                ));
            }
            None => cost.unpriced_tokens = all_tokens(&usage),
        }
        cost
    }

    /// The rolled-up requests of one day, model and role: an approximation.
    pub(super) fn daily(&mut self, row: &'a UsageDailyRow) -> CurrentCost {
        let mut cost = CurrentCost::default();
        let usage = TokenUsage {
            input: row.input_tokens,
            output: row.output_tokens,
            cache_read: row.cache_read_tokens,
            cache_write: row.cache_write_tokens,
        };
        if all_tokens(&usage) == 0 {
            return cost;
        }
        let key = (
            row.provider.as_str(),
            row.profile.as_deref(),
            row.model.as_str(),
        );
        let Some(schedule) = self.schedule(key) else {
            cost.unpriced_tokens = all_tokens(&usage);
            return cost;
        };
        let base = schedule.standard.base;
        match usage.estimated_cost(Some(base)) {
            Some(known) => {
                cost.cost_micro_usd = micro_usd(known);
                cost.approx_cost_micro_usd = cost.cost_micro_usd;
                cost.approx_requests = row.request_count;
                cost.priced_requests = row.request_count;
                cost.partial_requests = u64::from(misses_a_price(&usage, base)) * row.request_count;
            }
            None => cost.unpriced_tokens = all_tokens(&usage),
        }
        cost
    }
}

/// Every token kind the recorder's `unpriced_tokens` counts (input includes the cache).
fn all_tokens(usage: &TokenUsage) -> u64 {
    usage.input + usage.output + usage.cache_read + usage.cache_write
}

/// Whether some token kind that was used has no price, so the known cost is a lower bound.
fn misses_a_price(usage: &TokenUsage, rates: ModelPricing) -> bool {
    [
        (
            usage
                .input
                .saturating_sub(usage.cache_read)
                .saturating_sub(usage.cache_write),
            rates.input,
        ),
        (usage.output, rates.output),
        (usage.cache_read, rates.cache_read),
        (usage.cache_write, rates.cache_write),
    ]
    .into_iter()
    .any(|(count, price)| count > 0 && price.is_none())
}

#[cfg(test)]
mod tests;
