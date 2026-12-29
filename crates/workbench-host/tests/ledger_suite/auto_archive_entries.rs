//! Closed G4/G8/G9/G10 workspace/lifecycle inventory. No runtime LIVE_ONLY exemption.
fn methods(text: &str) -> Vec<String> {
    let mut names = text
        .lines()
        .filter_map(|line| {
            let public = line.trim_start().strip_prefix("pub ")?;
            let (_, tail) = public.split_once("fn ")?;
            Some(
                tail.chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect(),
            )
        })
        .collect::<Vec<_>>();
    names.sort();
    names
}
fn check(
    rows: &[(&str, &str, &str)],
    actual: std::collections::BTreeMap<String, Vec<String>>,
    root: &std::path::Path,
) {
    let mut expected = std::collections::BTreeMap::<String, Vec<String>>::new();
    for (file, names, route) in rows {
        assert!(
            !route.trim().is_empty(),
            "{file}: classify guarded/delegated/exempt with reason"
        );
        assert!(root.join(file).is_file(), "removed entry source: {file}");
        expected
            .entry((*file).into())
            .or_default()
            .extend(names.split_whitespace().map(str::to_owned));
    }
    for names in expected.values_mut() {
        names.sort();
    }
    assert_eq!(
        actual, expected,
        "classify every new/removed public entry; do not reuse deletion LIVE_ONLY exemptions"
    );
}

#[test]
fn workspace_attachment_and_shutdown_entries_have_canonical_lock_or_admission_routes() {
    let root = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("src");
    let rows = &[
        (
            "areas/workspace.rs",
            "command declare_saved project_entries query register_thread retention_entries sidebar_threads with_archive_grace with_mirror with_scratch_hint with_store",
            "G4/G8: command, register_thread, declare_saved and query register global admission before sidebar save and hold through synchronous mirror writer ACK. Online deletion snapshots canonical sidebar and gate stamps under try_lock, then releases host before preflight, Stop and writer confirmation. Constructors/read-only projections introduce no execution admission; with_archive_grace only sets the temporary file grace that command and cleanup compare before removing files.",
        ),
        (
            "attachments.rs",
            "append append_base64 append_base64_checked append_checked begin begin_checked check commit_locked discard discard finish finish_checked immutable_metadata message_with_paths new recover_dead_uploads references root upload upload_bytes upload_bytes_checked",
            "G9: AttachmentWriter::upload registers global admission before staging/file publication and holds through commit; outer core command admission also covers attachment update and sidebar mirror ACK. Attachment/sidebar revalidation remains; exclusive writer authority excludes legacy GUI. Read-only metadata and constructors introduce no work.",
        ),
        (
            "ingress.rs",
            "admin answer_provenance attachment_writer command_receipt connections full_approval_input handle_command handle_query handle_request handle_request_preparing_archive install_agent_observation_for_test management_enabled new new_with_epoch projection receipts reconcile_attachments reject_error renderer_data_plane renderer_owner renderer_reconnect_grace renderer_reconnect_grace request_provenance reserve_new_chat_thread running_invocations service service_mut status_probe submission_provenance submit_local with_admin with_areas with_federation with_projects with_receipts",
            "G2/G4/G8/G9: handle_command registers global admission before dispatch, held through side effects/ACK. Conversation inputs additionally enter runtime/run admission and serialized inbox acceptance; workspace and attachment writers admit before publishing. handle_request_preparing_archive retains both admissions through out-of-lock validation and deferred binding/delivery before the wire reply; the borrowed wrappers refuse work they cannot finish. Host mutex alone is not an online deletion exemption. Read-only provenance/observation changes no work.",
        ),
        (
            "ingress.rs",
            "set_send_lock_wait_for_test",
            "G4/G8 exempt: test-support only; replaces how a user's send waits for the sidebar lock. It admits nothing and starts no work: the retries stay inside the send, which already holds its admissions.",
        ),
        (
            "ingress.rs",
            "set_ref_hook_for_test",
            "G4/G8 exempt: test-support only; observes the points of a reference read, which admits nothing, writes nothing and starts no work.",
        ),
        (
            "ingress.rs",
            "handle_verified_request_preparing_archive",
            "G2/G4/G8/G9 delegated: forwards the verified principal through handle_request_inner without bypassing the existing global retention admission or the deferred command's admission lifetime.",
        ),
        (
            "ingress.rs",
            "handle_verified_query",
            "G4/G8 delegated: same dispatch as handle_query, preserving workspace query admission; the authorized issue status path only reads.",
        ),
        (
            "ingress/retained.rs",
            "finish",
            "G2/G4/G8: finish consumes a previously admitted command; the command owns both permits and the job owns the root fence through runtime registration and receipt publication.",
        ),
        (
            "bootstrap/mod.rs",
            "activate_after_ready area_work_notify graph_collector open open_adopted_for_core open_adopted_for_core_with_test_seams open_for_core open_for_core_with_test_seams open_with_mcp_test_seams open_with_service_observer open_with_service_seams open_with_test_seams planned_probe_stats probe_after_ready quiesce_for_restart restart_preparing_services restart_producers shutdown storage_config storage_writer",
            "G10 delegated: production owners borrow dedicated DB/root writer authority; restart_producers pauses/drains retention and shutdown joins before storage barrier. Probes/test seams cannot forge authority; missing root stays disabled until restart.",
        ),
        (
            "bootstrap/mod.rs",
            "open_with_test_sandbox",
            "G10 delegated: this test/test-support entry calls open_staged with only a sandbox override. The same DB/root writer authority checks and worker shutdown apply.",
        ),
        (
            "bootstrap/mod.rs",
            "open_adopted_for_core_with_identity open_for_core_with_identity",
            "G10 delegated: give the same core bootstrap a config identity for shell CPU policy. The identity does not grant DB/root writer authority or bypass worker shutdown.",
        ),
        (
            "bootstrap/mod.rs",
            "activate_cold_product open_cold_product",
            "G10 delegated: cold bootstrap acquires DB/root writer leases through the same startup path and keeps the host gate Preparing. After obtaining the instance lock and listeners, the product consumes the pending Cold startup and passes its startup lease to recovery before opening admission.",
        ),
        (
            "bootstrap/planned_exit.rs",
            "cleanup completed first_five restart_transaction_guard scratch_archive take_planned_exit validate_planned_exit writer",
            "G10 delegated: retained producers stop/join at WorkersJoined before StorageDrained; scratch_archive only exposes the already-owned worker for stop/join before exec. Getters/cleanup do not admit new work.",
        ),
        (
            "bootstrap/planned_exit.rs",
            "check_clean_stop_exit_owner drain reap take_clean_stop_exit writer",
            "G10 delegated: only the same host gate in ShuttingDown can transfer the uniquely owned bridge and background workers. Reap closes the spawn fence and joins owned children; drain joins workers and stops the bridge subscriber before the owned writer's Barrier. Probes and writer access introduce no new admission.",
        ),
    ];
    let actual = rows
        .iter()
        .map(|(p, _, _)| {
            (
                (*p).to_owned(),
                methods(&std::fs::read_to_string(root.join(p)).unwrap()),
            )
        })
        .collect();
    check(rows, actual, &root);
}
