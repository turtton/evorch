use super::*;
use crate::{
    events::UiEvent,
    limits::DEFAULT_FRAME_BYTES,
    namespaces::settings::{
        MAX_MESSAGE_BYTES, MAX_OPERATIONS, SettingsEvent, SettingsOperationKind,
        SettingsOperationView, SettingsReply, SettingsRevision,
    },
    operation::{OperationState, OperationView},
    wire::Revision,
};

/// The heaviest provider save operation a core keeps.
fn operation() -> SettingsOperationView {
    SettingsOperationView {
        operation: OperationView {
            operation_id: OperationId::new("o".repeat(128)).unwrap(),
            state: OperationState::Ready,
            revision: Revision(u64::MAX),
            result: None,
        },
        kind: SettingsOperationKind::SaveProvider,
        revision: Some(SettingsRevision::from_bytes(&[0xff; 32])),
        message: Some("\"".repeat(MAX_MESSAGE_BYTES)),
        route_append: Some(RouteAppendSummary {
            added: u32::MAX,
            skipped: u32::MAX,
            catalog_unavailable: false,
        }),
    }
}

fn report() -> RouteAppendReport {
    RouteAppendReport {
        operation_id: OperationId::new("op").unwrap(),
        catalog_fetched_at: None,
        added: vec![],
        skipped: vec![],
        omitted_added: 0,
        omitted_skipped: 0,
    }
}

#[test]
fn the_retained_operations_with_their_counts_fit_a_frame() {
    let operations = vec![operation(); MAX_OPERATIONS];
    let listed = serde_json::to_vec(&SettingsReply::Operations { operations }).unwrap();
    let completed = serde_json::to_vec(&UiEvent::Settings(
        SettingsEvent::SettingsOperationCompleted {
            operation: operation(),
        },
    ))
    .unwrap();

    assert!(
        listed.len() < DEFAULT_FRAME_BYTES as usize,
        "{}",
        listed.len()
    );
    assert!(completed.len() < DEFAULT_FRAME_BYTES as usize);
    assert!(MAX_ROUTE_APPEND_REPORT_BYTES < DEFAULT_FRAME_BYTES as usize);
}

#[test]
fn a_report_over_its_counts_or_lengths_is_refused() {
    let added = RouteAppended {
        scope: ReportScope::Default,
        route: Some("fast".into()),
        provider: None,
        model: None,
    };
    let skipped = RouteAppendSkipped {
        scope: ReportScope::Default,
        route: None,
        provider: None,
        models: vec![],
        models_withheld: 0,
        reason: RouteEditSkipReason::SizeLimit,
        file: None,
    };
    let too_many = RouteAppendReport {
        added: vec![added.clone(); MAX_ROUTE_APPEND_ROWS + 1],
        ..report()
    };
    let too_long = RouteAppendReport {
        added: vec![RouteAppended {
            route: Some("r".repeat(MAX_NAME_BYTES + 1)),
            ..added
        }],
        ..report()
    };
    let too_many_models = RouteAppendReport {
        skipped: vec![RouteAppendSkipped {
            models: vec!["m".into(); MAX_ROUTE_APPEND_MODELS + 1],
            ..skipped.clone()
        }],
        ..report()
    };
    let control = RouteAppendReport {
        skipped: vec![RouteAppendSkipped {
            file: Some("a\nb".into()),
            ..skipped
        }],
        ..report()
    };

    assert!(report().validate().is_ok());
    for refused in [too_many, too_long, too_many_models, control] {
        assert!(refused.validate().is_err(), "{refused:?}");
    }
}
