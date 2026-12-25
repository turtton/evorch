//! What the pinned Claude Code does with the host's generation settings.
//!
//! The SDK takes the output limit as `CLAUDE_CODE_MAX_OUTPUT_TOKENS` and silently
//! lowers a larger value to its own per-model upper limit; it takes an effort for
//! some models only. A setting it would change or drop is refused before anything is
//! sent, so the tables below describe the behaviour of one Claude Code build and are
//! tied to it: [`PINNED_CLAUDE_CODE`] must be the version in
//! `sidecars/claude-agent-sdk/pin.json` (a unit test fails when the pin moves). Every row
//! is checked against the real CLI: the limits by the ignored bridge test
//! `the_pinned_cli_lowers_a_larger_limit_to_the_upper_limit_the_host_assumes`
//! (`crates/providers/tests/claude_agent_sdk_bridge.rs`, which sends a limit past this
//! check), the efforts by the runtime E2E
//! `an_effort_is_allowed_exactly_where_the_cli_carries_it`. Raising the pin means
//! running both again and updating the rows.

/// The efforts the SDK's `effort` option takes. `none` (thinking off) has no option.
pub const SDK_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The Claude Code build these tables were measured with.
pub const PINNED_CLAUDE_CODE: &str = "2.1.355";

/// A level the pinned CLI reports a model as supporting but does not put on the wire as asked
/// (measured by the ignored bridge test, see `GATE.md`). The host refuses it, saying what the
/// CLI would do, instead of sending something other than what the user chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportedNotCarried {
    /// The model as the session is launched with it.
    pub model: &'static str,
    pub level: &'static str,
    /// The level the CLI sends instead; `None` when the effort does not reach the request.
    pub sent_as: Option<&'static str>,
}

/// The measured [`ReportedNotCarried`] pairs of [`PINNED_CLAUDE_CODE`]. Empty until measured.
pub const REPORTED_NOT_CARRIED: &[ReportedNotCarried] = &[];

/// The upper limit the CLI applies to a model it has no row for.
pub const ASSUMED_OUTPUT_UPPER: u64 = 128_000;

/// The tables below describe [`PINNED_CLAUDE_CODE`] only. A bundle that carries another
/// Claude Code would be held to limits and efforts measured on a different build, so it
/// is refused where the core opens it, before any session is started.
///
/// # Errors
/// `claude_code` is not the build the tables were measured with.
pub fn ensure_table_matches(claude_code: &str) -> Result<(), String> {
    if claude_code == PINNED_CLAUDE_CODE {
        return Ok(());
    }
    Err(format!(
        "the bundle carries Claude Code {claude_code}, but this core's output-limit and effort tables were measured on {PINNED_CLAUDE_CODE}; \
         use a bundle pinned to {PINNED_CLAUDE_CODE}, or re-run the CLI-limit and effort E2E and update limits.rs for the new pin"
    ))
}

/// Models whose upper limit is not [`ASSUMED_OUTPUT_UPPER`], by exact model ID.
pub const OUTPUT_UPPER_ROWS: &[(&str, u64)] = &[
    ("claude-opus-4", 32_000),
    ("claude-opus-4-5", 64_000),
    ("claude-opus-4-5-20251101", 64_000),
    ("claude-sonnet-4", 64_000),
    ("claude-sonnet-4-0", 64_000),
    ("claude-sonnet-4-20250514", 64_000),
    ("claude-sonnet-4-5", 64_000),
    ("claude-sonnet-4-5-20250929", 64_000),
    ("claude-haiku-4-5", 64_000),
    ("claude-haiku-4-5-20251001", 64_000),
    ("claude-3-7-sonnet", 64_000),
    ("claude-3-7-sonnet-20250219", 64_000),
    ("claude-3-5-haiku", 8_192),
    ("claude-3-5-haiku-20241022", 8_192),
    ("claude-3-5-sonnet", 8_192),
];

/// The most output tokens the pinned CLI sends for `model`; it lowers a larger
/// `CLAUDE_CODE_MAX_OUTPUT_TOKENS` to this.
pub fn output_upper(model: &str) -> u64 {
    OUTPUT_UPPER_ROWS
        .iter()
        .find_map(|(id, upper)| (*id == model).then_some(*upper))
        .unwrap_or(ASSUMED_OUTPUT_UPPER)
}

/// The models for which the pinned CLI puts the `effort` option into the request's
/// `output_config.effort` (exact IDs), and whose levels the model is known to take.
/// Every other model either ignores the option (the budgeted-thinking models) or is not
/// recognised and gets an effort it was not asked for (`claude-opus-4-0`,
/// `claude-opus-4-1` are served as another model), so it is not offered.
pub const EFFORT_MODELS: &[&str] = &[
    "claude-fable-5",
    "claude-fable-5-1",
    "claude-fable-5-2",
    "claude-mythos-5",
    "claude-mythos-5-1",
    "claude-mythos-5-2",
    "claude-mythos-preview",
    "claude-opus-4-5",
    "claude-opus-4-6",
    "claude-opus-4-7",
    "claude-opus-4-8",
    "claude-opus-5",
    "claude-opus-5-5",
    "claude-opus-5-6",
    "claude-sonnet-4-6",
    "claude-sonnet-5",
    "claude-sonnet-5-5",
    "claude-sonnet-5-6",
    "claude-haiku-5-5",
];

/// The levels of the models the shared Claude reasoning profile
/// (`provider::claude::effort_levels`, which the API-key transport also uses) has no row
/// for. The SDK backend takes them from here so that the API-key transport's wire
/// behaviour stays untouched: a model moves into the shared profile only together with
/// its API-key wire tests, and a unit test fails if a row exists in both places.
pub const SDK_ONLY_EFFORT_ROWS: &[(&str, &[&str])] = &[
    (
        "claude-opus-5-6",
        &["low", "medium", "high", "xhigh", "max"],
    ),
    (
        "claude-sonnet-5-6",
        &["low", "medium", "high", "xhigh", "max"],
    ),
];

/// The levels the subscription (SDK) backend can offer for `model`: the shared profile's
/// row when it has one (it includes `none`, which the SDK cannot express; see
/// [`effort_levels`]), else the SDK-only row. This is the list a settings screen shows.
pub fn subscription_effort_levels(model: &str) -> &'static [&'static str] {
    let shared = crate::provider::claude::effort_levels(model);
    if !shared.is_empty() {
        return shared;
    }
    SDK_ONLY_EFFORT_ROWS
        .iter()
        .find_map(|(id, levels)| (*id == model).then_some(*levels))
        .unwrap_or(&[])
}

/// The efforts that reach the request for `model`: those [`subscription_effort_levels`]
/// lists for it, which the SDK's `effort` option can express, on a model in
/// [`EFFORT_MODELS`]. `none` has no option in the SDK.
pub fn effort_levels(model: &str) -> Vec<&'static str> {
    if !EFFORT_MODELS.contains(&model) {
        return Vec::new();
    }
    subscription_effort_levels(model)
        .iter()
        .copied()
        .filter(|level| SDK_EFFORTS.contains(level))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tables_are_tied_to_the_pinned_claude_code() {
        let pin = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../sidecars/claude-agent-sdk/pin.json");
        let pin: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(pin).unwrap()).unwrap();
        assert_eq!(
            pin["sdk"]["claudeCodeVersion"], PINNED_CLAUDE_CODE,
            "the pin moved: re-run the CLI-limit and effort E2E and update limits.rs"
        );
    }

    #[test]
    fn a_cli_other_than_the_one_the_tables_describe_is_refused() {
        assert_eq!(ensure_table_matches(PINNED_CLAUDE_CODE), Ok(()));
        let refusal = ensure_table_matches("2.1.330").unwrap_err();
        assert!(refusal.contains("2.1.330") && refusal.contains(PINNED_CLAUDE_CODE));
    }

    #[test]
    fn a_model_without_a_row_gets_the_clis_assumed_limit() {
        assert_eq!(output_upper("claude-sonnet-4-6"), 128_000);
        assert_eq!(output_upper("claude-haiku-4-5"), 64_000);
        assert_eq!(output_upper("claude-opus-4"), 32_000);
        assert_eq!(output_upper("something-new"), ASSUMED_OUTPUT_UPPER);
    }

    #[test]
    fn every_effort_model_has_its_levels_from_exactly_one_table() {
        for model in EFFORT_MODELS {
            let shared = !crate::provider::claude::effort_levels(model).is_empty();
            let sdk_only = SDK_ONLY_EFFORT_ROWS.iter().any(|(id, _)| id == model);
            assert!(
                shared ^ sdk_only,
                "{model}: shared {shared}, sdk-only {sdk_only}"
            );
            assert!(!effort_levels(model).is_empty(), "{model}");
        }
        assert!(effort_levels("claude-haiku-4-5").is_empty());
        assert!(effort_levels("claude-opus-4-1").is_empty());
        assert_eq!(
            effort_levels("claude-sonnet-4-6"),
            ["low", "medium", "high", "max"]
        );
    }

    #[test]
    fn an_sdk_only_row_is_unknown_to_the_shared_profile() {
        for (model, levels) in SDK_ONLY_EFFORT_ROWS {
            assert!(
                crate::provider::claude::effort_levels(model).is_empty(),
                "{model} has a shared row: move it out of SDK_ONLY_EFFORT_ROWS with its API-key wire tests"
            );
            assert!(!levels.is_empty(), "{model}");
            assert!(
                levels.iter().all(|level| SDK_EFFORTS.contains(level)),
                "{model}"
            );
            assert!(EFFORT_MODELS.contains(model), "{model}");
            assert_eq!(subscription_effort_levels(model), *levels, "{model}");
            assert_eq!(effort_levels(model), *levels, "{model}");
        }
    }

    #[test]
    fn a_settings_screen_lists_the_shared_row_when_there_is_one() {
        assert_eq!(
            subscription_effort_levels("claude-opus-4-6"),
            crate::provider::claude::effort_levels("claude-opus-4-6")
        );
        assert!(subscription_effort_levels("claude-unknown-9").is_empty());
    }
}
