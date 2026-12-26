//! `supports_fast` of a Custom provider through the production command path: written with the
//! provider, read back from the snapshot, removed by turning it off, refused for any other kind,
//! and never copied from or changed over a layer other than the file itself.
use super::claude_api::{drop_in, edit};
use super::*;

fn custom(name: &str, supports_fast: bool) -> ProviderInput {
    let mut input = provider(name, "m");
    if let ProviderInput::OpenaiCompatible {
        supports_fast: flag,
        ..
    } = &mut input
    {
        *flag = supports_fast;
    }
    input
}

fn fast_of(f: &Fixture, name: &str) -> bool {
    f.snapshot()
        .providers
        .into_iter()
        .find(|p| p.name == name)
        .unwrap()
        .supports_fast
}

// Given: an applied Custom provider
// When: Fast is turned on, saved again unchanged, turned off, and a hand-written `false` is saved
//       unchanged
// Then: the key is written and read back, the same value writes nothing, off removes the key, a
//       hand-written `false` stays, and a save applies immediately like any other setting
#[tokio::test(flavor = "multi_thread")]
async fn supports_fast_is_written_read_back_and_removed() {
    let mut f = Fixture::new(&format!("version = 3\n{PROVIDER}"));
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
    assert!(!fast_of(&f, "local"));

    assert_eq!(
        edit(&mut f, "on", "local", custom("local", true)).await,
        OperationState::Ready
    );
    assert!(f.file().contains("supports_fast = true"), "{}", f.file());
    assert!(fast_of(&f, "local"));
    assert!(applied(&f));

    let written = f.file();
    let revision = f.snapshot().revision;
    assert_eq!(
        edit(&mut f, "same", "local", custom("local", true)).await,
        OperationState::Ready
    );
    assert_eq!(f.file(), written, "the same value writes nothing");
    assert_eq!(f.snapshot().revision, revision);

    assert_eq!(
        edit(&mut f, "off", "local", custom("local", false)).await,
        OperationState::Ready
    );
    assert!(!f.file().contains("supports_fast"), "{}", f.file());
    assert!(!fast_of(&f, "local"));
    assert!(applied(&f));

    let mut hand = Fixture::new(&format!("version = 3\n{PROVIDER}supports_fast = false\n"));
    assert_eq!(
        edit(&mut hand, "keep", "local", custom("local", false)).await,
        OperationState::Ready
    );
    assert!(
        hand.file().contains("supports_fast = false"),
        "{}",
        hand.file()
    );
}

// Given: a Custom provider and an input of another kind that turns Fast on
// When: it is saved
// Then: the command is refused as invalid and nothing is written
#[tokio::test(flavor = "multi_thread")]
async fn supports_fast_is_refused_for_another_kind() {
    let mut f = Fixture::new(&format!("version = 3\n{PROVIDER}"));
    let before = f.file();
    let mut input = custom("local", true);
    if let ProviderInput::OpenaiCompatible { kind, .. } = &mut input {
        *kind = OpenaiCompatibleKind::Neuralwatt;
    }
    let refused = f
        .run(edit_provider("kind", f.snapshot().revision, input))
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert_eq!(f.file(), before);
}

// Given: a `supports_fast = true` a drop-in defines for the Custom provider
// When: the provider is saved with the value the form shows (the effective one), then turned off,
//       then renamed
// Then: the file never takes the drop-in's value, and the change and the rename are refused naming
//       the key and the drop-in, writing nothing
#[tokio::test(flavor = "multi_thread")]
async fn a_fast_setting_another_layer_defines_is_neither_copied_nor_changed() {
    let mut f = Fixture::new(&format!("version = 3\n{PROVIDER}"));
    drop_in(&mut f, "fast", "[providers.local]\nsupports_fast = true\n").await;
    assert!(fast_of(&f, "local"));

    assert_eq!(
        edit(&mut f, "keep", "local", custom("local", true)).await,
        OperationState::Ready
    );
    assert!(!f.file().contains("supports_fast"), "{}", f.file());
    assert!(fast_of(&f, "local"));

    for (id, input) in [
        ("off", custom("local", false)),
        ("rename", custom("moved", true)),
    ] {
        let before = f.file();
        let state = edit(&mut f, id, "local", input).await;
        assert!(
            matches!(state, OperationState::Failed { .. }),
            "{id}: {state:?}"
        );
        let message = f.message.clone().unwrap_or_default();
        assert!(
            message.contains("supports_fast") && message.contains("fast.toml"),
            "{id}: {message}"
        );
        assert_eq!(f.file(), before, "{id}");
    }
    assert!(fast_of(&f, "local"));
}
