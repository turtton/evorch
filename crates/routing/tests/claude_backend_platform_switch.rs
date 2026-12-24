//! The platform switch of ADR 0053: it is on for macOS on Apple silicon (step 6), so a profile
//! that chose the Agent SDK backend builds its client there as on Linux. Building it starts no
//! process and reads no credential.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use routing::ProviderProfile;
use routing::factory::{FactoryOptions, build_subscription_clients};

// Given: on macOS (Apple silicon), a subscription profile that explicitly chose the Agent SDK backend
// When: its clients are built
// Then: the build succeeds because the backend is offered on this platform
#[test]
fn an_explicit_sdk_backend_is_built_with_the_platform_switch_on() {
    let config: config::ProviderProfileConfig = toml::from_str(
        r#"
type = "anthropic-subscription"
backend = { type = "agent-sdk", offline_mock = { bundle = "/nix/store/x-bridge", address = "127.0.0.1:9", ca_file = "/ca.pem" } }
"#,
    )
    .unwrap();
    let profile = ProviderProfile::try_from(("sdk", &config)).unwrap();
    const { assert!(providers::provider::claude_agent_sdk::PLATFORM_ENABLED) };

    let built = build_subscription_clients(&profile, None, &FactoryOptions::default());

    assert!(
        built.is_ok(),
        "{:?}",
        built.err().map(|error| error.to_string())
    );
}
