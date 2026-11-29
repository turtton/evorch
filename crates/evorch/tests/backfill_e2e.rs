//! `evorch maintenance backfill-events` is a task of the core: its parser takes only its own
//! options (no `--db`, no offline-only flags). The offline tool no longer knows the command
//! (`crates/evorch-offline/tests/maintenance_e2e.rs`).

#[test]
fn the_online_backfill_has_a_parser_of_its_own_and_takes_only_its_own_options() {
    let args = evorch::backfill::parse_args(
        [
            "maintenance",
            "backfill-events",
            "--batch-rows",
            "2",
            "--max-rows",
            "3",
        ]
        .into_iter()
        .map(String::from),
    )
    .unwrap();
    assert_eq!(
        args,
        evorch::backfill::BackfillRequest {
            user_config_dir: None,
            batch_rows: Some(2),
            max_rows: Some(3),
        }
    );
    for args in [
        vec!["backfill-events", "--apply"],
        vec!["backfill-events", "--backup", "saved.db"],
        vec!["backfill-events", "--sidebar", "sidebar.json"],
        vec!["backfill-events", "--batch-rows", "0"],
        vec!["backfill-events", "--batch-rows", "100001"],
        vec!["backfill-events", "--db", "a"],
        vec![
            "backfill-events",
            "--user-config",
            "a",
            "--user-config",
            "b",
        ],
        vec!["backfill-events", "--max-rows", "0"],
    ] {
        let full = [vec!["maintenance"], args].concat();
        assert!(
            evorch::backfill::parse_args(full.iter().map(|arg| (*arg).into())).is_err(),
            "{full:?}"
        );
    }
}
