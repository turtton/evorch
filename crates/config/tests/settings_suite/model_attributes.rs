//! 候補ごとの速度 (`speed`) と Daybreak (`daybreak`) の読み書きと静的な検査。

use config::{Config, ConfigError, DaybreakAccess, LoadOptions, ModelSpeed};

fn options(root: &std::path::Path) -> LoadOptions {
    LoadOptions {
        user_config_dir: Some(root.to_path_buf()),
        read_env: false,
        ..Default::default()
    }
}

fn load_strict(document: &str) -> Result<Config, ConfigError> {
    let tmp = tempfile::tempdir().expect("temp");
    std::fs::write(tmp.path().join("config.toml"), document).expect("config");
    Config::load_strict(&options(tmp.path()))
}

const PROVIDERS: &str = r#"
version = 3
[providers.codex]
type = "openai-codex"
api_protocol = "openai-codex-responses"
base_url = "https://chatgpt.com/backend-api/codex"
credential = { type = "keyring", service = "evorch", account = "codex" }
models = ["gpt-6-astra"]
default_model = "gpt-6-astra"

[providers.anthropic]
type = "anthropic"
api_protocol = "anthropic-messages"
base_url = "https://api.anthropic.com"
api_key_env = "ANTHROPIC_API_KEY"
models = ["claude-sonnet-4-5"]
default_model = "claude-sonnet-4-5"
"#;

fn with_routes(routes: &str) -> String {
    format!("{PROVIDERS}\n[routing.routes]\n{routes}\n")
}

fn invalid_field(result: Result<Config, ConfigError>) -> (String, String) {
    match result {
        Err(ConfigError::InvalidField { path, message }) => (path, message),
        other => panic!("expected InvalidField, got {other:?}"),
    }
}

// Given: 同じ profile・同じモデルを、属性だけ変えて並べた route
// When: 厳格に読み込む
// Then: 全候補が属性つきで読め、属性の無い候補は standard / off になる
#[test]
fn candidates_with_attributes_load_beside_the_plain_one() {
    let config = load_strict(&with_routes(
        r#"main = [
  { profile = "codex", model = "gpt-6-astra", speed = "fast" },
  { profile = "codex", model = "gpt-6-astra", daybreak = "blue" },
  { profile = "codex", model = "gpt-6-astra", speed = "ultrafast", daybreak = "red" },
  { profile = "codex", model = "gpt-6-astra" },
]"#,
    ))
    .expect("loads");

    let attributes: Vec<_> = config.routing.routes["main"]
        .iter()
        .map(|candidate| (candidate.speed, candidate.daybreak))
        .collect();
    assert_eq!(
        attributes,
        [
            (ModelSpeed::Fast, DaybreakAccess::Off),
            (ModelSpeed::Standard, DaybreakAccess::Blue),
            (ModelSpeed::Ultrafast, DaybreakAccess::Red),
            (ModelSpeed::Standard, DaybreakAccess::Off),
        ]
    );
}

// Given: 列挙に無い値や、大文字・別名の値
// When: 厳格に読み込む
// Then: 読み込み時に拒否される (任意の文字列を通さない)
#[test]
fn unknown_attribute_values_are_rejected() {
    for candidate in [
        r#"{ profile = "codex", speed = "turbo" }"#,
        r#"{ profile = "codex", speed = "Fast" }"#,
        r#"{ profile = "codex", daybreak = "green" }"#,
        r#"{ profile = "codex", daybreak = "daybreak_blue" }"#,
    ] {
        assert!(
            load_strict(&with_routes(&format!("main = [{candidate}]"))).is_err(),
            "{candidate} must be rejected"
        );
    }
}

// Given: 送信方式がその属性を運べない候補
// When: 厳格に読み込む
// Then: その候補の位置を指して理由つきで拒否される。standard / off は常に通る
#[test]
fn attributes_the_protocol_cannot_send_are_a_configuration_error() {
    for (candidate, expected) in [
        (
            r#"{ profile = "anthropic", speed = "fast" }"#,
            "cannot be sent over anthropic-messages",
        ),
        (
            r#"{ profile = "anthropic", daybreak = "blue" }"#,
            "Codex program",
        ),
    ] {
        let (path, message) =
            invalid_field(load_strict(&with_routes(&format!("main = [{candidate}]"))));
        assert_eq!(path, "routing.routes.main[0]");
        assert!(message.contains(expected), "{message}");
    }

    load_strict(&with_routes(
        r#"main = [{ profile = "anthropic", speed = "standard", daybreak = "off" }]"#,
    ))
    .expect("standard and off are no attribute");
}

// Given: 廃止した `+fast` 接尾辞つきのモデル ID
// When: 読み込む
// Then: 特別扱いせず、そのままの slug として扱う (移行は手動)
#[test]
fn a_leftover_fast_suffix_is_an_ordinary_model_id() {
    let config = load_strict(&with_routes(
        r#"main = [{ profile = "codex", model = "gpt-6-astra+fast" }]"#,
    ))
    .expect("loads");

    let candidate = &config.routing.routes["main"][0];
    assert_eq!(candidate.model.as_deref(), Some("gpt-6-astra+fast"));
    assert_eq!(candidate.speed, ModelSpeed::Standard);
}

// Given: a Custom (openai-compatible) route that uses Fast, with `supports_fast` off or on
// When: loaded strictly
// Then: it loads either way and the route keeps Fast; the switch reads back as written
#[test]
fn a_custom_fast_route_loads_whether_or_not_fast_is_enabled() {
    for (switch, expected) in [
        ("", false),
        ("supports_fast = false\n", false),
        ("supports_fast = true\n", true),
    ] {
        let document = format!(
            r#"
version = 3
[providers.local]
type = "openai-compatible"
base_url = "http://localhost:11434/v1"
api_key_env = "LOCAL_API_KEY"
models = ["m"]
default_model = "m"
{switch}
[routing.routes]
main = [{{ profile = "local", model = "m", speed = "fast" }}]
"#
        );
        let config = load_strict(&document).unwrap_or_else(|error| panic!("{switch:?}: {error}"));
        assert_eq!(
            config.providers["local"].supports_fast, expected,
            "{switch:?}"
        );
        assert_eq!(
            config.routing.routes["main"][0].speed,
            ModelSpeed::Fast,
            "{switch:?}"
        );
    }
}
