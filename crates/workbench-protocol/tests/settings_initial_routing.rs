use serde_json::json;
use workbench_protocol::{ids::OperationId, namespaces::settings::*};

#[test]
fn initial_routing_commands_accept_ids_and_revision_not_file_contents() {
    let id = OperationId::new("prepare").unwrap();
    let revision = SettingsRevision::from_bytes(&[0x22; 32]);
    let prepare = PrepareInitialRouting {
        operation_id: id.clone(),
        expected_revision: revision,
        provider: "local".into(),
    };
    assert!(
        SettingsCommand::PrepareInitialRouting(prepare.clone())
            .validate()
            .is_ok()
    );
    let mut invalid = prepare.clone();
    invalid.provider = "local\nother".into();
    assert!(
        SettingsCommand::PrepareInitialRouting(invalid)
            .validate()
            .is_err()
    );
    let resolve = ResolveInitialRouting {
        operation_id: OperationId::new("resolve").unwrap(),
        prepare_id: id,
        approved: true,
    };
    let wire = serde_json::to_value(SettingsCommand::PrepareInitialRouting(prepare)).unwrap();
    let approval = serde_json::to_value(SettingsCommand::ResolveInitialRouting(resolve)).unwrap();
    for (wire, key) in [(wire.clone(), "path"), (wire, "text"), (approval, "routes")] {
        let mut forged = wire;
        forged["payload"][key] = json!("not a client input");
        assert!(serde_json::from_value::<SettingsCommand>(forged).is_err());
    }
}
