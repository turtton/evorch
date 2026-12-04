use super::*;

fn routing_text(roles: &[&str]) -> String {
    let mut text = format!(
        "version = 3\ninclude = [\"config.d/*.toml\"]\n{PROVIDER}{}",
        PROVIDER.replace("providers.local", "providers.other")
    );
    text.push_str("\n[routing.cooldown]\nquota_secs = 123 # preserve this setting\n");
    for role in roles {
        text.push_str(&format!("\n# keep the existing candidate\n[[routing.routes.{role}]]\nprofile = 'local'\nmodel = 'm'\n"));
    }
    text
}

impl Fixture {
    async fn prepare_routing(&mut self, id: &str) -> InitialRoutingPreview {
        let expected_revision = self.snapshot().revision;
        assert_eq!(
            self.finish(
                id,
                SettingsCommand::PrepareInitialRouting(PrepareInitialRouting {
                    operation_id: op(id),
                    expected_revision,
                    provider: "other".into(),
                })
            )
            .await,
            OperationState::Ready
        );
        match self
            .query_settings(SettingsQuery::GetInitialRoutingPreview {
                operation_id: op(id),
            })
            .unwrap()
        {
            SettingsReply::InitialRoutingPreview(view) => view,
            other => panic!("{other:?}"),
        }
    }

    fn query_settings(&self, query: SettingsQuery) -> Result<SettingsReply, WorkbenchError> {
        match self.host.handle_query(
            &SessionId::new("session").unwrap(),
            &Query::Settings(query),
            &workbench_host::provenance::local_desktop(),
        )? {
            QueryReply::Settings(reply) => Ok(reply),
            other => panic!("{other:?}"),
        }
    }

    async fn resolve_routing(
        &mut self,
        id: &str,
        prepare: &str,
        approved: bool,
    ) -> SettingsOperationView {
        let state = self
            .finish(
                id,
                SettingsCommand::ResolveInitialRouting(ResolveInitialRouting {
                    operation_id: op(id),
                    prepare_id: op(prepare),
                    approved,
                }),
            )
            .await;
        match self
            .query_settings(SettingsQuery::GetSettingsOperation {
                operation_id: op(id),
            })
            .unwrap()
        {
            SettingsReply::Operation(view) => {
                assert_eq!(view.operation.state, state);
                view
            }
            other => panic!("{other:?}"),
        }
    }

    fn dropin(&self, text: &str) {
        let directory = self.dir.path().join("config.d");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("roles.toml"), text).unwrap();
    }
}

#[tokio::test]
async fn initial_routing_adds_only_missing_routes_and_accepts_other_valid_providers() {
    use config::binding_change::INITIAL_ROLES;
    let initial = format!(
        "{}\n[issue_submission]\nmode = 'confirm'\n",
        routing_text(&INITIAL_ROLES[..4])
    );
    let mut f = Fixture::new(&initial);
    #[cfg(unix)]
    let file_mode = {
        use std::os::unix::fs::PermissionsExt;
        let path = f.dir.path().join("config.toml");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        path
    };
    let preview = f.prepare_routing("prepare").await;
    assert!(preview.can_approve(), "{preview:?}");
    assert_eq!(
        preview
            .rows
            .iter()
            .filter(|row| row.status == InitialRoutingStatus::Keep)
            .count(),
        4
    );
    assert_eq!(
        preview
            .rows
            .iter()
            .filter(|row| row.status == InitialRoutingStatus::Add)
            .count(),
        5
    );
    assert_eq!(f.file(), initial);
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 0);
    let saved = f.resolve_routing("approve", "prepare", true).await;
    assert_eq!(saved.operation.state, OperationState::Ready);
    assert_eq!(saved.revision, f.snapshot().applied_revision);
    assert_eq!(saved.revision, Some(f.snapshot().revision));
    let file = f.file();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(file_mode).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
    let additions = file.strip_prefix(&initial).unwrap();
    assert!(!additions.contains("[agents"));
    let cfg = config::Config::load_strict(&config::LoadOptions {
        user_config_dir: Some(f.dir.path().into()),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        cfg.issue_submission.mode,
        config::types::issue_submission::IssueSubmissionMode::Confirm
    );
    for role in &INITIAL_ROLES[4..] {
        let candidates = &cfg.routing.routes[*role];
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].profile, "other");
        assert_eq!(candidates[0].model, None);
    }
    let repeated = f.resolve_routing("second-approval", "prepare", true).await;
    assert_eq!(
        repeated.operation.state,
        OperationState::Failed {
            code: ErrorCode::NotFound
        }
    );
    assert_eq!(repeated.revision, None);
    let preview = f.prepare_routing("all-present").await;
    assert!(!preview.can_approve());
    assert!(
        preview
            .rows
            .iter()
            .all(|row| row.status == InitialRoutingStatus::Keep)
    );
    let no_op = f.resolve_routing("noop", "all-present", true).await;
    assert_eq!(no_op.operation.state, OperationState::Ready);
    assert_eq!(no_op.revision, None);
    assert_eq!(f.file(), file);
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn initial_routing_keeps_explicit_category_named_and_dropin_bindings() {
    let initial = format!(
        "{}\n[[routing.routes.orchestrator]]\nprofile = 'other'\nauto = true\n\n[agents.worker]\nmodels = [{{ route = 'orchestrator' }}]\n[agents.reviewer.categories.plan-review]\nmodels = [{{ route = 'orchestrator' }}]\n[role_profiles.named.routing.routes]\nworker = [{{ profile = 'local' }}]\n",
        routing_text(&["orchestrator"])
    );
    let mut f = Fixture::new(&initial);
    let dropin = "[routing.routes]\nplanner = [{ profile = 'local' }]\n";
    f.dropin(dropin);
    let preview = f.prepare_routing("preview").await;
    assert!(preview.can_approve(), "{preview:?}");
    let planner = preview
        .rows
        .iter()
        .find(|row| row.role == "planner")
        .unwrap();
    assert_eq!(planner.status, InitialRoutingStatus::Keep);
    assert!(planner.before.contains("included files"));
    let saved = f.resolve_routing("approve", "preview", true).await;
    assert_eq!(saved.operation.state, OperationState::Ready);
    let file = f.file();
    let added = file.strip_prefix(&initial).unwrap();
    assert!(!added.contains("routing.routes.planner"));
    assert!(!added.contains("routing.routes.worker"));
    assert!(!added.contains("[agents"));
    assert_eq!(
        std::fs::read_to_string(f.dir.path().join("config.d/roles.toml")).unwrap(),
        dropin
    );
}

#[tokio::test]
async fn initial_routing_refuses_conflicts_and_unsafe_documents() {
    let base = routing_text(&[]);
    for initial in [
        base.replacen("version = 3\n", "", 1),
        base.replacen("version = 3", "version = 2", 1),
        format!("{base}\n[routing.routes]\nexplorer = []\n"),
        format!("{base}\n[agents.worker]\nmodels = [{{ route = 'planner' }}]\n"),
        format!("{base}\n[agents.worker]\nunknown_field = true\n"),
        format!(
            "version = 3\nrouting = {{ routes = {{}} }}\n{PROVIDER}{}",
            PROVIDER.replace("providers.local", "providers.other")
        ),
    ] {
        let mut f = Fixture::new(&initial);
        let preview = f.prepare_routing("preview").await;
        assert!(!preview.can_approve(), "{initial}");
        assert!(
            preview
                .rows
                .iter()
                .any(|r| r.status == InitialRoutingStatus::Conflict)
                || !preview.problems.is_empty()
        );
        let refused = f.resolve_routing("approve", "preview", true).await;
        assert_eq!(refused.revision, None);
        assert!(matches!(
            refused.operation.state,
            OperationState::Failed { .. }
        ));
        assert_eq!(f.file(), initial);
        assert_eq!(f.reload.calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn selecting_a_different_provider_with_nine_valid_routes_is_a_noop() {
    let initial = routing_text(&config::binding_change::INITIAL_ROLES);
    let mut f = Fixture::new(&initial);
    let preview = f.prepare_routing("preview").await;
    assert!(preview.problems.is_empty());
    assert!(
        preview
            .rows
            .iter()
            .all(|row| row.status == InitialRoutingStatus::Keep)
    );
    let resolution = f.resolve_routing("approve", "preview", true).await;
    assert_eq!(resolution.operation.state, OperationState::Ready);
    assert_eq!(resolution.revision, None);
    assert_eq!(f.file(), initial);
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn initial_routing_race_leaves_main_or_dropin_edits_intact() {
    let initial = routing_text(&[]);
    for change in ["main", "route", "default"] {
        let mut f = Fixture::new(&initial);
        assert!(f.prepare_routing("preview").await.can_approve());
        let mut expected = initial.clone();
        let dropin = match change {
            "main" => {
                expected += "\n# other editor\n";
                std::fs::write(f.dir.path().join("config.toml"), &expected).unwrap();
                None
            }
            "route" => Some("[routing.routes]\nworker = [{ profile = 'local' }]\n"),
            _ => Some("[providers.other]\nmodels = ['another']\ndefault_model = 'another'\n"),
        };
        if let Some(dropin) = dropin {
            f.dropin(dropin);
        }
        let refused = f.resolve_routing("approve", "preview", true).await;
        assert_eq!(refused.revision, None);
        assert_eq!(
            refused.operation.state,
            OperationState::Failed {
                code: if change == "main" || change == "default" {
                    ErrorCode::StaleRevision
                } else {
                    ErrorCode::InvalidRequest
                }
            }
        );
        assert_eq!(f.file(), expected);
        if let Some(dropin) = dropin {
            assert_eq!(
                std::fs::read_to_string(f.dir.path().join("config.d/roles.toml")).unwrap(),
                dropin
            );
        }
        assert_eq!(f.reload.calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn initial_routing_declined_or_evicted_previews_cannot_write() {
    let initial = routing_text(&[]);
    let mut f = Fixture::new(&initial);
    f.prepare_routing("first").await;
    let declined = f.resolve_routing("decline", "first", false).await;
    assert_eq!(declined.operation.state, OperationState::Ready);
    assert_eq!(declined.revision, None);
    assert_eq!(
        f.resolve_routing("late", "first", true)
            .await
            .operation
            .state,
        OperationState::Failed {
            code: ErrorCode::NotFound
        }
    );
    f.prepare_routing("unused").await;
    for n in 0..MAX_OPERATIONS {
        let id = format!("refresh-{n}");
        assert_eq!(
            f.finish(
                &id,
                SettingsCommand::RefreshSettings(RefreshSettings {
                    operation_id: op(&id)
                })
            )
            .await,
            OperationState::Ready
        );
    }
    assert!(
        f.query_settings(SettingsQuery::GetInitialRoutingPreview {
            operation_id: op("unused")
        })
        .is_err()
    );
    assert_eq!(
        f.resolve_routing("expired", "unused", true)
            .await
            .operation
            .state,
        OperationState::Failed {
            code: ErrorCode::NotFound
        }
    );
    assert_eq!(f.file(), initial);
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn initial_routing_reload_failure_reports_written_revision_and_retry_only_reloads() {
    let initial = routing_text(&[]);
    let mut f = Fixture::new(&initial);
    let mut events = subscribe(&f);
    f.prepare_routing("preview").await;
    f.reload.fail.store(true, Ordering::SeqCst);
    let failed = f.resolve_routing("approve", "preview", true).await;
    assert_eq!(
        failed.operation.state,
        OperationState::Failed {
            code: ErrorCode::Internal
        }
    );
    let written = f.snapshot().revision;
    assert_eq!(failed.revision, Some(written.clone()));
    assert!(f.snapshot().applied_revision.is_none());
    assert!(f.snapshot().apply_failure.is_some());
    loop {
        if let UiEvent::Settings(SettingsEvent::SettingsOperationCompleted { operation }) =
            events.recv().await.unwrap().event
            && operation.operation.operation_id == op("approve")
        {
            assert_eq!(operation, failed);
            break;
        }
    }
    let saved = f.file();
    assert_ne!(saved, initial);
    f.reload.fail.store(false, Ordering::SeqCst);
    let state = f
        .finish(
            "retry",
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: op("retry"),
            }),
        )
        .await;
    assert_eq!(state, OperationState::Ready);
    assert_eq!(f.snapshot().applied_revision, Some(written));
    assert_eq!(f.file(), saved);
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 2);
}
