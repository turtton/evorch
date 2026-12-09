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
