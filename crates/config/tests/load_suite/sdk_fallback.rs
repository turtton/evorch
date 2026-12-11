//! `sdk_fallback.structured_output` names the one profile that may answer an escalation review
//! when the SDK cannot: it is checked at load so that a review never meets a bad name at run time.

use config::{Config, ConfigError};

const SUBSCRIPTION: &str = "[providers.sub]\ntype = \"anthropic-subscription\"\n\
    [providers.sub.backend]\ntype = \"agent-sdk\"\n\
    [providers.sub.backend.offline_mock]\nbundle = \"/nix/store/x\"\n\
    address = \"127.0.0.1:1\"\nca_file = \"/tmp/ca.pem\"\n";

fn load(fallback: &str, other: &str) -> Result<Config, ConfigError> {
    Config::load_standalone_text(&format!("{SUBSCRIPTION}{fallback}{other}"))
}

const LOCAL: &str = "[providers.local]\ntype = \"openai-compatible\"\n\
    base_url = \"http://127.0.0.1:1\"\napi_key_env = \"K\"\n\
    default_model = \"m\"\nmodels = [\"m\"]\n";

// Given: a subscription profile that names a usable profile
// When: the configuration is loaded
// Then: it loads and keeps the name
#[test]
fn a_named_usable_profile_is_accepted() {
    let config = load(
        "[providers.sub.sdk_fallback]\nstructured_output = \"local\"\n",
        LOCAL,
    )
    .expect("loads");
    let named = config.providers["sub"]
        .sdk_fallback
        .as_ref()
        .and_then(|fallback| fallback.structured_output.as_deref());
    assert_eq!(named, Some("local"));
}

// Given: a name that is missing, is the profile itself, or is another subscription profile
// When: the configuration is loaded
// Then: it is refused, naming the setting
#[test]
fn a_name_that_cannot_answer_is_refused_at_load() {
    for (name, other) in [("nowhere", LOCAL), ("sub", LOCAL)] {
        let text = format!("[providers.sub.sdk_fallback]\nstructured_output = \"{name}\"\n");
        let error = load(&text, other).expect_err(name).to_string();
        assert!(error.contains("sdk_fallback.structured_output"), "{error}");
    }
    let second = "[providers.sub2]\ntype = \"anthropic-subscription\"\n\
        [providers.sub2.backend]\ntype = \"agent-sdk\"\n\
        [providers.sub2.backend.offline_mock]\nbundle = \"/nix/store/x\"\n\
        address = \"127.0.0.1:1\"\nca_file = \"/tmp/ca.pem\"\n";
    let error = load(
        "[providers.sub.sdk_fallback]\nstructured_output = \"sub2\"\n",
        second,
    )
    .expect_err("a subscription profile")
    .to_string();
    assert!(error.contains("sdk_fallback.structured_output"), "{error}");
}

// Given: sdk_fallback on a profile that is not an anthropic-subscription
// When: the configuration is loaded
// Then: it is refused
#[test]
fn only_a_subscription_profile_may_set_it() {
    let text = format!("{LOCAL}[providers.local.sdk_fallback]\nstructured_output = \"local2\"\n");
    assert!(Config::load_standalone_text(&text).is_err());
}
