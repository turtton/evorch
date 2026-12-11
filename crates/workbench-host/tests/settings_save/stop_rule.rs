//! The stop rules of a provider (`stop_at_quota_used_percent`, `stop_below_balance_usd`) through
//! the production command path: written with the provider by the kinds that judge them, read back
//! from the snapshot, kept for a kind that does not, and never copied from or changed over a
//! layer other than the file itself.
use super::claude_api::{drop_in, edit};
use super::*;

const NEURALWATT: &str = "version = 3\n\
[providers.nw]\n\
type = 'neuralwatt'\n\
base_url = 'https://api.neuralwatt.example.invalid/v1'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
stop_at_quota_used_percent = 80\n\
models = ['m']\n\
default_model = 'm'\n";

fn codex_with(percent: Option<u8>) -> ProviderInput {
    let mut input = codex(None);
    if let ProviderInput::Codex {
        stop_at_quota_used_percent,
        ..
    } = &mut input
    {
        *stop_at_quota_used_percent = percent;
    }
    input
}

fn neuralwatt(percent: Option<u8>, usd: Option<u32>) -> ProviderInput {
    ProviderInput::OpenaiCompatible {
        name: "nw".into(),
        kind: OpenaiCompatibleKind::Neuralwatt,
        base_url: "https://api.neuralwatt.example.invalid/v1".into(),
        credential: CredentialRef::Env {
            var: "EVORCH_TEST_ABSENT_KEY".into(),
        },
        models: vec![model("m", true)],
        excluded_models: vec![],
        default_model: "m".into(),
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: percent,
        stop_below_balance_usd: usd,
        management_credential: None,
    }
}

fn rules_of(f: &Fixture, name: &str) -> (Option<u8>, Option<u32>) {
    let view = f
        .snapshot()
        .providers
        .into_iter()
        .find(|p| p.name == name)
        .unwrap();
    (view.stop_at_quota_used_percent, view.stop_below_balance_usd)
}

// Given: a Codex profile, a kind whose quota used can be judged
// When: a rule is saved, saved again unchanged, changed, refused out of range, and removed
// Then: the key is written and read back, the same value writes nothing, an out-of-range value is
//       refused writing nothing, and a changed rule waits for a reload like any other setting
#[tokio::test(flavor = "multi_thread")]
async fn a_quota_used_rule_is_written_read_back_and_removed() {
    let mut f = Fixture::new(QUOTA_FILE);
    let reload = f
        .finish(
            "reload-0",
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: op("reload-0"),
            }),
        )
        .await;
    assert_eq!(reload, OperationState::Ready);
    assert!(applied(&f));
    assert_eq!(rules_of(&f, "codex"), (None, None));

    assert_eq!(
        edit(&mut f, "set", "codex", codex_with(Some(90))).await,
        OperationState::Ready
    );
    assert!(
        f.file().contains("stop_at_quota_used_percent = 90"),
        "{}",
        f.file()
    );
    assert_eq!(rules_of(&f, "codex"), (Some(90), None));
    assert!(
        f.snapshot().pending_apply(),
        "the runs use the rule after a reload"
    );

    let written = f.file();
    let revision = f.snapshot().revision;
    assert_eq!(
        edit(&mut f, "same", "codex", codex_with(Some(90))).await,
        OperationState::Ready
    );
    assert_eq!(f.file(), written, "the same value writes nothing");
    assert_eq!(f.snapshot().revision, revision);

    for out_of_range in [0, 101] {
        let refused = f
            .run(edit_provider(
                "range",
                f.snapshot().revision,
                codex_with(Some(out_of_range)),
            ))
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::InvalidRequest);
        assert_eq!(f.file(), written);
    }

    assert_eq!(
        edit(&mut f, "change", "codex", codex_with(Some(95))).await,
        OperationState::Ready
    );
    assert_eq!(rules_of(&f, "codex"), (Some(95), None));
    assert_eq!(
        edit(&mut f, "remove", "codex", codex_with(None)).await,
        OperationState::Ready
    );
    assert!(
        !f.file().contains("stop_at_quota_used_percent"),
        "{}",
        f.file()
    );
    assert_eq!(rules_of(&f, "codex"), (None, None));
}

// Given: a Neuralwatt profile whose file already has a quota-used rule written by hand
// When: a balance rule is saved, a quota-used rule is sent, and the form saves again
// Then: only the balance key is written, the hand-written quota-used key stays (it is never
//       judged and never edited from the form), and a quota-used value is refused
#[tokio::test(flavor = "multi_thread")]
async fn neuralwatt_takes_a_balance_rule_only_and_keeps_a_hand_written_quota_rule() {
    let mut f = Fixture::new(NEURALWATT);
    assert_eq!(rules_of(&f, "nw"), (Some(80), None));

    assert_eq!(
        edit(&mut f, "balance", "nw", neuralwatt(None, Some(5))).await,
        OperationState::Ready
    );
    assert!(
        f.file().contains("stop_below_balance_usd = 5"),
        "{}",
        f.file()
    );
    assert!(f.file().contains("stop_at_quota_used_percent = 80"));
    assert_eq!(rules_of(&f, "nw"), (Some(80), Some(5)));

    let before = f.file();
    let refused = f
        .run(edit_provider(
            "percent",
            f.snapshot().revision,
            neuralwatt(Some(90), Some(5)),
        ))
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert_eq!(f.file(), before);

    assert_eq!(
        edit(&mut f, "zero", "nw", neuralwatt(None, Some(0))).await,
        OperationState::Ready
    );
    assert_eq!(rules_of(&f, "nw"), (Some(80), Some(0)));
    assert_eq!(
        edit(&mut f, "remove", "nw", neuralwatt(None, None)).await,
        OperationState::Ready
    );
    assert_eq!(rules_of(&f, "nw"), (Some(80), None));
}

// Given: an endpoint that reports no quota, with a rule written by hand
// When: it is saved from its form (which can hold no rule) and renamed
// Then: the hand-written keys stay, in place and under the new name
#[tokio::test(flavor = "multi_thread")]
async fn a_kind_that_cannot_judge_keeps_the_rules_written_by_hand() {
    let file = format!(
        "version = 3\n{PROVIDER}stop_at_quota_used_percent = 70\nstop_below_balance_usd = 3\n"
    );
    let mut f = Fixture::new(&file);
    assert_eq!(rules_of(&f, "local"), (Some(70), Some(3)));
    assert_eq!(
        edit(&mut f, "keep", "local", provider("local", "m")).await,
        OperationState::Ready
    );
    assert_eq!(rules_of(&f, "local"), (Some(70), Some(3)));
    assert_eq!(
        edit(&mut f, "rename", "local", provider("moved", "m")).await,
        OperationState::Ready
    );
    assert_eq!(rules_of(&f, "moved"), (Some(70), Some(3)));

    let refused = f
        .run(edit_provider(
            "balance",
            f.snapshot().revision,
            neuralwatt_as_endpoint(),
        ))
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
}

fn neuralwatt_as_endpoint() -> ProviderInput {
    let mut input = provider("moved", "m");
    if let ProviderInput::OpenaiCompatible {
        stop_below_balance_usd,
        ..
    } = &mut input
    {
        *stop_below_balance_usd = Some(5);
    }
    input
}

// Given: a quota-used rule a drop-in defines for the Codex profile
// When: the profile is saved with the rule the form shows (the effective one), then with another
//       value, then with none
// Then: the file never takes the drop-in's value, and a change or removal is refused naming the
//       key and the drop-in, writing nothing
#[tokio::test(flavor = "multi_thread")]
async fn a_rule_another_layer_defines_is_neither_copied_nor_changed() {
    let mut f = Fixture::new(QUOTA_FILE);
    drop_in(
        &mut f,
        "rules",
        "[providers.codex]\nstop_at_quota_used_percent = 90\n",
    )
    .await;
    assert_eq!(rules_of(&f, "codex"), (Some(90), None));

    assert_eq!(
        edit(&mut f, "keep", "codex", codex_with(Some(90))).await,
        OperationState::Ready
    );
    assert!(
        !f.file().contains("stop_at_quota_used_percent"),
        "{}",
        f.file()
    );
    assert_eq!(rules_of(&f, "codex"), (Some(90), None));

    for (id, percent) in [("change", Some(50)), ("remove", None)] {
        let before = f.file();
        let state = edit(&mut f, id, "codex", codex_with(percent)).await;
        assert!(
            matches!(state, OperationState::Failed { .. }),
            "{id}: {state:?}"
        );
        let message = f.message.clone().unwrap_or_default();
        assert!(
            message.contains("stop_at_quota_used_percent") && message.contains("rules.toml"),
            "{id}: {message}"
        );
        assert_eq!(f.file(), before, "{id}");
    }
    assert_eq!(rules_of(&f, "codex"), (Some(90), None));
}

const CLAUDE_SDK: &str = "version = 3\n\
[providers.claude]\n\
type = 'anthropic-subscription'\n\
credential = { type = 'keyring', service = 'evorch', account = 'claude' }\n\
stop_at_quota_used_percent = 70\n\
models = ['claude-sonnet-4-6']\n\
default_model = 'claude-sonnet-4-6'\n";

fn claude_with(percent: Option<u8>) -> ProviderInput {
    ProviderInput::Subscription {
        name: "claude".into(),
        kind: SubscriptionKind::AnthropicSubscription,
        account: "claude".into(),
        base_url: "https://api.anthropic.com".into(),
        models: vec![model("claude-sonnet-4-6", true)],
        excluded_models: vec![],
        default_model: "claude-sonnet-4-6".into(),
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: percent,
        stop_below_balance_usd: None,
    }
}

// Given: a Claude subscription on the default `agent-sdk` backend, which fetches no quota, and
//        one on the native backend, both with a rule written by hand
// When: a new quota-used value is saved, the same value or none is saved, and a new Claude
//       profile is added with a rule
// Then: the agent-sdk profile refuses a new value and keeps what the file has, the native
//       profile takes it, and a new profile (agent-sdk until it says otherwise) refuses a rule
#[tokio::test(flavor = "multi_thread")]
async fn a_quota_used_rule_is_refused_where_the_quota_is_not_fetched() {
    let mut f = Fixture::new(CLAUDE_SDK);
    assert!(!f.snapshot().providers[0].quota_supported);
    let before = f.file();
    for (id, percent) in [("sdk-95", Some(95)), ("sdk-1", Some(1))] {
        let state = edit(&mut f, id, "claude", claude_with(percent)).await;
        assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
        assert!(f.message.clone().unwrap_or_default().contains("agent-sdk"));
        assert_eq!(f.file(), before);
    }
    for (id, percent) in [("keep-70", Some(70)), ("keep-none", None)] {
        assert_eq!(
            edit(&mut f, id, "claude", claude_with(percent)).await,
            OperationState::Ready
        );
        assert_eq!(rules_of(&f, "claude"), (Some(70), None));
        assert!(f.file().contains("stop_at_quota_used_percent = 70"));
    }

    let before = f.file();
    let mut fresh = claude_with(Some(80));
    if let ProviderInput::Subscription { name, .. } = &mut fresh {
        *name = "fresh".into();
    }
    let state = f
        .finish("new", save_provider("new", f.snapshot().revision, fresh))
        .await;
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    assert_eq!(f.file(), before);

    let native = CLAUDE_SDK.replace(
        "stop_at_quota_used_percent = 70\n",
        "backend = { type = 'native' }\nstop_at_quota_used_percent = 70\n",
    );
    let mut f = Fixture::new(&native);
    assert!(f.snapshot().providers[0].quota_supported);
    assert_eq!(
        edit(&mut f, "native", "claude", claude_with(Some(95))).await,
        OperationState::Ready
    );
    assert_eq!(rules_of(&f, "claude"), (Some(95), None));
    assert!(f.file().contains("stop_at_quota_used_percent = 95"));
}

fn codex_named(name: &str, percent: Option<u8>) -> ProviderInput {
    let mut input = codex_with(percent);
    if let ProviderInput::Codex { name: n, .. } = &mut input {
        *n = name.into();
    }
    input
}

fn claude_named(name: &str, percent: Option<u8>) -> ProviderInput {
    let mut input = claude_with(percent);
    if let ProviderInput::Subscription { name: n, .. } = &mut input {
        *n = name.into();
    }
    input
}

// Given: a Custom endpoint, a Codex profile, and a native Claude profile with a rule
// When: the endpoint is saved as a Codex plan with a rule, the Codex profile (with and without a
//       rule) is saved as a Claude plan with a rule it did not have, and the native Claude profile
//       is renamed and saved again
// Then: the kind the save writes decides: the Codex plan takes the rule, the Claude plan made from
//       another kind starts on agent-sdk and refuses it (writing nothing), and the native Claude
//       profile keeps taking rules after a rename
#[tokio::test(flavor = "multi_thread")]
async fn the_kind_a_save_writes_decides_whether_a_quota_used_rule_is_taken() {
    let mut f = Fixture::new(&format!("version = 3\n{PROVIDER}"));
    assert_eq!(
        edit(&mut f, "to-codex", "local", codex_named("local", Some(80))).await,
        OperationState::Ready
    );
    assert_eq!(rules_of(&f, "local"), (Some(80), None));

    let mut f = Fixture::new(QUOTA_FILE);
    let before = f.file();
    let state = edit(
        &mut f,
        "from-codex",
        "codex",
        claude_named("codex", Some(95)),
    )
    .await;
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    assert!(f.message.clone().unwrap_or_default().contains("agent-sdk"));
    assert_eq!(f.file(), before);
    assert_eq!(
        edit(&mut f, "codex-rule", "codex", codex_with(Some(90))).await,
        OperationState::Ready
    );
    let before = f.file();
    let state = edit(
        &mut f,
        "from-ruled",
        "codex",
        claude_named("codex", Some(95)),
    )
    .await;
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    assert_eq!(f.file(), before);

    let native = CLAUDE_SDK.replace(
        "stop_at_quota_used_percent = 70\n",
        "backend = { type = 'native' }\nstop_at_quota_used_percent = 70\n",
    );
    let mut f = Fixture::new(&native);
    assert_eq!(
        edit(&mut f, "rename", "claude", claude_named("moved", Some(70))).await,
        OperationState::Ready
    );
    assert_eq!(rules_of(&f, "moved"), (Some(70), None));
    assert!(f.snapshot().providers[0].quota_supported);
    assert_eq!(
        edit(&mut f, "after", "moved", claude_named("moved", Some(85))).await,
        OperationState::Ready
    );
    assert_eq!(rules_of(&f, "moved"), (Some(85), None));
}

// Given: a Claude profile whose native backend only a drop-in defines
// When: it is renamed with a quota-used rule
// Then: the rename is refused as for any profile another layer defines, so a profile never moves
//       to a name where its backend (and so its quota) would silently change
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_never_leaves_a_drop_in_backend_behind() {
    let mut f = Fixture::new(&CLAUDE_SDK.replace("stop_at_quota_used_percent = 70\n", ""));
    drop_in(
        &mut f,
        "backend",
        "[providers.claude]\nbackend = { type = 'native' }\n",
    )
    .await;
    assert!(f.snapshot().providers[0].quota_supported);
    let before = f.file();
    let state = edit(&mut f, "rename", "claude", claude_named("moved", Some(70))).await;
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    assert_eq!(f.file(), before);
}
