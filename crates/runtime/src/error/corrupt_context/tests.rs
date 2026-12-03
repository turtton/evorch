use std::error::Error;

use super::*;
use crate::{RunId, RunRestoreFailure, RuntimeError};

fn json_error() -> serde_json::Error {
    serde_json::from_str::<u8>("\"MARKER_SAVED_BODY\"").unwrap_err()
}

fn run_id_error() -> ParseRunIdError {
    "not-a-run".parse::<RunId>().unwrap_err()
}

fn chain<'a>(error: &'a (dyn Error + 'static)) -> Vec<&'a (dyn Error + 'static)> {
    let mut links = Vec::new();
    let mut next = error.source();
    while let Some(link) = next {
        links.push(link);
        next = link.source();
    }
    links
}

#[test]
fn descriptor_decode_distinguishes_data_errors_and_preserves_the_serde_cause() {
    use serde_json::error::Category;
    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct DescriptorField {
        #[serde(rename = "scope")]
        _scope: String,
    }

    let decode = |json| serde_json::from_str::<DescriptorField>(json).unwrap_err();
    for (json, category) in [
        ("{}", Category::Data),
        (r#"{"scope":"project","extra":true}"#, Category::Data),
        (r#"{"scope":17}"#, Category::Data),
        (r#"{"scope":?}"#, Category::Syntax),
        (r#"{"scope":"#, Category::Eof),
    ] {
        let serde_error = decode(json);
        let detail = serde_error.to_string();
        assert_eq!(serde_error.classify(), category);
        let reason = RunRestoreFailure::from_descriptor_decode(serde_error);
        let cloned = reason.clone();
        assert_eq!(
            cloned,
            RunRestoreFailure::from_descriptor_decode(decode(json))
        );
        let source = chain(&cloned)
            .into_iter()
            .find_map(|cause| cause.downcast_ref::<serde_json::Error>())
            .unwrap();
        assert_eq!(source.classify(), category);
        let display = cloned.to_string();
        assert!(display.ends_with(&detail));
        if category == Category::Data {
            assert_eq!(cloned.kind().as_str(), "descriptor_format_mismatch");
            assert!(display.contains("保存形式の不一致"));
            assert!(!display.contains("破損"));
        } else {
            assert_eq!(cloned.kind().as_str(), "corrupt_descriptor_json");
            assert!(display.contains("破損"));
        }
    }
    assert_ne!(
        RunRestoreFailure::from_descriptor_decode(decode("{}")),
        RunRestoreFailure::from_descriptor_decode(decode("\n{}"))
    );
}

#[test]
fn display_is_the_detail_the_failure_has_always_shown() {
    let storage = StorageError::Io("disk gone".into());
    let tool = ToolError::Io {
        detail: "forced".into(),
    };
    let cases: Vec<(CorruptContextError, String)> = vec![
        (
            CorruptContextError::snapshot_bundle_read(StorageError::Io("disk gone".into())),
            storage.to_string(),
        ),
        (
            CorruptContextError::descriptor_json(json_error()),
            json_error().to_string(),
        ),
        (
            CorruptContextError::shell_handle_reservation(tool.clone()),
            tool.to_string(),
        ),
        (
            CorruptContextError::run_id(run_id_error()),
            run_id_error().to_string(),
        ),
        (
            CorruptContextError::saved_run_id(run_id_error()),
            "invalid run_id: not-a-run".into(),
        ),
        (
            CorruptContextError::run_identity(run_id_error()),
            "invalid run identity".into(),
        ),
        (
            CorruptContextError::parent_run_id(run_id_error()),
            "parent run ID".into(),
        ),
        (CorruptContextError::context_range(), "context range".into()),
        (
            CorruptContextError::tool_descriptions(),
            "invalid tool description snapshot".into(),
        ),
        (
            CorruptContextError::wait_loader_required(),
            "ToolsWaiting requires the dedicated recovery loader".into(),
        ),
        (
            CorruptContextError::resume_intent_secret(),
            "invalid resume intent".into(),
        ),
        (
            CorruptContextError::model_system("invalid frozen model preset System range"),
            "invalid frozen model preset System range".into(),
        ),
        (
            CorruptContextError::goal_rejected("objective is empty".into()),
            "objective is empty".into(),
        ),
        (
            CorruptContextError::question_inheritance("closed".into()),
            "question inheritance failed: closed".into(),
        ),
    ];
    for (error, expected) in cases {
        assert_eq!(error.to_string(), expected, "{:?}", error.kind());
    }
}

#[test]
fn the_template_of_every_wrapping_failure_is_unchanged() {
    let cause = CorruptContextError::context_range();
    let corrupt = RunRestoreFailure::CorruptContext(cause);
    let run = RuntimeError::RunRestoreFailed {
        run_id: "run-9".into(),
        reason: corrupt.clone(),
    };
    assert_eq!(
        corrupt.to_string(),
        "復元用コンテキストが破損しています: context range"
    );
    assert_eq!(
        run.to_string(),
        "実行 run-9 の復元に失敗しました: 復元用コンテキストが破損しています: context range"
    );
    let resume = RunRestoreFailure::ChatResumeRequired {
        cause: Box::new(corrupt),
    };
    assert_eq!(
        resume.to_string(),
        "the saved wait needs the lane chat's Resume (復元用コンテキストが破損しています: context range)"
    );
}

#[test]
fn the_lower_error_is_the_source_and_survives_a_clone() {
    let storage = StorageError::Io("disk gone".into());
    let tool = ToolError::Io {
        detail: "forced".into(),
    };
    let error = CorruptContextError::handoff_read(StorageError::Io("disk gone".into()));
    for error in [error.clone(), error] {
        let source = error.source().expect("the storage error is the source");
        assert_eq!(source.downcast_ref::<StorageError>(), Some(&storage));
    }
    let error = CorruptContextError::messages_json(json_error());
    assert!(
        error
            .clone()
            .source()
            .is_some_and(|source| source.is::<serde_json::Error>())
    );
    let error = CorruptContextError::shell_handle_reservation(tool.clone());
    assert_eq!(
        error.source().and_then(|s| s.downcast_ref::<ToolError>()),
        Some(&tool)
    );
    let error = CorruptContextError::parent_run_id(run_id_error());
    assert_eq!(
        error
            .source()
            .and_then(|s| s.downcast_ref::<ParseRunIdError>()),
        Some(&run_id_error())
    );
    // A violation has no lower error, and no invented one.
    assert!(CorruptContextError::goal_identity().source().is_none());
    assert!(
        CorruptContextError::thread_binding("refused".into())
            .source()
            .is_none()
    );
}

#[test]
fn the_chain_from_the_top_reaches_the_lower_error_through_a_chat_resume_wrapper() {
    let corrupt =
        RunRestoreFailure::CorruptContext(CorruptContextError::checkpoints_json(json_error()));
    let error = RuntimeError::RunRestoreFailed {
        run_id: "run-9".into(),
        reason: RunRestoreFailure::ChatResumeRequired {
            cause: Box::new(corrupt),
        },
    };
    for error in [error.clone(), error] {
        let links = chain(&error);
        // `#[source]` on a boxed field makes the box itself the next link: the inner
        // failure is reached as `Box<RunRestoreFailure>`, not as `RunRestoreFailure`.
        assert!(links[0].is::<RunRestoreFailure>(), "the wrapping failure");
        assert!(links[1].is::<Box<RunRestoreFailure>>(), "the boxed cause");
        assert!(links[2].is::<CorruptContextError>(), "the corrupt context");
        assert!(links[3].is::<serde_json::Error>(), "the JSON error");
        assert_eq!(links.len(), 4);
    }
}

#[test]
fn equality_follows_the_class_and_the_structured_cause() {
    let a = CorruptContextError::descriptor_json(json_error());
    assert_eq!(a, a.clone());
    assert_eq!(a, CorruptContextError::descriptor_json(json_error()));
    // The same lower error under another operation is another failure.
    assert_ne!(a, CorruptContextError::messages_json(json_error()));
    // A JSON error at another position differs.
    let other = serde_json::from_str::<u8>("\n\n[").unwrap_err();
    assert_ne!(a, CorruptContextError::descriptor_json(other));
    assert_ne!(
        CorruptContextError::handoff_read(StorageError::Io("a".into())),
        CorruptContextError::handoff_read(StorageError::Io("b".into()))
    );
    assert_ne!(
        CorruptContextError::resume_intent_inspect(),
        CorruptContextError::resume_intent_secret()
    );
}

#[test]
fn every_kind_has_its_own_fixed_log_name() {
    use CorruptContextKind as K;
    let kinds = [
        K::HandoffRead,
        K::HandoffWrite,
        K::SnapshotBundleRead,
        K::TerminalRecordRead,
        K::ParentRead,
        K::LedgerRead,
        K::DescriptorJson,
        K::DescriptorEncode,
        K::MessagesJson,
        K::MessagesEncode,
        K::CheckpointsJson,
        K::CheckpointsEncode,
        K::HostInputsEncode,
        K::ProvenanceWrite,
        K::ContextRange,
        K::ModelSystem,
        K::ToolDescriptions,
        K::ResponsesReplay,
        K::WaitLoaderRequired,
        K::WaitContract,
        K::ForkBoundary,
        K::RunId,
        K::ShellHistoryJson,
        K::ShellHandleReservation,
        K::ResumeIntentInspect,
        K::ResumeIntentValidation,
        K::ResumeIntentPayload,
        K::ResumeIntentSecret,
        K::GoalIdentity,
        K::DescriptorIdentity,
        K::ThreadBinding,
        K::WaitCategory,
        K::SnapshotRevision,
        K::GoalRejected,
        K::QuestionInheritance,
    ];
    let names: std::collections::HashSet<_> = kinds.iter().map(|kind| kind.as_str()).collect();
    assert_eq!(names.len(), kinds.len(), "two kinds share a log name");
    assert!(names.iter().all(|name| name.starts_with("corrupt_")));
    assert_eq!(
        RunRestoreFailure::CorruptContext(CorruptContextError::context_range())
            .kind()
            .as_str(),
        "corrupt_context_range"
    );
    assert_eq!(
        RunRestoreFailure::MissingContext.kind().as_str(),
        "missing_context"
    );
}
