use super::*;
use crate::{limits::DEFAULT_FRAME_BYTES, namespaces::settings::SettingsCommand};

fn candidate() -> RouteCandidate {
    serde_json::from_value(serde_json::json!({"provider_profile": "work", "model": "m"})).unwrap()
}

fn preview(proposals: Vec<GeneratedRoute>) -> GeneratedRoutePreview {
    GeneratedRoutePreview {
        prepare_id: OperationId::new("prepare").unwrap(),
        revision: SettingsRevision::from_bytes(&[0; 32]),
        profile: None,
        catalog_fetched_at: None,
        proposals,
        not_proposed: GeneratedRouteCounts::default(),
    }
}

fn add(names: Vec<String>) -> AddGeneratedRoutes {
    AddGeneratedRoutes {
        operation_id: OperationId::new("o".repeat(128)).unwrap(),
        prepare_id: OperationId::new("p".repeat(128)).unwrap(),
        expected_revision: SettingsRevision::from_bytes(&[0xff; 32]),
        names,
    }
}

#[test]
fn a_preview_or_a_selection_over_its_counts_or_lengths_is_refused() {
    let route = |name: String, candidates| GeneratedRoute {
        name,
        candidates: vec![candidate(); candidates],
    };
    let good = route("a:standard".into(), MAX_ROUTE_CANDIDATES);

    assert!(preview(vec![good.clone()]).validate().is_ok());
    for refused in [
        preview(vec![good.clone(); MAX_ROUTES + 1]),
        preview(vec![route("a".into(), MAX_ROUTE_CANDIDATES + 1)]),
        preview(vec![route("a".repeat(MAX_NAME_BYTES + 1), 1)]),
        preview(vec![route("a\nb".into(), 1)]),
    ] {
        assert!(refused.validate().is_err(), "{refused:?}");
    }
    assert!(add(vec!["a".into()]).validate().is_ok());
    for names in [
        Vec::new(),
        vec!["a".into(); MAX_ROUTES + 1],
        vec!["a".repeat(MAX_NAME_BYTES + 1)],
    ] {
        assert!(add(names).validate().is_err());
    }
}

#[test]
fn the_largest_selection_and_preview_fit_a_frame() {
    let command =
        SettingsCommand::AddGeneratedRoutes(add(vec!["\"".repeat(MAX_NAME_BYTES); MAX_ROUTES]));

    assert!(command.validate().is_ok());
    assert!(serde_json::to_vec(&command).unwrap().len() < DEFAULT_FRAME_BYTES as usize);
    assert!(MAX_GENERATED_ROUTE_PREVIEW_BYTES < DEFAULT_FRAME_BYTES as usize);
}
