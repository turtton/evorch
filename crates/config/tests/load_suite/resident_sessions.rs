//! The limit on resident SDK sessions is one value for the whole core (K18): the sessions are
//! counted over every profile, so the profile that starts one cannot choose its own limit.

use config::{Config, ConfigError, DEFAULT_MAX_RESIDENT_SESSIONS};

fn profile(name: &str, limit: Option<u32>) -> String {
    let limit = limit
        .map(|limit| format!("max_resident_sessions = {limit}\n"))
        .unwrap_or_default();
    format!(
        "[providers.{name}]\ntype = \"anthropic-subscription\"\n\
         [providers.{name}.backend]\ntype = \"agent-sdk\"\n{limit}\
         [providers.{name}.backend.offline_mock]\nbundle = \"/nix/store/x\"\n\
         address = \"127.0.0.1:1\"\nca_file = \"/tmp/ca.pem\"\n"
    )
}

fn load(profiles: &[(&str, Option<u32>)]) -> Result<Config, ConfigError> {
    let text: String = profiles
        .iter()
        .map(|(name, limit)| profile(name, *limit))
        .collect();
    Config::load_standalone_text(&text)
}

const LIVE: &str = "{ bundle = \"/nix/store/x\", store = \"/var/lib/evorch/claude\", \
                    expected_account = \"acct-0123456789abcdef0123456789abcdef\" }";
const MOCK: &str =
    "{ bundle = \"/nix/store/x\", address = \"127.0.0.1:1\", ca_file = \"/tmp/ca.pem\" }";

fn subscription(extra: &str) -> Result<Config, ConfigError> {
    Config::load_standalone_text(&format!(
        "[providers.claude]\ntype = \"anthropic-subscription\"\n{extra}\n"
    ))
}

// Given: a backend that carries only `max_resident_sessions`, alone and next to `sdk_live`
// When: the configuration is loaded
// Then: it loads with that limit and still takes the SDK; the launch material is none of its own
//       (the managed sign-in) or the profile's `sdk_live`, exactly as when `backend` is omitted
#[test]
fn a_backend_with_only_the_limit_takes_its_launch_from_the_default_path() {
    let alone = subscription("backend = { type = \"agent-sdk\", max_resident_sessions = 6 }")
        .expect("a limit-only backend is a valid configuration");
    assert_eq!(alone.resident_session_limit().unwrap(), 6);
    let profile = &alone.providers["claude"];
    assert_eq!(
        profile.new_run_backend(),
        Some(config::SubscriptionBackend::AgentSdk)
    );
    assert!(profile.sdk_setup().is_none());
    assert!(
        !profile.backend_is_explicit(),
        "a limit-only backend is not a backend choice"
    );

    let bare = subscription("backend = { type = \"agent-sdk\" }").unwrap();
    assert_eq!(
        bare.resident_session_limit().unwrap(),
        DEFAULT_MAX_RESIDENT_SESSIONS
    );

    let with_live = subscription(&format!(
        "sdk_live = {LIVE}\nbackend = {{ type = \"agent-sdk\", max_resident_sessions = 6 }}"
    ))
    .expect("sdk_live gives the launch of a backend that gives none");
    assert_eq!(with_live.resident_session_limit().unwrap(), 6);
    let profile = &with_live.providers["claude"];
    assert!(matches!(
        profile.sdk_setup(),
        Some(config::AgentSdkSetup::Live(_))
    ));
    assert!(!profile.backend_is_explicit());

    for choice in [
        "backend = { type = \"native\" }".to_owned(),
        format!("backend = {{ type = \"agent-sdk\", live = {LIVE} }}"),
        format!("backend = {{ type = \"agent-sdk\", offline_mock = {MOCK} }}"),
    ] {
        assert!(
            subscription(&choice).unwrap().providers["claude"].backend_is_explicit(),
            "{choice}"
        );
    }
}

// Given: the combinations the limit-only form must not loosen
// When: each is loaded
// Then: two launches, two sources for one launch and a non-positive limit are all still refused,
//       and a limit-only backend still cannot disagree with another profile's limit
#[test]
fn the_other_rules_of_the_sdk_backend_are_unchanged() {
    let refused = [
        (
            "both launches",
            format!("backend = {{ type = \"agent-sdk\", live = {LIVE}, offline_mock = {MOCK} }}"),
        ),
        (
            "sdk_live and a backend with live",
            format!("sdk_live = {LIVE}\nbackend = {{ type = \"agent-sdk\", live = {LIVE} }}"),
        ),
        (
            "sdk_live and a backend with offline_mock",
            format!(
                "sdk_live = {LIVE}\nbackend = {{ type = \"agent-sdk\", offline_mock = {MOCK} }}"
            ),
        ),
        (
            "a zero limit",
            "backend = { type = \"agent-sdk\", max_resident_sessions = 0 }".to_owned(),
        ),
    ];
    for (case, extra) in refused {
        assert!(subscription(&extra).is_err(), "{case}");
    }

    let text = "[providers.a]\ntype = \"anthropic-subscription\"\n\
                backend = { type = \"agent-sdk\", max_resident_sessions = 2 }\n\
                [providers.b]\ntype = \"anthropic-subscription\"\n\
                backend = { type = \"agent-sdk\", max_resident_sessions = 3 }\n";
    let error = Config::load_standalone_text(text).unwrap_err();
    let ConfigError::InvalidField { path, .. } = error else {
        panic!("a conflicting limit is an invalid field: {error:?}");
    };
    assert_eq!(path, "providers.b.backend.max_resident_sessions");
}

// Given: a `native` backend that carries a key it has no use for (#1837)
// When: the configuration is loaded
// Then: the key is refused at load and named in the error instead of being silently ignored,
//       while a bare `native` backend still loads
#[test]
fn a_native_backend_refuses_the_resident_session_limit() {
    for extra in [
        "backend = { type = \"native\", max_resident_sessions = 4 }",
        "backend = { type = \"native\", some_unknown_key = true }",
    ] {
        let error = subscription(extra).expect_err(extra).to_string();
        let key = if extra.contains("max_resident_sessions") {
            "max_resident_sessions"
        } else {
            "some_unknown_key"
        };
        assert!(
            error.contains(key),
            "the error should name `{key}` for {extra}: {error}"
        );
    }
    assert!(subscription("backend = { type = \"native\" }").is_ok());
}

// Given: agent-sdk profiles that name the limit, omit it, or disagree
// When: the configuration is loaded and its core-wide limit asked for
// Then: one named value (or equal values) is the limit of every profile, omitting it everywhere
//       gives the default, and different values are refused at load naming the profile
#[test]
fn the_limit_is_one_value_for_every_profile() {
    let alone = load(&[("a", None)]).unwrap();
    assert_eq!(
        alone.resident_session_limit().unwrap(),
        DEFAULT_MAX_RESIDENT_SESSIONS
    );

    let named = load(&[("a", Some(2)), ("b", None)]).unwrap();
    assert_eq!(named.resident_session_limit().unwrap(), 2);
    let named = load(&[("a", None), ("b", Some(2))]).unwrap();
    assert_eq!(named.resident_session_limit().unwrap(), 2);
    let agreed = load(&[("a", Some(3)), ("b", Some(3))]).unwrap();
    assert_eq!(agreed.resident_session_limit().unwrap(), 3);

    let error = load(&[("a", Some(2)), ("b", Some(3))]).unwrap_err();
    let ConfigError::InvalidField { path, message } = error else {
        panic!("a conflicting limit is an invalid field: {error:?}");
    };
    assert_eq!(path, "providers.b.backend.max_resident_sessions");
    assert!(message.contains("providers.a sets 2"), "{message}");
}
