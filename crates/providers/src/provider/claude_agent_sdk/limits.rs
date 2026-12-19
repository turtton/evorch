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
pub const PINNED_CLAUDE_CODE: &str = "2.1.329";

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
/// `output_config.effort` (exact IDs). Every other model either ignores the option
/// (the budgeted-thinking models) or is not recognised and gets an effort it was not
/// asked for (`claude-opus-4-0`, `claude-opus-4-1`), so it is not offered.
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
    "claude-sonnet-4-6",
    "claude-sonnet-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
];

/// The efforts that reach the request for `model`: those the Claude reasoning profile
/// supports for it, which the SDK's `effort` option can express, on a model in
/// [`EFFORT_MODELS`]. `none` has no option in the SDK.
pub fn effort_levels(model: &str) -> Vec<&'static str> {
    if !EFFORT_MODELS.contains(&model) {
        return Vec::new();
    }
    crate::provider::claude::effort_levels(model)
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
    fn every_effort_model_is_one_the_native_transport_knows() {
        for model in EFFORT_MODELS {
            assert!(
                !crate::provider::claude::effort_levels(model).is_empty(),
                "{model}"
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
}
