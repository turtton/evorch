//! Samples of the operations the `settings` area adds.
use super::AreaSamples;
use workbench_protocol::commands::Command;
use workbench_protocol::events::UiEvent;
use workbench_protocol::ids::OperationId;
use workbench_protocol::namespaces::auth::SecretValue;
use workbench_protocol::namespaces::settings::*;
use workbench_protocol::operation::{CancelReason, OperationState, OperationView};
use workbench_protocol::queries::{Query, QueryReply};
use workbench_protocol::wire::Revision;

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

fn revision(byte: u8) -> SettingsRevision {
    SettingsRevision::from_bytes(&[byte; 32])
}

fn operation(state: OperationState, kind: SettingsOperationKind) -> SettingsOperationView {
    SettingsOperationView {
        operation: OperationView {
            operation_id: op("op-1"),
            state,
            revision: Revision(4),
            result: None,
        },
        kind,
        revision: matches!(state, OperationState::Ready).then(|| revision(0x22)),
        message: matches!(state, OperationState::Failed { .. })
            .then(|| "core.restart.targets: restart targets may only be changed locally".into()),
        route_append: None,
    }
}

fn saved_initial_routing_failure() -> SettingsOperationView {
    SettingsOperationView {
        revision: Some(revision(0x22)),
        message: Some("The models could not be reloaded.".into()),
        ..operation(
            OperationState::Failed {
                code: workbench_protocol::ErrorCode::Internal,
            },
            SettingsOperationKind::ResolveInitialRouting,
        )
    }
}

fn saved_provider_with_routes() -> SettingsOperationView {
    SettingsOperationView {
        route_append: Some(RouteAppendSummary {
            added: 1,
            skipped: 3,
            catalog_unavailable: false,
        }),
        ..operation(OperationState::Ready, SettingsOperationKind::SaveProvider)
    }
}

fn route_append_report() -> RouteAppendReport {
    let skipped = |reason, scope, file: Option<&str>, models: &[&str]| RouteAppendSkipped {
        scope,
        route: Some("fast".into()),
        provider: Some("work".into()),
        models: models.iter().map(|model| (*model).to_owned()).collect(),
        models_withheld: 1,
        reason,
        file: file.map(str::to_owned),
    };
    RouteAppendReport {
        operation_id: op("op-provider"),
        catalog_fetched_at: Some(1_800_000_000),
        added: vec![RouteAppended {
            scope: ReportScope::Default,
            route: Some("fast".into()),
            provider: Some("work".into()),
            model: Some("model-a".into()),
        }],
        skipped: [
            RouteEditSkipReason::IncludedFile,
            RouteEditSkipReason::NameConflict,
            RouteEditSkipReason::UneditableForm,
            RouteEditSkipReason::SeveralModelsMatch,
            RouteEditSkipReason::CandidateLimit,
            RouteEditSkipReason::SizeLimit,
            RouteEditSkipReason::ConfigChanged,
        ]
        .into_iter()
        .map(|reason| match reason {
            RouteEditSkipReason::IncludedFile => skipped(
                reason,
                ReportScope::Named("cheap".into()),
                Some("/settings/routes.d/team.toml"),
                &["model-a"],
            ),
            RouteEditSkipReason::SeveralModelsMatch => {
                skipped(reason, ReportScope::Withheld, None, &["model-a", "model-b"])
            }
            _ => skipped(reason, ReportScope::Default, None, &["model-a"]),
        })
        .collect(),
        omitted_added: 0,
        omitted_skipped: 2,
    }
}

fn generated_route_preview() -> GeneratedRoutePreview {
    let candidate = |profile: &str| RouteCandidate {
        provider_profile: profile.into(),
        model: Some("model-a".into()),
        auto: false,
        speed: Default::default(),
        daybreak: Default::default(),
    };
    GeneratedRoutePreview {
        prepare_id: op("op-generate"),
        revision: revision(0x11),
        profile: Some("cheap".into()),
        catalog_fetched_at: Some(1_800_000_000),
        proposals: vec![GeneratedRoute {
            name: "vendor/model-a:standard".into(),
            candidates: vec![candidate("personal"), candidate("work")],
        }],
        not_proposed: GeneratedRouteCounts {
            already_grouped: 1,
            name_conflict: 2,
            several_models_match: 3,
            undisplayable: 4,
            over_limit: 5,
        },
    }
}

fn models() -> Vec<ModelInput> {
    vec![
        ModelInput {
            id: "model-a".into(),
            enabled: true,
            kind: Some(ModelKind::Chat),
            context_override: Some(200_000),
        },
        ModelInput {
            id: "model-b".into(),
            enabled: false,
            kind: None,
            context_override: None,
        },
    ]
}

pub fn snapshot() -> SettingsSnapshot {
    SettingsSnapshot {
        include_notices: Vec::new(),
        resident_sessions: Some(ResidentSessionsView {
            saved: 4,
            running: Some(10),
            set_by: vec!["work".into()],
            profiles: vec!["work".into(), "spare".into()],
        }),
        revision: revision(0x22),
        applied_revision: Some(revision(0x11)),
        apply_failure: None,
        document: "version = 3\n[core]\nidle_grace_secs = 30\n".into(),
        providers: vec![ProviderView {
            name: "work".into(),
            kind: ProviderKind::Openrouter,
            base_url: "https://api.example.test/v1".into(),
            credential: CredentialRef::Keyring {
                service: "evorch".into(),
                account: "work".into(),
            },
            models: vec![ModelView {
                id: "model-a".into(),
                enabled: true,
                kind: ModelKind::Chat,
                context_override: Some(200_000),
            }],
            excluded_models: vec!["model-z".into()],
            default_model: "model-a".into(),
            show_quota: false,
            quota_supported: true,
            max_concurrent_requests: Some(2),
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: Some(5),
            management_credential: Some(CredentialRef::Keyring {
                service: "evorch".into(),
                account: "work-management".into(),
            }),
            supports_fast: false,
        }],
        provider_templates: vec![ProviderTemplate {
            kind: ProviderKind::KimiSubscription,
            name_prefix: "kimi".into(),
            base_url: "https://kimi.example.test/v1".into(),
            models: vec!["kimi-a".into()],
            default_model: "kimi-a".into(),
            credential_env: None,
        }],
        problem: None,
    }
}

fn pull_requests() -> PullRequestFeature {
    PullRequestFeature {
        enabled: true,
        auto_fix_enabled: true,
        include_in_review: false,
        pending_poll_seconds: 30,
        stable_poll_seconds: 300,
        timeout_seconds: 20,
    }
}

fn browser() -> BrowserFeature {
    BrowserFeature {
        enabled: true,
        executable: Some("/usr/bin/chromium".into()),
        max_pages: 8,
        max_tabs: 4,
        coordinate_actions: false,
    }
}

fn feature_values(browser_enabled: bool) -> FeatureValues {
    FeatureValues {
        pull_requests: pull_requests(),
        agent_web_tools: true,
        sandbox_escalation: Default::default(),
        browser: BrowserFeature {
            enabled: browser_enabled,
            ..browser()
        },
        thread_cleanup: ThreadCleanupFeature {
            auto_archive_after_days: 7,
            closed_lane_archive_after_days: 1,
            archived_delete_after_days: 7,
        },
        idle_compaction: IdleCompactionFeature {
            enabled: true,
            threshold_percent: 40,
            compaction_enabled: true,
            providers: vec![IdleProviderDelay {
                profile: "work".into(),
                delay: IdleDelayChoice::Minutes(55),
                models: vec![
                    IdleModelDelay {
                        model: "claude-opus-4-7".into(),
                        delay: IdleDelayChoice::Off,
                    },
                    IdleModelDelay {
                        model: "claude-haiku-4-5".into(),
                        delay: IdleDelayChoice::Inherit,
                    },
                ],
            }],
        },
        self_improvement: SelfImprovementFeature {
            enabled: true,
            boundary_learning: false,
            max_candidates: 200,
            daily_limit: 20,
        },
        issue_reporting:
            workbench_protocol::namespaces::improvement::submission::ReportingMode::Confirm,
        web_access: WebAccessFeature {
            enabled: browser_enabled,
            port: 7878,
            allowed_hosts: (!browser_enabled).then(|| vec!["evorch.example.ts.net".into()]),
            allowed_hosts_count: 1,
            allowed_origins_count: 2,
        },
        run_js: RunJsFeature {
            enabled: !browser_enabled,
            scopes: (!browser_enabled)
                .then(|| vec!["worker:wide".into(), "worker:conversation".into()]),
            scopes_count: 2,
        },
    }
}

pub fn feature_settings() -> FeatureSettingsView {
    FeatureSettingsView {
        revision: revision(0x22),
        saved: feature_values(false),
        running: feature_values(true),
        restart_pending: vec![FeatureSection::Browser],
        idle_defaults: vec![IdleProfileDefault {
            profile: "work".into(),
            default_minutes: Some(4),
        }],
        problem: None,
        web_access: Some(WebAccessStatus {
            listening_port: Some(7878),
            failure: Some("port 7878 is already in use".into()),
            forced: true,
        }),
        run_js: RunJsOptions {
            available: true,
            roles: vec![
                RunJsRoleOption {
                    role: "worker".into(),
                    categories: vec!["quick".into(), "wide".into()],
                },
                RunJsRoleOption {
                    role: "reviewer".into(),
                    categories: vec!["plan-review".into()],
                },
            ],
        },
    }
}

fn binding_value() -> BindingValue {
    BindingValue {
        family_presets: Default::default(),
        review_models: Vec::new(),
        models: vec![
            ChainEntry {
                when_unavailable: Default::default(),
                preset: None,
                route: "fast".into(),
                reasoning_effort: Some("high".into()),
            },
            ChainEntry {
                when_unavailable: Default::default(),
                preset: None,
                route: "slow".into(),
                reasoning_effort: None,
            },
        ],
        preset: Some("careful".into()),
        generation: GenerationOverrides {
            temperature: Some("0.2".into()),
            max_tokens: Some(4000),
        },
    }
}

fn candidate(model: Option<&str>) -> RouteCandidate {
    RouteCandidate {
        provider_profile: "work".into(),
        model: model.map(Into::into),
        auto: false,
        daybreak: Default::default(),
        speed: Default::default(),
    }
}

pub fn binding_settings() -> BindingSettingsView {
    BindingSettingsView {
        revision: revision(0x22),
        profile: "default".into(),
        profiles: vec!["default".into(), "cheap".into()],
        providers: vec![BindingProvider {
            name: "work".into(),
            kind: ProviderKind::OpenaiCompatible,
            supports_image_generation: false,
            default_model: "model-a".into(),
            default_model_kind: ModelKind::Chat,
            models: vec![BindingModel {
                id: "model-a".into(),
                enabled: true,
                kind: ModelKind::Chat,
            }],
            attributes: Default::default(),
        }],
        routes: vec![RouteView {
            name: "fast".into(),
            candidates: vec![RouteCandidateView {
                provider_profile: "work".into(),
                model: Some("model-a".into()),
                auto: false,
                kind: Some(ModelKind::Chat),
                daybreak: Default::default(),
                speed: Default::default(),
            }],
            efforts: vec!["low".into(), "high".into()],
            explicit_users: vec!["worker".into(), "worker.categories.wide".into()],
            implicit_users: vec!["roles.planner".into()],
            fits_conversation: true,
            fits_image_generation: false,
        }],
        roles: vec![RoleBinding {
            role: "worker".into(),
            binding: binding_value(),
            categories: vec![CategoryBinding {
                category: "wide".into(),
                binding: BindingValue::default(),
            }],
        }],
        problem: None,
        image_input: None,
    }
}

pub fn samples() -> AreaSamples {
    AreaSamples {
        name: "settings",
        commands: vec![
            Command::Settings(SettingsCommand::RefreshSettings(RefreshSettings {
                operation_id: op("op-refresh"),
            })),
            Command::Settings(SettingsCommand::SaveDocument(SaveDocument {
                operation_id: op("op-save"),
                expected_revision: revision(0x11),
                text: "version = 3\n".into(),
            })),
            Command::Settings(SettingsCommand::SaveProvider(Box::new(SaveProvider {
                sign_in: None,
                api_key: Some(SecretValue::new("placeholder-api-key")),
                operation_id: op("op-provider-oa"),
                expected_revision: revision(0x11),
                original_name: None,
                provider: ProviderInput::OpenaiCompatible {
                    name: "work".into(),
                    kind: OpenaiCompatibleKind::Openrouter,
                    base_url: "https://api.example.test/v1".into(),
                    credential: CredentialRef::Keyring {
                        service: "evorch".into(),
                        account: String::new(),
                    },
                    models: models(),
                    excluded_models: vec![],
                    default_model: "model-a".into(),
                    show_quota: Some(false),
                    max_concurrent_requests: Some(4),
                    stop_at_quota_used_percent: None,
                    stop_below_balance_usd: Some(5),
                    management_credential: Some(CredentialRef::Keyring {
                        service: "evorch".into(),
                        account: String::new(),
                    }),
                    supports_fast: false,
                },
                management_key: Some(SecretValue::new("placeholder-management-key")),
            }))),
            Command::Settings(SettingsCommand::SaveProviderRequestLimit(
                SaveProviderRequestLimit {
                    operation_id: op("op-limit"),
                    expected_revision: revision(0x11),
                    name: "openai".into(),
                    max_concurrent_requests: Some(3),
                },
            )),
            Command::Settings(SettingsCommand::SaveResidentSessionLimit(
                SaveResidentSessionLimit {
                    operation_id: op("op-resident"),
                    expected_revision: revision(0x11),
                    max_resident_sessions: 4,
                },
            )),
            Command::Settings(SettingsCommand::DeleteProvider(DeleteProvider {
                operation_id: op("op-delete"),
                expected_revision: revision(0x11),
                name: "work".into(),
            })),
            Command::Settings(SettingsCommand::ReloadModels(ReloadModels {
                operation_id: op("op-reload"),
            })),
            Command::Settings(SettingsCommand::SaveFeatureSettings(SaveFeatureSettings {
                operation_id: op("op-features"),
                expected_revision: revision(0x11),
                changes: FeatureSettingsPatch {
                    pull_requests: Some(pull_requests()),
                    agent_web_tools: Some(false),
                    sandbox_escalation: Some(SandboxEscalationPatch {
                        mode: Some(SandboxEscalationMode::User),
                        escalate_to_user_on_deny: None,
                    }),
                    browser: Some(browser()),
                    thread_cleanup: Some(ThreadCleanupFeature {
                        auto_archive_after_days: 0,
                        closed_lane_archive_after_days: 3,
                        archived_delete_after_days: 30,
                    }),
                    idle_compaction: Some(IdleCompactionPatch {
                        enabled: Some(true),
                        threshold_percent: Some(50),
                        delays: vec![
                            IdleDelayChange {
                                profile: "work".into(),
                                model: None,
                                delay: IdleDelayChoice::Minutes(30),
                            },
                            IdleDelayChange {
                                profile: "work".into(),
                                model: Some("claude-opus-4-7".into()),
                                delay: IdleDelayChoice::Off,
                            },
                        ],
                    }),
                    self_improvement: Some(true),
                    issue_reporting: Some(
                        workbench_protocol::namespaces::improvement::submission::ReportingMode::Confirm,
                    ),
                    web_access: Some(WebAccessPatch {
                        enabled: Some(true),
                        port: None,
                        allowed_hosts: Some(vec!["evorch.example.ts.net".into()]),
                        retry: true,
                    }),
                    run_js: Some(RunJsPatch {
                        enabled: Some(true),
                        scopes: Some(vec!["worker:wide".into(), "reviewer:plan-review".into()]),
                    }),
                },
            })),
            Command::Settings(SettingsCommand::FetchProviderModels(FetchProviderModels {
                sign_in: None,
                draft: Some(ProviderDraft {
                    input: ProviderInput::Openai {
                        name: "work".into(),
                        base_url: "https://api.openai.example.test/v1".into(),
                        credential: CredentialRef::Keyring {
                            service: "evorch".into(),
                            account: String::new(),
                        },
                        models: vec![],
                        excluded_models: vec![],
                        default_model: String::new(),
                        max_concurrent_requests: None,
                    },
                    api_key: SecretValue::new("placeholder-api-key"),
                }),
                operation_id: op("op-fetch"),
                expected_revision: revision(0x11),
                provider: "work".into(),
            })),
            Command::Settings(SettingsCommand::PrepareInitialRouting(
                PrepareInitialRouting {
                    operation_id: op("op-prepare"),
                    expected_revision: revision(0x11),
                    provider: "work".into(),
                },
            )),
            Command::Settings(SettingsCommand::ResolveInitialRouting(
                ResolveInitialRouting {
                    operation_id: op("op-resolve"),
                    prepare_id: op("op-prepare"),
                    approved: true,
                },
            )),
            Command::Settings(SettingsCommand::PrepareGeneratedRoutes(
                PrepareGeneratedRoutes {
                    operation_id: op("op-generate"),
                    expected_revision: revision(0x11),
                    profile: Some("cheap".into()),
                },
            )),
            Command::Settings(SettingsCommand::AddGeneratedRoutes(AddGeneratedRoutes {
                operation_id: op("op-add-generated"),
                prepare_id: op("op-generate"),
                expected_revision: revision(0x11),
                names: vec!["vendor/model-a:standard".into()],
            })),
            Command::Settings(SettingsCommand::SaveRouting(SaveRouting {
                operation_id: op("op-route"),
                expected_revision: revision(0x11),
                profile: "default".into(),
                edits: vec![
                    RouteEdit {
                        original_name: Some("fast".into()),
                        name: "quick".into(),
                        candidates: vec![candidate(None), candidate(Some("model-a"))],
                    },
                    RouteEdit {
                        original_name: None,
                        name: "slow".into(),
                        candidates: vec![candidate(Some("model-b"))],
                    },
                ],
            })),
            Command::Settings(SettingsCommand::DeleteRoute(DeleteRoute {
                operation_id: op("op-route-delete"),
                expected_revision: revision(0x11),
                profile: "cheap".into(),
                name: "slow".into(),
            })),
            Command::Settings(SettingsCommand::SaveRoleBinding(Box::new(
                SaveRoleBinding {
                    operation_id: op("op-role"),
                    expected_revision: revision(0x11),
                    profile: "default".into(),
                    role: "worker".into(),
                    binding: binding_value(),
                    categories: vec![CategoryBinding {
                        category: "wide".into(),
                        binding: binding_value(),
                    }],
                },
            ))),
            Command::Settings(SettingsCommand::CreateRoleProfile(CreateRoleProfile {
                operation_id: op("op-profile-create"),
                expected_revision: revision(0x11),
                source: "default".into(),
                name: "cheap".into(),
            })),
            Command::Settings(SettingsCommand::DeleteRoleProfile(DeleteRoleProfile {
                operation_id: op("op-profile-delete"),
                expected_revision: revision(0x11),
                name: "cheap".into(),
            })),
            Command::Settings(SettingsCommand::SetProjectRoleProfile(
                SetProjectRoleProfile {
                    operation_id: op("op-project-profile"),
                    project: workbench_protocol::ids::ProjectId::new("project-1").unwrap(),
                    profile: Some("cheap".into()),
                    expected_project_config_revision: revision(0x22),
                },
            )),
            Command::Settings(SettingsCommand::SaveProjectDiscordSettings(
                SaveProjectDiscordSettings {
                    operation_id: op("op-discord-save"),
                    project: workbench_protocol::ids::ProjectId::new("project-1").unwrap(),
                    expected_revision: revision(0x22),
                    intake_thread: "thread-intake".into(),
                    lead_thread: Some("thread-lead".into()),
                    guilds: vec![DiscordGuildSettings {
                        guild_id: "111111111111111111".into(),
                        quarantine_role_id: Some("444444444444444444".into()),
                        channels: vec![DiscordChannelSettings {
                            channel_id: "222222222222222222".into(),
                            content_disclosure_confirmed: true,
                            auto_reply: false,
                            discover_public_threads: true,
                            thread_auto_reply: false,
                        }],
                    }],
                },
            )),
            Command::Settings(SettingsCommand::SetProjectDiscordEnabled(
                SetProjectDiscordEnabled {
                    operation_id: op("op-discord-enable"),
                    project: workbench_protocol::ids::ProjectId::new("project-1").unwrap(),
                    expected_revision: revision(0x22),
                    enabled: true,
                },
            )),
            Command::Settings(SettingsCommand::ResumeProjectDiscordWrites(
                ResumeProjectDiscordWrites {
                    operation_id: op("op-discord-resume"),
                    project: workbench_protocol::ids::ProjectId::new("project-1").unwrap(),
                    channel_id: "222".into(),
                    scope: DiscordWriteScope::Deletes,
                },
            )),
        ],
        queries: vec![
            Query::Settings(SettingsQuery::ModelChoices {
                project: workbench_protocol::ids::ProjectId::new("project-1").unwrap(),
            }),
            Query::Settings(SettingsQuery::GetSettingsSnapshot {}),
            Query::Settings(SettingsQuery::GetFeatureSettings {}),
            Query::Settings(SettingsQuery::GetSettingsOperation {
                operation_id: op("op-1"),
            }),
            Query::Settings(SettingsQuery::ListSettingsOperations {}),
            Query::Settings(SettingsQuery::GetProviderModels {
                operation_id: op("op-fetch"),
            }),
            Query::Settings(SettingsQuery::GetRouteAppendReport {
                operation_id: op("op-provider"),
            }),
            Query::Settings(SettingsQuery::GetInitialRoutingPreview {
                operation_id: op("op-prepare"),
            }),
            Query::Settings(SettingsQuery::GetGeneratedRoutePreview {
                operation_id: op("op-generate"),
            }),
            Query::Settings(SettingsQuery::GetBindingSettings {
                profile: Some("cheap".into()),
            }),
            Query::Settings(SettingsQuery::GetProjectRoleProfile {
                project: workbench_protocol::ids::ProjectId::new("project-1").unwrap(),
            }),
            Query::Settings(SettingsQuery::GetProjectDiscordStatus {
                project: workbench_protocol::ids::ProjectId::new("project-1").unwrap(),
            }),
            Query::Settings(SettingsQuery::GetProjectDiscordSettings {
                project: workbench_protocol::ids::ProjectId::new("project-1").unwrap(),
            }),
        ],
        ui_events: vec![
            UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged {
                revision: revision(0x22),
                applied_revision: Some(revision(0x11)),
            }),
            UiEvent::Settings(SettingsEvent::SettingsOperationCompleted {
                operation: saved_initial_routing_failure(),
            }),
            UiEvent::Settings(SettingsEvent::ProjectDiscordStatusChanged {
                project: workbench_protocol::ids::ProjectId::new("project-1").unwrap(),
                revision: 9,
            }),
        ],
        query_replies: vec![
            QueryReply::Settings(SettingsReply::ModelChoices(ProjectModelChoices {
                project: workbench_protocol::ids::ProjectId::new("project-1").unwrap(),
                profiles: vec![],
                worker: RoleModelChoice {
                    model: "work/model-a".into(),
                    reasoning_effort: Some("high".into()),
                    daybreak: Default::default(),
                    speed: Default::default(),
                },
                orchestrator: RoleModelChoice {
                    model: "work/model-b".into(),
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                },
            })),
            QueryReply::Settings(SettingsReply::Settings(Box::new(snapshot()))),
            QueryReply::Settings(SettingsReply::FeatureSettings(Box::new(feature_settings()))),
            QueryReply::Settings(SettingsReply::BindingSettings(Box::new(binding_settings()))),
            QueryReply::Settings(SettingsReply::ProjectRoleProfile(ProjectRoleProfileReply {
                project: workbench_protocol::ids::ProjectId::new("project-1").unwrap(),
                view: Some(ProjectRoleProfileView {
                    selected: Some("cheap".into()),
                    effective: "cheap".into(),
                    problem: None,
                    candidates: vec!["cheap".into(), "wide".into()],
                    revision: revision(0x22),
                }),
            })),
            QueryReply::Settings(SettingsReply::ProjectDiscordStatus(ProjectDiscordStatus {
                project: workbench_protocol::ids::ProjectId::new("project-1").unwrap(),
                revision: 9,
                binding_status: DiscordBindingStatus::Binding(Box::new(DiscordBindingView {
                    binding: "main".into(),
                    intake_thread: "thread-intake".into(),
                    lead_thread: None,
                    waiting: vec![workbench_protocol::namespaces::settings::DiscordWaitingView {
                        direction: workbench_protocol::namespaces::settings::DiscordWaitDirection::ToConversation,
                        conversation: "Release planning".into(),
                        count: 2,
                        reason: workbench_protocol::namespaces::settings::DiscordWaitReason::WaitingForYou,
                    }],
                    posts: vec![workbench_protocol::namespaces::settings::DiscordPostView {
                        post_id: "post-0001".into(),
                        author_name: Some("alice".into()),
                        guild_name: Some("Acme Community".into()),
                        channel_name: Some("support".into()),
                        thread_name: Some("Question about invoices".into()),
                        outcome: Some(workbench_protocol::namespaces::settings::DiscordPostOutcome::Done),
                        reply: Some(workbench_protocol::namespaces::settings::DiscordPostReply::NeedsApproval),
                    }, workbench_protocol::namespaces::settings::DiscordPostView {
                        post_id: "post-0002".into(),
                        author_name: Some("carol".into()),
                        guild_name: Some("Acme Community".into()),
                        channel_name: Some("general".into()),
                        thread_name: None,
                        outcome: None,
                        reply: Some(workbench_protocol::namespaces::settings::DiscordPostReply::Sent),
                    }],
                    sources: vec![DiscordSourceView {
                        guild_name: Some("Acme Community".into()),
                        channel_name: Some("support".into()),
                        guild_id: "111111111111111111".into(),
                        channel_id: "222222222222222222".into(),
                        connection: DiscordConnectionState::Retrying {
                            reason: DiscordProblem::RateLimited,
                            next_attempt_at_ms: Some(1_700_000_060_000),
                        },
                        replies: DiscordReplyState::Paused {
                            reason: DiscordReplyPause::Forbidden,
                        },
                        deletes: DiscordWriteState::Ready,
                        roles: DiscordWriteState::Paused {
                            reason: DiscordReplyPause::OutcomeUnknown,
                        },
                        sync_incomplete: true,
                    }],
                })),
            })),
            QueryReply::Settings(SettingsReply::ProjectDiscordSettings(Box::new(
                ProjectDiscordSettingsReply {
                    project: workbench_protocol::ids::ProjectId::new("project-1").unwrap(),
                    view: Some(ProjectDiscordSettingsView {
                        revision: revision(0x22),
                        definition: DiscordDefinition::IncludedFiles {
                            files: vec!["/settings/discord.toml".into()],
                        },
                        binding: Some(DiscordBindingSettings {
                            enabled: true,
                            bot_user_id: "333333333333333333".into(),
                            intake_thread: "thread-intake".into(),
                            lead_thread: None,
                            guilds: vec![DiscordGuildSettings {
                                guild_id: "111111111111111111".into(),
                                quarantine_role_id: None,
                                channels: vec![DiscordChannelSettings {
                                    channel_id: "222222222222222222".into(),
                                    content_disclosure_confirmed: true,
                                    auto_reply: false,
                                    discover_public_threads: false,
                                    thread_auto_reply: true,
                                }],
                            }],
                            users: 2,
                            roles: 1,
                        }),
                        closed: None,
                        account: "discord-abc".into(),
                        shared_with: vec!["binding other".into()],
                        hand_off_candidates: vec!["thread-work".into()],
                        guild_hints: vec![
                            workbench_protocol::namespaces::settings::DiscordGuildHint {
                                guild_id: "111111111111111111".into(),
                                guild_name: Some("Acme Community".into()),
                                shared: true,
                                channels: vec![
                                    workbench_protocol::namespaces::settings::DiscordChannelHint {
                                        channel_id: "222222222222222222".into(),
                                        name: Some("support".into()),
                                    },
                                ],
                                roles: vec![
                                    workbench_protocol::namespaces::settings::DiscordRoleChoice {
                                        role_id: "444444444444444444".into(),
                                        name: "Admins".into(),
                                        color: 16_711_680,
                                        powerful: true,
                                    },
                                ],
                            },
                        ],
                    }),
                },
            ))),
            QueryReply::Settings(SettingsReply::Operation(saved_initial_routing_failure())),
            QueryReply::Settings(SettingsReply::InitialRoutingPreview(
                InitialRoutingPreview {
                    prepare_id: op("op-prepare"),
                    revision: revision(0x11),
                    destination: "/settings/config.toml".into(),
                    provider: "work".into(),
                    default_model: "model-a".into(),
                    started_without_providers: true,
                    rows: vec![InitialRoutingRow {
                        role: "worker".into(),
                        status: InitialRoutingStatus::Add,
                        before: "Undefined".into(),
                        after: "routing.routes.worker = [{ profile = \"work\" }]".into(),
                        reason: "Uses the provider's default model.".into(),
                    }],
                    problems: vec![],
                },
            )),
            QueryReply::Settings(SettingsReply::GeneratedRoutePreview(Box::new(
                generated_route_preview(),
            ))),
            QueryReply::Settings(SettingsReply::ProviderModels(ProviderModelCandidates {
                operation_id: op("op-fetch"),
                provider: "work".into(),
                models: vec!["model-a".into(), "model-b".into()],
                truncated: true,
                details: vec![ModelCapabilities {
                    id: "model-a".into(),
                    display_name: Some("Model A".into()),
                    reasoning_efforts: vec!["low".into(), "high".into()],
                    default_reasoning_effort: Some("low".into()),
                    fast: CapabilityState::Supported,
                    ultrafast: CapabilityState::Unsupported,
                    daybreak_blue: CapabilityState::Unknown,
                    daybreak_red: CapabilityState::Unknown,
                }],
                account: Some(AccountCapabilities {
                    daybreak_blue: CapabilityState::Supported,
                    daybreak_red: CapabilityState::Unsupported,
                }),
            })),
            QueryReply::Settings(SettingsReply::RouteAppendReport(Box::new(
                route_append_report(),
            ))),
            QueryReply::Settings(SettingsReply::Operations {
                operations: vec![
                    operation(OperationState::Ready, SettingsOperationKind::SaveDocument),
                    saved_provider_with_routes(),
                    operation(OperationState::Pending, SettingsOperationKind::ReloadModels),
                    operation(
                        OperationState::Failed {
                            code: workbench_protocol::ErrorCode::InvalidRequest,
                        },
                        SettingsOperationKind::SaveDocument,
                    ),
                    operation(
                        OperationState::Cancelled {
                            reason: CancelReason::Shutdown,
                        },
                        SettingsOperationKind::Refresh,
                    ),
                ],
            }),
        ],
    }
}
