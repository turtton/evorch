use serde_json::{Value, json};

use super::*;
use crate::provider::claude::CapabilityMap;

fn caps(levels: &[&str], thinking: &[&str]) -> ModelCapabilities {
    let effort: serde_json::Map<String, Value> = levels
        .iter()
        .filter(|level| **level != "none")
        .map(|level| ((*level).to_owned(), json!({"supported": true})))
        .collect();
    let types: serde_json::Map<String, Value> = thinking
        .iter()
        .map(|kind| ((*kind).to_owned(), json!({"supported": true})))
        .collect();
    let mut map = CapabilityMap::default();
    map.insert(
        "m",
        None,
        &json!({"capabilities": {"effort": effort, "thinking": {"types": types}}}),
    );
    map.lookup("m").unwrap()
}

const ADAPTIVE: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];

fn adaptive() -> ModelCapabilities {
    caps(&ADAPTIVE, &["adaptive", "disabled"])
}

fn manual() -> ModelCapabilities {
    caps(&["low", "medium", "high"], &["enabled", "disabled"])
}

fn input<'a>(
    effort: Option<&'a str>,
    capabilities: Result<ModelCapabilities, String>,
    pin: &'a PinState,
) -> ApiKeyInput<'a> {
    ApiKeyInput {
        profile: "claude",
        model: "claude-sonnet-4-6",
        max_tokens: 8192,
        effort,
        temperature: None,
        capabilities,
        pin,
    }
}

fn resolve(
    effort: Option<&str>,
    capabilities: Result<ModelCapabilities, String>,
) -> Result<ApiKeyResolution, ApiKeyRefusal> {
    resolve_api_key(&input(effort, capabilities, &PinState::Absent))
}

fn refused(result: Result<ApiKeyResolution, ApiKeyRefusal>) -> String {
    let text = result.expect_err("a refusal was expected").text;
    assert!(
        text.chars().count() <= 440,
        "{} chars: {text}",
        text.chars().count()
    );
    text
}

// Given: an adaptive model
// When: each of its efforts is asked for
// Then: the controls are the adaptive thinking with the effort, and no context management
#[test]
fn an_adaptive_model_gets_adaptive_thinking_with_the_effort() {
    for effort in ["low", "medium", "high", "xhigh", "max"] {
        let resolved = resolve(Some(effort), Ok(adaptive())).unwrap();
        assert_eq!(
            resolved.controls,
            ClaudeReasoningControls {
                thinking: Some(json!({"type": "adaptive", "display": "summarized"})),
                output_config: Some(json!({"effort": effort})),
                context_management: None,
            }
        );
        assert!(resolved.default_temperature);
    }
}

// Given: a model with manual thinking and effort levels
// When: an effort is asked for with enough, little and too little room
// Then: the budget is the effort's, cut to leave room; at most 1024 tokens is refused
#[test]
fn a_manual_model_gets_a_budget_that_fits() {
    let resolved = resolve(Some("medium"), Ok(manual())).unwrap();
    assert_eq!(
        resolved.controls.thinking,
        Some(json!({"type": "enabled", "budget_tokens": 4096}))
    );
    assert_eq!(
        resolved.controls.output_config,
        Some(json!({"effort": "medium"}))
    );
    let mut tight = input(Some("high"), Ok(manual()), &PinState::Absent);
    tight.max_tokens = 2000;
    assert_eq!(
        resolve_api_key(&tight).unwrap().controls.thinking,
        Some(json!({"type": "enabled", "budget_tokens": 1999}))
    );
    tight.max_tokens = 1024;
    let text = refused(resolve_api_key(&tight));
    assert!(
        text.starts_with(
            "effort \"high\" needs max_tokens above 1024 on claude-sonnet-4-6 (now 1024)."
        ),
        "{text}"
    );
    assert!(text.contains("raise max_tokens above 1024"), "{text}");
}

// Given: efforts the model does not support, and a manual model asked for xhigh or max
// When: they are asked for
// Then: each is refused naming the supported levels; nothing is dropped silently
#[test]
fn an_unsupported_effort_is_refused_with_the_supported_levels() {
    let text = refused(resolve(
        Some("xhigh"),
        Ok(caps(&["low", "high"], &["adaptive"])),
    ));
    assert!(
        text.contains("is not supported by claude-sonnet-4-6 (Models API supports: low|high)."),
        "{text}"
    );
    for effort in ["xhigh", "max", "minimal", "custom"] {
        let text = refused(resolve(Some(effort), Ok(manual())));
        assert!(
            text.contains("Models API supports: none|low|medium|high)"),
            "{text}"
        );
    }
    let always = caps(&["low"], &["adaptive"]);
    let text = refused(resolve(Some("none"), Ok(always)));
    assert!(text.contains("Models API supports: low)"), "{text}");
}

// Given: a model that supports nothing, and one that supports only `none`
// When: an unsupported effort is asked for
// Then: an empty set is shown as `[]` and a set with only `none` as `none`
#[test]
fn an_empty_set_is_not_shown_as_none() {
    let nothing = refused(resolve(Some("low"), Ok(caps(&[], &["adaptive"]))));
    assert!(nothing.contains("(Models API supports: [])."), "{nothing}");
    let only_none = refused(resolve(Some("low"), Ok(caps(&[], &["disabled"]))));
    assert!(
        only_none.contains("(Models API supports: none)."),
        "{only_none}"
    );
    assert_ne!(nothing, only_none);
}

// Given: a model that can disable thinking
// When: `none` is asked for, with a temperature
// Then: thinking is disabled, no output config is sent and any temperature is allowed
#[test]
fn none_disables_thinking_and_keeps_the_temperature() {
    let mut request = input(Some("none"), Ok(adaptive()), &PinState::Absent);
    request.temperature = Some(0.2);
    let resolved = resolve_api_key(&request).unwrap();
    assert_eq!(
        resolved.controls.thinking,
        Some(json!({"type": "disabled"}))
    );
    assert_eq!(resolved.controls.output_config, None);
    assert!(!resolved.default_temperature);
}

// Given: models with and without data, an unspecified effort
// When: it is resolved
// Then: nothing is sent; a model that always thinks needs the default temperature, and a model
//       nothing is known of is sent as given and never pinned
#[test]
fn an_unspecified_effort_sends_no_controls() {
    let resolved = resolve(None, Ok(adaptive())).unwrap();
    assert_eq!(resolved.controls, ClaudeReasoningControls::default());
    assert!(!resolved.default_temperature && resolved.pin.is_some());
    let always = caps(&["low", "high"], &["adaptive"]);
    let mut request = input(None, Ok(always), &PinState::Absent);
    assert!(resolve_api_key(&request).unwrap().default_temperature);
    request.temperature = Some(0.2);
    assert_eq!(refused(resolve_api_key(&request)), DEFAULT_TEMPERATURE_ONLY);
    request.temperature = Some(1.0);
    assert!(resolve_api_key(&request).is_ok());
    let mut unknown = input(
        None,
        Err("/v1/models did not list it".into()),
        &PinState::Absent,
    );
    unknown.temperature = Some(0.2);
    let resolved = resolve_api_key(&unknown).unwrap();
    assert_eq!((resolved.default_temperature, resolved.pin), (false, None));
}

// Given: an effort that sends adaptive or enabled thinking, and the always-thinking case
// When: a temperature other than the default is requested
// Then: it is refused, except with thinking disabled
#[test]
fn a_temperature_is_refused_where_thinking_is_on() {
    for capabilities in [adaptive(), manual()] {
        let mut request = input(Some("high"), Ok(capabilities), &PinState::Absent);
        request.temperature = Some(0.2);
        assert_eq!(refused(resolve_api_key(&request)), DEFAULT_TEMPERATURE_ONLY);
        request.temperature = Some(1.0);
        assert!(resolve_api_key(&request).unwrap().default_temperature);
    }
}

// Given: an explicit effort and no data for the model, for each way data can be missing
// When: it is resolved
// Then: it is refused naming the source of the gap
#[test]
fn an_explicit_effort_without_data_is_refused_naming_the_source() {
    for source in [
        "/v1/models did not list it",
        "listed without capabilities",
        "listed without effort data",
        "listed without thinking data",
        "/v1/models: HTTP 503",
        "/v1/models: timeout",
        "/v1/models: rate limited",
        "/v1/models: network error",
        "/v1/models: invalid response",
    ] {
        let text = refused(resolve(Some("high"), Err(source.into())));
        assert!(
            text.contains(&format!(
                "no capability data for claude-sonnet-4-6 ({source}; levels unknown)."
            )),
            "{text}"
        );
    }
}

fn pinned_adaptive() -> PinState {
    let resolved = resolve(Some("high"), Ok(adaptive())).unwrap();
    PinState::Pinned(resolved.pin.unwrap())
}

// Given: a run pinned on an adaptive high
// When: the model is described differently, the key changes, or the room shrinks
// Then: the pinned controls are sent unchanged while they are supported; a key change derives
//       again; a pin the model no longer supports is refused and never changed
#[test]
fn a_pin_is_reused_refused_or_replaced_by_a_new_key() {
    let pin = pinned_adaptive();
    let same = resolve_api_key(&input(
        Some("high"),
        Ok(caps(&["high"], &["adaptive"])),
        &pin,
    ))
    .unwrap();
    assert_eq!(
        same.controls.thinking,
        Some(json!({"type": "adaptive", "display": "summarized"}))
    );
    let lost = refused(resolve_api_key(&input(Some("high"), Ok(manual()), &pin)));
    assert!(lost.contains("effort \"high\" pinned as adaptive is no longer supported by claude-sonnet-4-6 (others: none|low|medium)."), "{lost}");
    let dropped = refused(resolve_api_key(&input(
        Some("high"),
        Ok(caps(&["high"], &["enabled"])),
        &pin,
    )));
    assert!(
        dropped.contains("pinned as adaptive is no longer supported"),
        "{dropped}"
    );
    assert!(dropped.contains("(others: [])."), "{dropped}");
    let unknown = refused(resolve_api_key(&input(
        Some("high"),
        Err("/v1/models: timeout".into()),
        &pin,
    )));
    assert!(unknown.contains("no capability data"), "{unknown}");
    // Another effort is a new key: derived again, from the model as it is described now.
    let derived = resolve_api_key(&input(Some("medium"), Ok(manual()), &pin)).unwrap();
    assert_eq!(
        derived.controls.thinking,
        Some(json!({"type": "enabled", "budget_tokens": 4096}))
    );
    // The pin keeps its own default temperature.
    let mut request = input(Some("high"), Ok(adaptive()), &pin);
    request.temperature = Some(0.5);
    assert_eq!(refused(resolve_api_key(&request)), DEFAULT_TEMPERATURE_ONLY);
}

// Given: a run pinned on an enabled budget
// When: the output limit falls to the budget or below
// Then: the request is refused with the room to raise, and the budget is never cut
#[test]
fn a_pinned_budget_that_no_longer_fits_is_refused_not_cut() {
    let mut roomy = input(Some("high"), Ok(manual()), &PinState::Absent);
    roomy.max_tokens = 32_768;
    let pin = PinState::Pinned(resolve_api_key(&roomy).unwrap().pin.unwrap());
    let mut request = input(Some("high"), Ok(manual()), &pin);
    request.max_tokens = 8192;
    let text = refused(resolve_api_key(&request));
    assert!(text.contains("effort \"high\" pinned with budget 16384 does not fit max_tokens 8192 on claude-sonnet-4-6."), "{text}");
    assert!(text.contains("raise max_tokens above 16384"), "{text}");
    request.max_tokens = 16385;
    assert_eq!(
        resolve_api_key(&request).unwrap().controls.thinking,
        Some(json!({"type": "enabled", "budget_tokens": 16384}))
    );
}

// Given: a saved record that cannot be read, a blocked key and a pin on another key
// When: an explicit effort and an unspecified one are resolved
// Then: the explicit effort is refused (the unreadable record is blocked once, then fixed text);
//       an unspecified effort or another key is derived
#[test]
fn an_unreadable_record_refuses_only_an_explicit_effort() {
    let unreadable = PinState::Unreadable {
        raw: json!({"v": 99}),
        why: "unknown version 99".into(),
    };
    let first = resolve_api_key(&input(Some("high"), Ok(adaptive()), &unreadable)).unwrap_err();
    assert!(first.text.contains("saved run settings unreadable (unknown version 99); supported: none|low|medium|high|xhigh|max."), "{}", first.text);
    let key = first.block.expect("the key is blocked");
    assert_eq!(key.effort.as_deref(), Some("high"));
    let blocked = PinState::Blocked(key);
    let again = resolve_api_key(&input(Some("high"), Ok(adaptive()), &blocked)).unwrap_err();
    assert!(
        again
            .text
            .contains("(previously refused: settings unreadable); supported:"),
        "{}",
        again.text
    );
    assert_eq!(again.block, None);
    assert!(resolve_api_key(&input(Some("low"), Ok(adaptive()), &blocked)).is_ok());
    assert!(resolve_api_key(&input(None, Ok(adaptive()), &unreadable)).is_ok());
    let other = PinState::Pinned(ReasoningPin {
        effort: Some("low".into()),
        ..pinned_pin()
    });
    assert!(resolve_api_key(&input(Some("high"), Ok(adaptive()), &other)).is_ok());
}

fn pinned_pin() -> ReasoningPin {
    match pinned_adaptive() {
        PinState::Pinned(pin) => pin,
        _ => unreachable!(),
    }
}

// Given: the longest values each refusal can carry
// When: every refusal is rendered
// Then: each is 440 characters or fewer and names how to continue, final Reviewer and own-model
//       child included
#[test]
fn every_refusal_fits_and_says_how_to_continue() {
    let long_model = "m".repeat(60);
    let long_effort = "e".repeat(30);
    let source = "s".repeat(80);
    let mut texts = Vec::new();
    let mut request = input(
        Some(&long_effort),
        Ok(caps(&ADAPTIVE, &["adaptive", "disabled"])),
        &PinState::Absent,
    );
    request.model = &long_model;
    request.max_tokens = 99_999_999_999;
    texts.push(resolve_api_key(&request).unwrap_err().text);
    request.capabilities = Err(source.clone());
    texts.push(resolve_api_key(&request).unwrap_err().text);
    let mut tight = input(Some("high"), Ok(manual()), &PinState::Absent);
    tight.model = &long_model;
    tight.max_tokens = 99_999_999_999;
    let pin = PinState::Pinned(ReasoningPin {
        model: long_model.clone(),
        ..resolve_api_key(&{
            let mut roomy = input(Some("high"), Ok(manual()), &PinState::Absent);
            roomy.model = &long_model;
            roomy
        })
        .unwrap()
        .pin
        .unwrap()
    });
    tight.pin = &pin;
    texts.push(
        resolve_api_key(&{
            let mut small = input(Some("high"), Ok(manual()), &pin);
            small.model = &long_model;
            small.max_tokens = 2000;
            small
        })
        .unwrap_err()
        .text,
    );
    let blocked = PinState::Unreadable {
        raw: Value::Null,
        why: "w".repeat(80),
    };
    let mut unreadable = input(
        Some(&long_effort),
        Ok(caps(&ADAPTIVE, &["adaptive"])),
        &blocked,
    );
    unreadable.model = &long_model;
    texts.push(resolve_api_key(&unreadable).unwrap_err().text);
    let mut thin = input(Some("high"), Ok(manual()), &PinState::Absent);
    thin.model = &long_model;
    thin.max_tokens = 1000;
    texts.push(resolve_api_key(&thin).unwrap_err().text);
    for text in &texts {
        assert!(
            text.chars().count() <= 440,
            "{} chars: {text}",
            text.chars().count()
        );
        assert!(
            text.contains(
                "final reviewer - Worker's review_models, reload, re-delegate, same review_of"
            ),
            "{text}"
        );
        assert!(
            text.contains("own-model child - re-delegate with a supported effort."),
            "{text}"
        );
        assert!(!text.contains("sk-"), "{text}");
    }
}
