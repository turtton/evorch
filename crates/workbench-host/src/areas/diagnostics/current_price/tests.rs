//! Hand-computed prices: every expectation below is arithmetic on the per-million prices
//! of the fixture (see `pricing`), written out in the comment of its case.
use super::*;
use config::types::provider::{ModelPricing, PriceTier};
use config::{ModelEntryConfig, ProviderProfileConfig};
use storage::usage::{UsageRequestRecord, UsageStatus};
use workbench_protocol::namespaces::diagnostics::{UsageRange, UsageTotals};

/// Models of the `main` profile.
///
/// * `tiered`: $1 input, $10 output, $0.1 cache read, $2 cache write per million; a request
///   whose input exceeds 200 000 tokens pays $2 input and $20 output instead; fast requests
///   pay $3 input and $30 output.
/// * `input-only`: only an input price, $1 per million.
///
/// The `alt` profile prices `tiered` at $5 input and $50 output.
fn pricing() -> UsagePricing {
    let tiered = ModelEntryConfig {
        input_price: Some(1.0),
        output_price: Some(10.0),
        cache_read_price: Some(0.1),
        cache_write_price: Some(2.0),
        fast_price: Some(ModelPricing {
            input: Some(3.0),
            output: Some(30.0),
            ..ModelPricing::default()
        }),
        price_tiers: Some(vec![PriceTier {
            above_input_tokens: 200_000,
            input: Some(2.0),
            output: Some(20.0),
            cache_read: None,
            cache_write: None,
        }]),
        ..ModelEntryConfig::enabled("tiered")
    };
    let input_only = ModelEntryConfig {
        input_price: Some(1.0),
        ..ModelEntryConfig::enabled("input-only")
    };
    let alt = ModelEntryConfig {
        input_price: Some(5.0),
        output_price: Some(50.0),
        ..ModelEntryConfig::enabled("tiered")
    };
    let profile = |models| ProviderProfileConfig {
        models,
        ..ProviderProfileConfig::default()
    };
    UsagePricing::new(
        [
            ("main".to_owned(), profile(vec![tiered, input_only])),
            ("alt".to_owned(), profile(vec![alt])),
        ]
        .into(),
        None,
    )
}

#[derive(Clone)]
struct Tokens {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
}

fn tokens(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Tokens {
    Tokens {
        input,
        output,
        cache_read,
        cache_write,
    }
}

fn request(profile: Option<&str>, model: &str, tokens: Tokens) -> UsageRequestRow {
    UsageRequestRow {
        record: UsageRequestRecord {
            request_id: "request".into(),
            at_ns: 0,
            provider: "openai".into(),
            profile: profile.map(str::to_owned),
            model: model.into(),
            run_id: None,
            parent_run_id: None,
            role: None,
            purpose: None,
            status: UsageStatus::Ok,
            failure: None,
            finish_reason: None,
            input_tokens: tokens.input,
            output_tokens: tokens.output,
            cache_read_tokens: tokens.cache_read,
            cache_write_tokens: tokens.cache_write,
            reasoning_tokens: None,
            ttft_ms: None,
            generation: None,
            context_tokens: None,
            duration_ms: 0,
            cost_usd: None,
            service_tier: None,
            usage_reported: true,
        },
        day: "2026-01-02".into(),
        time: "12:00:00".into(),
        thread_id: None,
        project_id: None,
    }
}

fn price(pricing: &UsagePricing, row: &UsageRequestRow) -> CurrentCost {
    CurrentPricer::new(pricing).request(row)
}

fn cost(micro: u64) -> CurrentCost {
    CurrentCost {
        cost_micro_usd: micro,
        priced_requests: 1,
        ..CurrentCost::default()
    }
}

#[test]
fn a_request_pays_each_token_kind_at_its_own_price() {
    // 100 000 input of which 40 000 are cache reads and 10 000 cache writes: the 50 000
    // uncached input tokens cost 50 000 × $1 = $0.05, the 5 000 output tokens 5 000 × $10
    // = $0.05, the cache reads 40 000 × $0.1 = $0.004 and the writes 10 000 × $2 = $0.02.
    let row = request(
        Some("main"),
        "tiered",
        tokens(100_000, 5_000, 40_000, 10_000),
    );
    assert_eq!(price(&pricing(), &row), cost(124_000));
}

#[test]
fn the_tier_is_chosen_by_the_size_of_the_request_not_of_the_day() {
    let pricing = pricing();
    // At exactly 200 000 input tokens the tier does not apply yet: 200 000 × $1 = $0.20.
    let at = request(Some("main"), "tiered", tokens(200_000, 0, 0, 0));
    assert_eq!(price(&pricing, &at), cost(200_000));
    // One token more pays the tier's $2 for the whole request: 200 001 × $2 = $0.400002.
    let above = request(Some("main"), "tiered", tokens(200_001, 0, 0, 0));
    assert_eq!(price(&pricing, &above), cost(400_002));
}

#[test]
fn a_fast_request_pays_the_fast_prices_and_keeps_the_standard_ones_it_lacks() {
    // 1 000 000 input (above the tier), 100 000 of it cache reads, and 10 000 output. Fast
    // prices: 900 000 × $3 = $2.70 and 10 000 × $30 = $0.30; the fast set has no cache read
    // price, so the standard tier's $0.1 applies: 100 000 × $0.1 = $0.01. Total $3.01.
    let mut row = request(
        Some("main"),
        "tiered",
        tokens(1_000_000, 10_000, 100_000, 0),
    );
    row.record.service_tier = Some("priority".into());
    assert_eq!(price(&pricing(), &row), cost(3_010_000));
    // The same request at standard speed: 900 000 × $2 + 10 000 × $20 + 100 000 × $0.1.
    row.record.service_tier = None;
    assert_eq!(price(&pricing(), &row), cost(2_010_000));
}

#[test]
fn the_profile_selects_the_price() {
    let pricing = pricing();
    let usage = tokens(150_000, 100_000, 0, 0);
    // main: 150 000 × $1 + 100 000 × $10 = $0.15 + $1.00; alt: 150 000 × $5 + 100 000 × $50
    // = $0.75 + $5.00.
    assert_eq!(
        price(&pricing, &request(Some("main"), "tiered", usage.clone())),
        cost(1_150_000)
    );
    assert_eq!(
        price(&pricing, &request(Some("alt"), "tiered", usage.clone())),
        cost(5_750_000)
    );
    // No profile and a provider that is no profile either: nothing is known.
    let unknown = price(&pricing, &request(None, "tiered", usage));
    assert_eq!(unknown.cost_micro_usd, 0);
    assert_eq!(unknown.unpriced_tokens, 250_000);
}

#[test]
fn an_unknown_price_is_unknown_and_never_free() {
    // 1 000 + 100 + 400 + 0 tokens of a model that no profile lists.
    let row = request(Some("main"), "nothing", tokens(1_000, 100, 400, 0));
    assert_eq!(
        price(&pricing(), &row),
        CurrentCost {
            unpriced_tokens: 1_500,
            ..CurrentCost::default()
        }
    );
}

#[test]
fn a_model_priced_in_part_adds_the_known_part_and_is_a_lower_bound() {
    // Only the input is priced: 1 000 × $1 = $0.001; the 500 output tokens add nothing.
    let row = request(Some("main"), "input-only", tokens(1_000, 500, 0, 0));
    assert_eq!(
        price(&pricing(), &row),
        CurrentCost {
            cost_micro_usd: 1_000,
            priced_requests: 1,
            partial_requests: 1,
            ..CurrentCost::default()
        }
    );
    // Only output was produced, which has no price: nothing is known, not zero.
    let output = request(Some("main"), "input-only", tokens(0, 500, 0, 0));
    assert_eq!(
        price(&pricing(), &output),
        CurrentCost {
            unpriced_tokens: 500,
            ..CurrentCost::default()
        }
    );
}

#[test]
fn reported_zero_is_free_and_unreported_is_unknown() {
    let pricing = pricing();
    let zero = request(Some("main"), "tiered", tokens(0, 0, 0, 0));
    assert_eq!(price(&pricing, &zero), cost(0));
    let mut unreported = request(Some("main"), "tiered", tokens(0, 0, 0, 0));
    unreported.record.usage_reported = false;
    assert_eq!(price(&pricing, &unreported), CurrentCost::default());
    // A model without a price that reported zero tokens has nothing unpriced either.
    let nothing = request(Some("main"), "nothing", tokens(0, 0, 0, 0));
    assert_eq!(price(&pricing, &nothing), CurrentCost::default());
}

fn daily(model: &str, tokens: Tokens, request_count: u64) -> UsageDailyRow {
    UsageDailyRow {
        day: "2026-01-02".into(),
        provider: "openai".into(),
        profile: Some("main".into()),
        model: model.into(),
        request_count,
        input_tokens: tokens.input,
        output_tokens: tokens.output,
        cache_read_tokens: tokens.cache_read,
        cache_write_tokens: tokens.cache_write,
        ttft_sum_ms: 4_000,
        ttft_count: 8,
        ..UsageDailyRow::default()
    }
}

#[test]
fn a_rolled_up_day_is_priced_at_the_standard_base_prices_and_marked_approximate() {
    // 10 000 000 input (4 000 000 cache reads), 1 000 000 output from 40 requests. The day
    // is far above the 200 000 tier, but no single request is known to be, so the base
    // prices apply: 6 000 000 × $1 + 1 000 000 × $10 + 4 000 000 × $0.1 = $16.40.
    let row = daily("tiered", tokens(10_000_000, 1_000_000, 4_000_000, 0), 40);
    assert_eq!(
        CurrentPricer::new(&pricing()).daily(&row),
        CurrentCost {
            cost_micro_usd: 16_400_000,
            approx_cost_micro_usd: 16_400_000,
            approx_requests: 40,
            priced_requests: 40,
            ..CurrentCost::default()
        }
    );
    // The same tokens of an unknown model are unpriced, not approximated.
    let unknown = daily("nothing", tokens(10_000_000, 1_000_000, 4_000_000, 0), 40);
    assert_eq!(
        CurrentPricer::new(&pricing()).daily(&unknown),
        CurrentCost {
            unpriced_tokens: 11_000_000 + 4_000_000,
            ..CurrentCost::default()
        }
    );
    // A day whose requests all reported no usage has no tokens to price.
    let empty = daily("tiered", tokens(0, 0, 0, 0), 3);
    assert_eq!(
        CurrentPricer::new(&pricing()).daily(&empty),
        CurrentCost::default()
    );
}

#[test]
fn a_rolled_up_day_priced_in_part_counts_all_its_requests_as_partial() {
    // Input is priced, output is not: 2 000 000 × $1 = $2.00 for 5 requests.
    let row = daily("input-only", tokens(2_000_000, 100_000, 0, 0), 5);
    assert_eq!(
        CurrentPricer::new(&pricing()).daily(&row),
        CurrentCost {
            cost_micro_usd: 2_000_000,
            approx_cost_micro_usd: 2_000_000,
            approx_requests: 5,
            priced_requests: 5,
            partial_requests: 5,
            ..CurrentCost::default()
        }
    );
}

fn summary(
    requests: &[UsageRequestRow],
    rolled_up: &[UsageDailyRow],
    pricing: &UsagePricing,
) -> workbench_protocol::namespaces::diagnostics::UsageSummary {
    super::super::reduce(
        UsageRange::AllTime,
        "0000-01-01",
        "2026-01-03",
        requests,
        rolled_up,
        pricing,
        &super::super::usage_filter::Resolved::all(),
    )
}

#[test]
fn the_summary_adds_raw_and_rolled_up_requests_in_every_total() {
    let mut recorded = request(
        Some("main"),
        "tiered",
        tokens(100_000, 5_000, 40_000, 10_000),
    );
    recorded.record.cost_usd = Some(0.5);
    recorded.record.ttft_ms = Some(300);
    let mut later = request(Some("main"), "tiered", tokens(200_001, 0, 0, 0));
    later.day = "2026-01-03".into();
    later.record.ttft_ms = Some(500);
    let mut no_ttft = request(Some("main"), "nothing", tokens(1_000, 100, 400, 0));
    no_ttft.day = "2026-01-03".into();
    let rolled = daily("tiered", tokens(10_000_000, 1_000_000, 4_000_000, 0), 40);

    let summary = summary(
        &[recorded, later, no_ttft],
        std::slice::from_ref(&rolled),
        &pricing(),
    );

    let totals = &summary.totals;
    // Recorded keeps the ledger's own values; the first request recorded $0.50 whatever
    // today's price says ($0.124).
    assert_eq!(totals.recorded_cost_micro_usd, 500_000);
    // The first-token times add as sums and counts: 300 + 500 and 2 raw requests, plus the
    // day's 4 000 over 8.
    assert_eq!((totals.ttft_sum_ms, totals.ttft_count), (4_800, 10));
    // $0.124 + $0.400002 + $16.40 priced, 1 500 tokens unpriced, 40 requests approximate.
    assert_eq!(
        totals.current,
        Some(CurrentCost {
            cost_micro_usd: 124_000 + 400_002 + 16_400_000,
            approx_cost_micro_usd: 16_400_000,
            approx_requests: 40,
            priced_requests: 42,
            unpriced_tokens: 1_500,
            partial_requests: 0,
        })
    );
    let sum_of = |parts: Vec<&UsageTotals>| {
        parts
            .iter()
            .filter_map(|part| part.current.as_ref())
            .map(|current| current.cost_micro_usd)
            .sum::<u64>()
    };
    let by_day = sum_of(summary.days.iter().map(|day| &day.totals).collect());
    let by_model = sum_of(summary.models.iter().map(|model| &model.totals).collect());
    let total = totals.current.as_ref().unwrap().cost_micro_usd;
    assert_eq!((by_day, by_model), (total, total));
}

#[test]
fn another_price_changes_current_and_leaves_recorded_alone() {
    let mut row = request(Some("main"), "tiered", tokens(150_000, 100_000, 0, 0));
    row.record.cost_usd = Some(2.0);
    let before = summary(std::slice::from_ref(&row), &[], &pricing());
    // The same request under the `alt` profile: $0.75 + $5.00.
    row.record.profile = Some("alt".into());
    let after = summary(std::slice::from_ref(&row), &[], &pricing());
    assert_eq!(before.totals.recorded_cost_micro_usd, 2_000_000);
    assert_eq!(after.totals.recorded_cost_micro_usd, 2_000_000);
    assert_eq!(before.totals.current.unwrap().cost_micro_usd, 1_150_000);
    assert_eq!(after.totals.current.unwrap().cost_micro_usd, 5_750_000);
    // Without any price the cost is unknown while the recorded one stays.
    let none = summary(std::slice::from_ref(&row), &[], &UsagePricing::default());
    assert_eq!(none.totals.recorded_cost_micro_usd, 2_000_000);
    let none = none.totals.current.unwrap();
    assert_eq!((none.cost_micro_usd, none.unpriced_tokens), (0, 250_000));
}
