//! The footer as the embedded workbench draws it: the cost of today on the usage button,
//! the theme picker under ⚙, and the status line in English.
use super::*;
use crate::core_client::features::diagnostics::DiagnosticsFeature;
use crate::panes::theme_widgets::NO_SETTINGS_PATH;
use crate::theme::style::{ThemePreset, style_for};
use egui_kittest::kittest::NodeT;
use std::time::Duration;
use workbench_protocol::{
    events::UiEvent,
    ids::OperationId,
    namespaces::diagnostics::{
        ByteUsage, ContextCompaction, ContextMessage, ContextMessageRole, ContextSegment,
        ContextWindow, ContextWindowSource, DiagnosticsEvent, DiagnosticsQuery, DiagnosticsReply,
        GetRunContext, ReadOutcome, RunContext, RunContextOverview, SystemStats, UsageDay,
        UsageModel, UsageRange, UsageSummary, UsageTotals,
    },
    operation::{OperationState, OperationView},
};

fn todays_summary(actions: Vec<Action>) -> (u64, OperationView) {
    actions
        .into_iter()
        .find_map(|action| match action {
            Action::Feature(FeatureAction {
                feature: FeatureId::Diagnostics,
                tag,
                request:
                    FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(get))),
            }) if get.range == UsageRange::Today => Some((
                tag,
                OperationView {
                    operation_id: get.operation_id,
                    state: OperationState::Ready,
                    revision: Revision(1),
                    result: None,
                },
            )),
            _ => None,
        })
        .expect("today's usage was asked")
}

fn today(operation: OperationView, cost_micro_usd: u64) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::Usage(
        Box::new(ReadOutcome {
            operation,
            data: Some(UsageSummary {
                range: UsageRange::Today,
                from_day: "2026-11-25".into(),
                to_day: "2026-11-25".into(),
                totals: UsageTotals {
                    requests: 3,
                    recorded_cost_micro_usd: cost_micro_usd,
                    ..Default::default()
                },
                days: vec![],
                days_omitted: 0,
                models: vec![],
                models_omitted: 0,
                facets: Default::default(),
                rolled_up_requests_excluded: 0,
                older_requests_excluded: 0,
            }),
        }),
    ))))
}

fn ready(operation_id: OperationId) -> OperationView {
    OperationView {
        operation_id,
        state: OperationState::Ready,
        revision: Revision(1),
        result: None,
    }
}

fn diagnostics_asked(screen: &mut Screen) -> Vec<(u64, DiagnosticsQuery)> {
    screen.harness.run_steps(2);
    let mut asked = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        if let Action::Feature(FeatureAction {
            feature: FeatureId::Diagnostics,
            tag,
            request: FeatureRequest::Query(Query::Diagnostics(query)),
        }) = action
        {
            asked.push((tag, query));
        }
    }
    asked
}

fn last_week(operation: OperationView) -> FeatureReply {
    let day = |day: &str, requests: u64, micro_usd: u64| UsageDay {
        day: day.into(),
        totals: UsageTotals {
            requests,
            input_tokens: 40_000 * requests,
            output_tokens: 3_000 * requests,
            cache_read_tokens: 25_000 * requests,
            recorded_cost_micro_usd: micro_usd,
            ..Default::default()
        },
    };
    let days = vec![
        day("2026-11-19", 4, 420_000),
        day("2026-11-21", 9, 1_100_000),
        day("2026-11-24", 6, 730_000),
    ];
    let mut totals = UsageTotals::default();
    for listed in &days {
        totals.requests += listed.totals.requests;
        totals.input_tokens += listed.totals.input_tokens;
        totals.output_tokens += listed.totals.output_tokens;
        totals.cache_read_tokens += listed.totals.cache_read_tokens;
        totals.recorded_cost_micro_usd += listed.totals.recorded_cost_micro_usd;
    }
    let models = vec![
        UsageModel {
            provider: "anthropic".into(),
            model: "claude-opus".into(),
            totals: UsageTotals {
                recorded_cost_micro_usd: 1_800_000,
                ..totals.clone()
            },
        },
        UsageModel {
            provider: "openai".into(),
            model: "gpt".into(),
            totals: UsageTotals {
                requests: 3,
                recorded_cost_micro_usd: 450_000,
                ..Default::default()
            },
        },
    ];
    FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::Usage(
        Box::new(ReadOutcome {
            operation,
            data: Some(UsageSummary {
                range: UsageRange::Last7Days,
                from_day: "2026-11-19".into(),
                to_day: "2026-11-25".into(),
                totals,
                days,
                days_omitted: 0,
                models,
                models_omitted: 0,
                facets: Default::default(),
                rolled_up_requests_excluded: 0,
                older_requests_excluded: 0,
            }),
        }),
    ))))
}

fn run_context(get: &GetRunContext) -> FeatureReply {
    let message = |index: u32, role, summary: &str, tokens| ContextMessage {
        index,
        role,
        summary: summary.into(),
        tokens,
        listed: true,
    };
    FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::Context(
        Box::new(ReadOutcome {
            operation: ready(get.operation_id.clone()),
            data: Some(RunContext {
                overview: RunContextOverview {
                    run: get.run.clone(),
                    role: "orchestrator".into(),
                    category: None,
                    phase: "after_tool_round".into(),
                    selected_model: Some("claude-opus".into()),
                    updated_at_ms: 0,
                    tools: vec!["read_file".into(), "bash".into()],
                    tools_omitted: 0,
                    message_count: 2,
                    compaction_checkpoints: 0,
                    segments: vec![
                        ContextSegment {
                            label: "system".into(),
                            tokens: 6_200,
                        },
                        ContextSegment {
                            label: "user".into(),
                            tokens: 340,
                        },
                    ],
                    window: Some(ContextWindow {
                        tokens: 200_000,
                        source: ContextWindowSource::Catalog,
                    }),
                    compaction: ContextCompaction {
                        enabled: true,
                        threshold_percent: 75,
                    },
                    snapshot_ref:
                        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
                },
                messages: Page {
                    items: vec![
                        message(
                            0,
                            ContextMessageRole::System,
                            "You are the orchestrator",
                            6_200,
                        ),
                        message(1, ContextMessageRole::User, "Run the auth tests", 340),
                    ],
                    next_cursor: None,
                    snapshot_revision: Revision(1),
                },
            }),
        }),
    ))))
}

// Given: a connected window whose usage tab is not open
// When: the core answers today's usage, the button is pressed and the last 7 days are answered
// Then: the button shows the cost of today, and the Usage tab shows the legacy overview and a run's context
#[test]
fn the_usage_button_shows_the_cost_of_today_and_opens_the_usage_tab() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let (tag, operation) = todays_summary(screen.settle());
    screen.harness.get_by_label("Usage");

    screen.shared.lock().unwrap().features.reply(
        FeatureId::Diagnostics,
        tag,
        today(operation, 1_500_000),
    );
    screen.harness.run_steps(2);
    assert!(screen.harness.query_by_label("Usage").is_none());
    screen.harness.get_by_label("$1.50 today").click();
    let asked = diagnostics_asked(&mut screen);
    assert!(
        screen
            .harness
            .state()
            .dock
            .find_tab(&CoreTab::Feature(FeatureId::Diagnostics))
            .is_some()
    );
    let (tag, get) = asked
        .into_iter()
        .find_map(|(tag, query)| match query {
            DiagnosticsQuery::GetUsageSummary(get) if get.range == UsageRange::Last7Days => {
                Some((tag, get))
            }
            _ => None,
        })
        .expect("the last 7 days were asked");
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Diagnostics,
        tag,
        last_week(ready(get.operation_id)),
    );
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Usage tab");
    screen.harness.get_by_label("Usage");
    for label in ["2026-11-19 to 2026-11-25", "$2.25", "Token activity"] {
        screen.harness.get_by_label(label);
    }
    screen.capture("usage");

    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Context")
        .click();
    let (tag, get) = diagnostics_asked(&mut screen)
        .into_iter()
        .find_map(|(tag, query)| match query {
            DiagnosticsQuery::GetRunContext(get) => Some((tag, get)),
            _ => None,
        })
        .expect("the context of the thread's run was asked");
    assert_eq!(get.run.as_str(), "run-1");
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .reply(FeatureId::Diagnostics, tag, run_context(&get));
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label("user · 340 · Run the auth tests");
    screen.capture("usage-context");
}

// Given: a cost of today is shown / When: the connection is lost / Then: the button reads Usage again
#[test]
fn a_lost_connection_hides_the_cost_of_today() {
    let mut screen = screen(egui::vec2(1280.0, 800.0));
    let (tag, operation) = todays_summary(screen.settle());
    {
        let mut shared = screen.shared.lock().unwrap();
        shared
            .features
            .reply(FeatureId::Diagnostics, tag, today(operation, 1_500_000));
        shared.disconnect();
    }
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Usage");
}

fn stats_event(stats: SystemStats) -> UiEvent {
    UiEvent::Diagnostics(DiagnosticsEvent::SystemStatsChanged { stats })
}

fn gib(n: u64) -> u64 {
    n << 30
}

fn machine() -> SystemStats {
    SystemStats {
        cpu_basis_points: Some(3700),
        memory: Some(ByteUsage {
            used_bytes: gib(6),
            total_bytes: gib(16),
        }),
        disk: Some(ByteUsage {
            used_bytes: gib(120),
            total_bytes: gib(500),
        }),
    }
}

// Given: a connected window that received the core's reading as a protocol event, and the cost of today
// When: the footer is drawn
// Then: CPU, Mem and Disk sit right of the status line in that order, the usage button shows the cost,
//       and the bars carry the core's numbers (the picture is the protocol fixture drawn, not a live core)
#[test]
fn the_footer_shows_the_machine_bars_beside_the_cost_of_today() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let (tag, operation) = todays_summary(screen.settle());
    {
        let mut shared = screen.shared.lock().unwrap();
        shared
            .features
            .reply(FeatureId::Diagnostics, tag, today(operation, 2_340_000));
        shared.features.event(&stats_event(machine()));
    }
    screen.harness.run_steps(2);

    let harness = &screen.harness;
    harness.get_by_label("$2.34 today");
    let status = harness.get_by_label("Connected").rect();
    let mut lefts = Vec::new();
    for bar in ["CPU", "Mem", "Disk"] {
        let rect = harness.get_by_label(bar).rect();
        assert!(rect.left() > status.right(), "{bar} at {rect:?}");
        assert!(rect.top() > 850.0, "{bar} at {rect:?}");
        lefts.push(rect.left());
    }
    assert!(lefts.windows(2).all(|pair| pair[0] < pair[1]), "{lefts:?}");
    let shared = screen.shared.lock().unwrap();
    assert_eq!(
        shared.features.diagnostics().unwrap().system_stats(),
        Some(&machine()),
        "the footer draws the core's reading, not a local one"
    );
    drop(shared);
    screen.capture("footer");
}

// Given: no reading yet, then one without a disk, then a whole one
// When: each is delivered as an event / Then: nothing is drawn before the first, a part the core
//       could not read has no bar, and a newer reading replaces the older
#[test]
fn bars_appear_with_the_first_reading_and_a_missing_part_leaves_only_its_own_bar_out() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    for bar in ["CPU", "Mem", "Disk"] {
        assert!(screen.harness.query_by_label(bar).is_none(), "{bar} early");
    }
    let without_disk = SystemStats {
        disk: None,
        ..machine()
    };
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&stats_event(without_disk));
    screen.harness.run_steps(2);
    screen.harness.get_by_label("CPU");
    screen.harness.get_by_label("Mem");
    assert!(screen.harness.query_by_label("Disk").is_none());

    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&stats_event(machine()));
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Disk");
}

// Given: bars on screen / When: the connection is lost, and again after a new snapshot
// Then: the bars are gone at once and stay gone until the next reading of the new connection
#[test]
fn a_lost_connection_and_a_new_snapshot_clear_the_machine_bars() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&stats_event(machine()));
    screen.harness.run_steps(2);
    screen.harness.get_by_label("CPU");

    screen.shared.lock().unwrap().disconnect();
    screen.harness.run_steps(2);
    assert!(screen.harness.query_by_label("CPU").is_none());

    {
        let mut shared = screen.shared.lock().unwrap();
        shared.connected = true;
        shared.features.event(&stats_event(machine()));
        shared.features.begin_session(&[], Vec::new());
    }
    screen.harness.run_steps(2);
    assert!(
        screen.harness.query_by_label("CPU").is_none(),
        "a new snapshot forgets the old reading"
    );
    let mut shared = screen.shared.lock().unwrap();
    shared
        .features
        .begin_session(&[stats_event(machine())], Vec::new());
    drop(shared);
    screen.harness.run_steps(2);
    screen.harness.get_by_label("CPU");
}

// Given: a reading arrives / When: it is delivered / Then: it asks the core for nothing
#[test]
fn a_reading_changes_nothing_but_the_bars() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&stats_event(machine()));
    assert!(
        screen.settle().is_empty(),
        "no usage, quota or conversation read follows a reading"
    );
}

fn is_japanese(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{30ff}' | '\u{4e00}'..='\u{9fff}' | '\u{ff00}'..='\u{ffef}')
}

// Given: each status the connection, the automatic reconnect and the restart wait can set
// When: the footer is drawn / Then: it reads in English with no permanent Reconnect
#[test]
fn the_status_line_reads_english_in_every_connection_state() {
    use crate::core_client::{auto_reconnect, connection, restart::text};
    use workbench_client::restart::reconnect::Stage;
    let budget = core_launcher::LaunchError::Budget(core_launcher::BudgetError::Ledger {
        path: "/c/.evorch-core.crash-budget".into(),
        reason: "not parseable".into(),
    });
    let incompatible = core_launcher::LaunchError::Incompatible {
        detail: "UnsupportedVersion".into(),
        advice: "Update this client.",
    };
    let statuses = [
        (true, crate::core_client::CONNECTED.to_owned()),
        (false, connection::CONNECTING.to_owned()),
        (false, connection::NOT_SENT.to_owned()),
        (false, auto_reconnect::retrying(1)),
        (false, auto_reconnect::gave_up()),
        (false, auto_reconnect::orderly_stop()),
        (false, auto_reconnect::launch_failure(&budget)),
        (false, auto_reconnect::launch_failure(&incompatible)),
        (
            false,
            auto_reconnect::launch_failure(&core_launcher::LaunchError::NotReady),
        ),
        (
            false,
            auto_reconnect::launch_failure(&core_launcher::LaunchError::Unanswered),
        ),
        (
            false,
            crate::core_client::launch_progress::starting_text(
                workbench_protocol::handshake::StartupStep::RestoringWork {
                    current: 3,
                    total: 12,
                },
            ),
        ),
        (
            false,
            text::reconnect(Stage::RestartingToReady, Duration::from_secs(97)),
        ),
        (false, text::expired(Stage::ReadyToReconnect).to_owned()),
        (true, crate::core_client::QUEUE_FULL.to_owned()),
    ];
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    for (connected, status) in statuses {
        assert!(!status.chars().any(is_japanese), "{status}");
        {
            let mut shared = screen.shared.lock().unwrap();
            shared.connected = connected;
            shared.status.clone_from(&status);
        }
        screen.harness.run_steps(2);
        screen.harness.get_by_label(&status);
        assert!(screen.harness.query_by_label("Reconnect").is_none());
    }
}

#[test]
fn a_new_session_switches_to_the_connected_status_and_clears_the_previous_failure() {
    let mut shared = Shared {
        status_detail: Some("previous connection failure".into()),
        ..Default::default()
    };
    shared.begin_session(
        crate::core_client::cache::Cache::default(),
        Vec::new(),
        &[],
        Vec::new(),
    );
    assert_eq!(shared.status, crate::core_client::CONNECTED);
    assert!(shared.status_detail.is_none());
    assert!(
        shared
            .features
            .diagnostics()
            .is_some_and(|diagnostics: &DiagnosticsFeature| diagnostics.today_cost().is_none())
    );
}

// Given: a connected window
// When: ⚙ is opened
// Then: the entries are in the three groups CONFIGURE, CORE and VIEW, each with its name as
//       accessible name; the entries that open the old tabs of Providers/Routing/Agent roles
//       are one Model Settings entry; Config file is named so, not Settings; and the menu
//       is the same on a window with no Config file tab
#[test]
fn the_settings_menu_has_three_groups_of_named_entries() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.harness.get_by_label("⚙").click();
    screen.harness.run_steps(2);
    for label in [
        "CONFIGURE",
        "CORE",
        "VIEW",
        "Model Settings",
        "MCP servers",
        "Appearance",
        "Config file",
        "Update…",
        "Usage",
        "Agent context",
        "Evaluations",
        "Settings assistant…",
        "Report a problem…",
        "Panels",
        "Reset layout",
    ] {
        assert!(
            screen
                .harness
                .query_all_by_label_contains(label)
                .next()
                .is_some(),
            "{label}"
        );
    }
    for gone in [
        "Providers",
        "Routing",
        "Agent roles",
        "Settings",
        "Theme",
        "Authentication",
        "Restart core",
        "Stop core",
        "Setup assistant…",
        "Diagnose an evorch problem…",
    ] {
        assert!(screen.harness.query_by_label(gone).is_none(), "{gone}");
    }
    screen.capture("menu");
}

impl Screen {
    pub(super) fn open_core_lifecycle(&mut self) {
        self.harness.get_by_label("⚙").click();
        self.harness.run_steps(2);
        self.harness.get_by_label("Update…").click();
        self.harness.run_steps(3);
    }

    pub(super) fn dock_fronts(&self) -> Vec<CoreTab> {
        self.harness
            .state()
            .dock
            .iter_leaves()
            .filter_map(|(_, leaf)| leaf.tabs.get(leaf.active.0).copied())
            .collect()
    }
}

pub(super) fn is_lifecycle_action(action: &Action) -> bool {
    matches!(
        action,
        Action::CleanStop { .. }
            | Action::Feature(FeatureAction {
                request: FeatureRequest::Command(workbench_protocol::commands::Command::Lifecycle(
                    _
                )),
                ..
            })
    )
}

#[test]
fn core_lifecycle_is_modal_and_not_a_dock_tab() {
    let mut screen = screen(egui::vec2(960.0, 600.0));
    screen
        .shared
        .lock()
        .unwrap()
        .capabilities
        .retain(|cap| *cap != Capability::SafeRestart);
    screen.settle();
    let fronts = screen.dock_fronts();

    screen.harness.get_by_label("⚙").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Panels").click();
    screen.harness.run_steps(2);
    assert!(screen.harness.query_by_label("Restart").is_none());
    screen.harness.key_press(egui::Key::Escape);
    screen.harness.run_steps(2);
    screen.harness.key_press(egui::Key::Escape);
    screen.harness.run_steps(2);

    screen.open_core_lifecycle();
    screen.harness.get_by_label("Update tab");
    assert!(screen.harness.query_by_label("Stop tab").is_none());
    assert!(screen.harness.query_by_label("Confirm core stop").is_none());
    let build = screen.harness.get_by_label("Build");
    assert!(build.accesskit_node().is_disabled());
    assert_eq!(screen.dock_fronts(), fronts);

    // Let the backdrop receive a real pointer click at the gear's position.
    let pos = screen.harness.get_by_label("⚙").rect().center();
    screen.harness.hover_at(pos);
    for pressed in [true, false] {
        screen.harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    screen.harness.run_steps(3);
    assert!(screen.harness.query_by_label("Core").is_none());
    assert!(screen.harness.query_by_label("CONFIGURE").is_none());

    screen.open_core_lifecycle();
    screen.harness.key_press(egui::Key::Escape);
    assert!(!screen.settle().iter().any(is_lifecycle_action));
    assert!(screen.harness.query_by_label("Core").is_none());
    assert_eq!(screen.dock_fronts(), fronts);
    assert!(
        screen
            .harness
            .state()
            .dock
            .find_tab(&CoreTab::Feature(FeatureId::Restart))
            .is_none()
    );
}

// Given: the Core dialog on a core with or without safe restart, connected or not
// Then: Update is offered (its targets are read) only while connected to a core with safe
//       restart, and says why otherwise
#[test]
#[cfg_attr(
    not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))),
    ignore = "updates are offered on Linux and on Apple Silicon Macs only"
)]
fn the_core_dialog_offers_update_only_while_connected_to_a_core_with_safe_restart() {
    use crate::core_client::update::UpdateAction;
    for (safe_restart, connected, reason) in [
        (true, true, None),
        (false, true, Some("This core does not offer Update.")),
        (true, false, Some("Connect to the core to use Update.")),
    ] {
        let mut screen = screen(egui::vec2(960.0, 600.0));
        screen.settle();
        {
            let mut shared = screen.shared.lock().unwrap();
            shared
                .capabilities
                .retain(|cap| *cap != Capability::SafeRestart);
            if safe_restart {
                shared.capabilities.push(Capability::SafeRestart);
            }
            shared.connected = connected;
        }
        screen.settle();
        screen.open_core_lifecycle();
        let reads = screen
            .settle()
            .iter()
            .any(|action| matches!(action, Action::Update(UpdateAction::Targets)));
        assert_eq!(
            reads,
            reason.is_none(),
            "{safe_restart} {connected}: the targets"
        );
        for text in [
            "This core does not offer Update.",
            "Connect to the core to use Update.",
        ] {
            assert_eq!(
                screen.harness.query_by_label(text).is_some(),
                reason == Some(text),
                "{safe_restart} {connected}: {text}"
            );
        }
    }
}

// Given: a connected window whose Config file tab is not open
// When: ⚙ → Model Settings is chosen and the core answers the settings snapshot it was asked
//       when the window opened (a core with a provider, so no first-run screen opens by itself)
// Then: Model Settings is shown over the window, on Providers, and no Config file tab was
//       created: the modal does not live in a tab
#[test]
fn the_settings_menu_opens_model_settings_without_a_config_file_tab() {
    use workbench_protocol::namespaces::settings::{
        CredentialRef, ProviderKind, ProviderView, SettingsQuery, SettingsReply, SettingsRevision,
        SettingsSnapshot,
    };
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let mut asked = screen.settle();
    screen.harness.get_by_label("⚙").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Model Settings").click();
    screen.harness.run_steps(2);
    asked.extend(screen.settle());
    let tag = asked
        .into_iter()
        .find_map(|action| match action {
            Action::Feature(FeatureAction {
                feature: FeatureId::Settings,
                tag,
                request:
                    FeatureRequest::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {})),
            }) => Some(tag),
            _ => None,
        })
        .expect("the settings snapshot was asked");
    let dock = &screen.harness.state().dock;
    assert!(
        dock.find_tab(&CoreTab::Feature(FeatureId::Settings))
            .is_none()
    );
    let revision = SettingsRevision::new("a".repeat(64)).unwrap();
    let snapshot = SettingsSnapshot {
        include_notices: Vec::new(),
        resident_sessions: None,
        revision: revision.clone(),
        applied_revision: Some(revision),
        apply_failure: None,
        document: "version = 3\n".into(),
        providers: vec![ProviderView {
            name: "local".into(),
            kind: ProviderKind::OpenaiCompatible,
            base_url: "https://llm.example.invalid/v1".into(),
            credential: CredentialRef::Env { var: "KEY".into() },
            models: vec![],
            excluded_models: vec![],
            default_model: "m".into(),
            show_quota: false,
            quota_supported: false,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            supports_fast: false,
        }],
        problem: None,
        provider_templates: vec![],
    };
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Settings,
        tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(Box::new(
            snapshot,
        ))))),
    );
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Sign-in and models");
    assert!(
        screen
            .harness
            .state()
            .dock
            .find_tab(&CoreTab::Feature(FeatureId::Settings))
            .is_none()
    );
}

mod theme {
    use super::*;

    /// The palette is process-global, so each theme test runs alone in a child process.
    fn isolated(name: &str) -> bool {
        const CHILD: &str = "EVORCH_CORE_THEME_PICKER_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return false;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("core_client::shell_tests::footer::theme::{name}"),
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        true
    }

    fn picker(path: Option<std::path::PathBuf>) -> Screen {
        let mut screen = screen(egui::vec2(1440.0, 900.0));
        screen.harness.state_mut().theme =
            crate::core_client::theme::ThemePicker::new(path, ThemePreset::Graphite);
        screen.settle();
        screen.harness.get_by_label("⚙").click();
        screen.harness.run_steps(2);
        screen.harness.get_by_label("Appearance").click();
        screen.harness.run_steps(2);
        screen
    }

    fn visuals_of(screen: &Screen) -> egui::Visuals {
        screen.harness.ctx.global_style().visuals.clone()
    }

    // Given: ⚙ → Theme / When: Tokyo Night or Catppuccin Mocha is chosen, then Close
    // Then: every preset is offered, the window turns to the chosen one at once, and the modal
    //       closes
    #[test]
    fn the_theme_menu_previews_a_preset_live() {
        if isolated("the_theme_menu_previews_a_preset_live") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for (chosen, preset, name) in [
            ("Tokyo Night", ThemePreset::TokyoNight, "tokyo-night"),
            (
                "Catppuccin Mocha",
                ThemePreset::CatppuccinMocha,
                "catppuccin-mocha",
            ),
        ] {
            let mut screen = picker(Some(dir.path().join("ui.toml")));
            screen.harness.get_by_label("Theme settings");
            for label in [
                "Graphite",
                "Tokyo Night",
                "Catppuccin Mocha",
                "High Contrast",
            ] {
                screen.harness.get_by_label(label);
            }
            screen.harness.get_by_label(chosen).click();
            screen.harness.run_steps(2);
            assert_eq!(visuals_of(&screen), style_for(preset).visuals);
            assert_eq!(crate::theme::tokens::palette(), preset.palette());
            screen.capture(&format!("theme-modal-{name}"));
            screen.harness.get_by_label("Close").click();
            screen.harness.run_steps(2);
            assert!(screen.harness.query_by_label("Theme settings").is_none());
            screen.capture(name);
        }
    }

    // Given: a ui.toml the embedded workbench wrote, with its own keybinds and sidebar view
    // When: Catppuccin Mocha is chosen / Then: only the preset changes in the file
    #[test]
    fn a_chosen_preset_is_saved_and_the_rest_of_ui_toml_is_kept() {
        if isolated("a_chosen_preset_is_saved_and_the_rest_of_ui_toml_is_kept") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui.toml");
        std::fs::write(
            &path,
            "version = 1\n[keybinds.bindings]\nreset_layout = 'Ctrl+Shift+F9'\n[sidebar_view]\nproject_sort = 'name'\n",
        )
        .unwrap();

        let mut screen = picker(Some(path.clone()));
        screen.harness.get_by_label("Catppuccin Mocha").click();
        screen.harness.run_steps(2);

        let saved = crate::ui_settings::load_settings(&path).unwrap();
        assert_eq!(saved.theme_preset, ThemePreset::CatppuccinMocha);
        assert_eq!(
            saved.keybinds.bindings[&crate::ui_settings::KeyAction::ResetLayout].to_string(),
            "Ctrl+Shift+F9"
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("project_sort")
        );
        assert!(screen.harness.query_by_label(NO_SETTINGS_PATH).is_none());
        assert_eq!(
            crate::core_client::ui_settings(dir.path()).theme_preset,
            ThemePreset::CatppuccinMocha,
            "the next start reads the chosen preset"
        );
    }

    // Given: a ui.toml this build cannot load / When: a preset is chosen
    // Then: the file is left as it is and the error is shown, while the window still changes
    #[test]
    fn an_unreadable_ui_toml_is_not_overwritten() {
        if isolated("an_unreadable_ui_toml_is_not_overwritten") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui.toml");
        std::fs::write(&path, "version = \"x\"\n").unwrap();

        let mut screen = picker(Some(path.clone()));
        screen.harness.get_by_label("Tokyo Night").click();
        screen.harness.run_steps(2);

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "version = \"x\"\n");
        let error = crate::ui_settings::load_settings(&path)
            .unwrap_err()
            .to_string();
        screen.harness.get_by_label_contains(&error);
        assert_eq!(
            visuals_of(&screen),
            style_for(ThemePreset::TokyoNight).visuals
        );
    }

    // Given: a window started without a settings path / When: a preset is chosen
    // Then: the embedded workbench's "not saved" note is shown
    #[test]
    fn without_a_settings_path_the_theme_is_not_saved() {
        if isolated("without_a_settings_path_the_theme_is_not_saved") {
            return;
        }
        let mut screen = picker(None);
        screen.harness.get_by_label("High Contrast").click();
        screen.harness.run_steps(2);
        screen.harness.get_by_label(NO_SETTINGS_PATH);
        assert_eq!(
            visuals_of(&screen),
            style_for(ThemePreset::HighContrast).visuals
        );
    }
}

#[test]
fn reconnect_is_only_in_the_status_context_menu_and_is_sent_once() {
    for connected in [true, false] {
        let mut screen = screen(egui::vec2(1440.0, 900.0));
        screen.shared.lock().unwrap().connected = connected;
        screen.settle();
        assert!(screen.harness.query_by_label("Reconnect").is_none());
        let status = screen.shared.lock().unwrap().status.clone();
        screen.harness.get_by_label(&status).click_secondary();
        screen.harness.run_steps(2);
        screen.harness.get_by_label("Reconnect").click();
        let actions = screen.settle();
        assert_eq!(
            actions
                .iter()
                .filter(|a| matches!(a, Action::Reconnect))
                .count(),
            1
        );
        screen.harness.run_steps(2); // Publish the popup's closed accessibility tree.
        assert!(screen.harness.query_by_label("Reconnect").is_none());
        assert!(
            !screen
                .settle()
                .iter()
                .any(|a| matches!(a, Action::Reconnect))
        );
    }
}

#[test]
fn a_connection_failure_is_short_normally_and_complete_only_on_hover() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let detail = "Connection refused at /private/core.sock: injected full error detail";
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.connected = false;
        shared.status = "Connection failed. Waiting for a running core…".into();
        shared.status_detail = Some(detail.into());
    }
    screen.settle();
    assert!(screen.harness.query_by_label(detail).is_none());
    let status = screen.shared.lock().unwrap().status.clone();
    screen.harness.get_by_label(&status).hover();
    screen.harness.run();
    screen.harness.get_by_label(detail);
}

/// Every shape of the last frame, groups opened.
fn painted<S>(harness: &egui_kittest::Harness<'_, S>) -> Vec<egui::epaint::Shape> {
    fn open(shape: &egui::epaint::Shape, into: &mut Vec<egui::epaint::Shape>) {
        match shape {
            egui::epaint::Shape::Vec(shapes) => shapes.iter().for_each(|shape| open(shape, into)),
            shape => into.push(shape.clone()),
        }
    }
    let mut shapes = Vec::new();
    for clipped in &harness.output().shapes {
        open(&clipped.shape, &mut shapes);
    }
    shapes
}

/// The x of each vertical line drawn in the footer row (below `top`).
fn footer_dividers<S>(harness: &egui_kittest::Harness<'_, S>, top: f32) -> Vec<f32> {
    painted(harness)
        .into_iter()
        .filter_map(|shape| match shape {
            egui::epaint::Shape::LineSegment { points, .. }
                if (points[0].x - points[1].x).abs() < f32::EPSILON
                    && points[0].y.min(points[1].y) > top =>
            {
                Some(points[0].x)
            }
            _ => None,
        })
        .collect()
}

/// The centre x of each filled dot of `color` drawn in the footer row (below `top`).
fn footer_dots<S>(
    harness: &egui_kittest::Harness<'_, S>,
    top: f32,
    color: egui::Color32,
) -> Vec<f32> {
    painted(harness)
        .into_iter()
        .filter_map(|shape| match shape {
            egui::epaint::Shape::Circle(circle)
                if circle.fill == color && circle.center.y > top =>
            {
                Some(circle.center.x)
            }
            _ => None,
        })
        .collect()
}

fn disconnected_with(screen: &Screen, status: &str, detail: Option<&str>) {
    let mut shared = screen.shared.lock().unwrap();
    shared.connected = false;
    shared.status = status.into();
    shared.status_detail = detail.map(Into::into);
}

// Given: a connected window with a reading and the cost of today
// When: the footer is drawn
// Then: the usage button is at the left, the connection status (dot, then text) is the group
//       right before CPU, and nothing of the connection is left of the usage button
#[test]
fn the_connection_status_sits_right_before_cpu_after_the_left_controls() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let (tag, operation) = todays_summary(screen.settle());
    {
        let mut shared = screen.shared.lock().unwrap();
        shared
            .features
            .reply(FeatureId::Diagnostics, tag, today(operation, 2_340_000));
        shared.features.event(&stats_event(machine()));
    }
    screen.harness.run_steps(2);

    let harness = &screen.harness;
    let usage = harness.get_by_label("$2.34 today").rect();
    let status = harness.get_by_label("Connected").rect();
    let cpu = harness.get_by_label("CPU").rect();
    assert!(usage.right() < status.left(), "{usage:?} {status:?}");
    assert!(status.right() < cpu.left(), "{status:?} {cpu:?}");
    assert!(
        cpu.left() - status.right() < 40.0,
        "the status is next to CPU, with only a divider between: {status:?} {cpu:?}"
    );
    let dots = footer_dots(harness, 850.0, crate::theme::tokens::palette().SUCCESS);
    assert_eq!(dots.len(), 1, "one connection dot: {dots:?}");
    assert!(
        usage.right() < dots[0] && dots[0] < status.left(),
        "the dot is right before the status text: {dots:?} {status:?}"
    );
    let dividers = footer_dividers(harness, 850.0);
    assert!(
        dividers
            .iter()
            .any(|x| status.right() < *x && *x < cpu.left()),
        "a divider between the status and CPU: {dividers:?} {status:?} {cpu:?}"
    );
}

// Given: no reading, and one in which the core could read no part
// When: the footer is drawn
// Then: the connection status is at the right end of the footer, before the toggle of the
//       right panels
#[test]
fn without_a_reading_the_connection_status_is_at_the_right_end() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    let toggle = screen.harness.get_by_label("Toggle right panels").rect();
    assert!(toggle.right() > 1440.0 - 24.0, "{toggle:?}");
    let status = screen.harness.get_by_label("Connected").rect();
    assert!(status.right() < toggle.left(), "{status:?} {toggle:?}");
    assert!(
        status.right() > toggle.left() - 24.0,
        "no reading: {status:?} {toggle:?}"
    );
    assert!(
        footer_dividers(&screen.harness, 850.0)
            .iter()
            .all(|x| *x < status.left()),
        "no divider right of the dot without a bar"
    );

    let nothing = SystemStats {
        cpu_basis_points: None,
        memory: None,
        disk: None,
    };
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&stats_event(nothing));
    screen.harness.run_steps(2);
    let status = screen.harness.get_by_label("Connected").rect();
    assert!(
        status.right() > toggle.left() - 24.0,
        "empty reading: {status:?} {toggle:?}"
    );
    assert!(
        footer_dividers(&screen.harness, 850.0)
            .iter()
            .all(|x| *x < status.left()),
        "no divider for an empty reading"
    );
}

/// A connected window with a reading whose status text is far longer than the footer allows.
fn long_status_screen() -> (Screen, String) {
    let screen = screen(egui::vec2(1440.0, 900.0));
    let long = "Connection failed. ".repeat(30).trim().to_owned();
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.status = long.clone();
        shared.features.event(&stats_event(machine()));
    }
    let mut screen = screen;
    screen.settle();
    (screen, long)
}

// Given: a status text far longer than the footer allows, and a reading
// When: the footer is drawn and the text is hovered
// Then: it is cut to a bounded width left of CPU, and its tooltip holds the whole text
#[test]
fn a_long_status_is_cut_with_its_whole_text_on_hover() {
    let (mut screen, long) = long_status_screen();
    let status = screen.harness.get_by_label(&long);
    let rect = status.rect();
    let cpu = screen.harness.get_by_label("CPU").rect();
    assert!(rect.width() <= 370.0, "bounded: {rect:?}");
    assert!(rect.right() < cpu.left(), "{rect:?} {cpu:?}");
    let before = screen.harness.get_all_by_label(&long).count();
    status.hover();
    screen.harness.run_steps(4);
    assert!(
        screen.harness.get_all_by_label(&long).count() > before,
        "the tooltip holds the whole text besides the cut one"
    );
    screen.harness.run_steps(20);
    screen.capture("footer-long-status");
    screen
        .harness
        .get_by_label_contains("Right-click to reconnect");
}

// Given: the same cut status text
// When: it is right-clicked and Reconnect is pressed / Then: one Reconnect is sent
#[test]
fn a_long_status_keeps_reconnect_in_its_context_menu() {
    let (mut screen, long) = long_status_screen();
    screen.harness.get_by_label(&long).click_secondary();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Reconnect").click();
    let sent = screen
        .settle()
        .iter()
        .filter(|action| matches!(action, Action::Reconnect))
        .count();
    assert_eq!(sent, 1);
}

// Given: a short status and a failure detail
// When: the text is hovered / Then: the tooltip is the detail, and the text is not repeated in it
#[test]
fn a_short_status_is_not_repeated_in_its_tooltip() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    disconnected_with(&screen, "Not connected", Some("socket gone"));
    screen.settle();
    screen.harness.get_by_label("Not connected").hover();
    screen.harness.run();
    screen.harness.get_by_label("socket gone");
    assert_eq!(
        screen.harness.get_all_by_label("Not connected").count(),
        1,
        "the text is not repeated in the tooltip"
    );
}

// Given: outcomes unknown and the connection status
// When: the footer is drawn / Then: the warning stays left of the connection status
#[test]
fn outcomes_unknown_stay_at_the_left_of_the_connection_status() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen
        .shared
        .lock()
        .unwrap()
        .outcome_unknown
        .insert("request-1".into());
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&stats_event(machine()));
    screen.settle();
    let warning = screen
        .harness
        .get_by_label_contains("outcome unknown")
        .rect();
    let status = screen.harness.get_by_label("Connected").rect();
    assert!(warning.right() < status.left(), "{warning:?} {status:?}");
}

#[test]
fn outcomes_unknown_tooltip_explains_without_showing_internal_request_ids() {
    let internal_id = "request-internal-test-id-1586";
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen
        .shared
        .lock()
        .unwrap()
        .outcome_unknown
        .insert(internal_id.into());
    screen.settle();

    screen
        .harness
        .get_by_label_contains("outcome unknown")
        .hover();
    screen.harness.run_steps(3);
    screen.harness.run_steps(20);
    screen
        .harness
        .get_by_label("Sent, but no reply. Not sent again.");
    assert!(
        screen
            .harness
            .query_by_label_contains(internal_id)
            .is_none(),
        "internal request IDs are not user-facing tooltip content"
    );
    screen.capture("outcomes-unknown-tooltip");
}

// Given: the footer handed an unsupported operation and a reading
// When: it is drawn and the Unsupported entry is pressed
// Then: the entry is left of the connection status, and its menu opens with what is not available
#[test]
fn unsupported_stays_at_the_left_of_the_connection_status_and_opens_its_menu() {
    let stats = machine();
    let outcome_unknown = std::collections::BTreeSet::new();
    let unsupported = [("Browser", "Not in this build")];
    let mut effects = Vec::new();
    let mut harness = egui_kittest::Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(1440.0, 100.0))
        .build_ui(|ui| {
            crate::theme::install(ui.ctx());
            shell::footer(
                ui,
                shell::FooterState {
                    quotas: &[],
                    stats: Some(&stats),
                    today_cost: None,
                    status: "Connected",
                    status_detail: None,
                    connected: true,
                    outcome_unknown: &outcome_unknown,
                    unsupported: &unsupported,
                    titles: &[],
                    placeholders: &[],
                    sides: Default::default(),
                    report_mark: Default::default(),
                },
                &mut effects,
            );
        });
    harness.run();
    let entry = harness.get_by_label_contains("Unsupported").rect();
    let status = harness.get_by_label("Connected").rect();
    let cpu = harness.get_by_label("CPU").rect();
    assert!(entry.right() < status.left(), "{entry:?} {status:?}");
    assert!(status.right() < cpu.left(), "{status:?} {cpu:?}");

    harness.get_by_label_contains("Unsupported").click();
    harness.run();
    harness.get_by_label("Browser: Not in this build");
    harness.get_by_label("Not available with this core.");
}

mod quota_row {
    use super::*;
    use std::collections::BTreeSet;
    use workbench_protocol::namespaces::diagnostics::{
        ProviderQuota, QuotaProvider, QuotaState, QuotaWindow,
    };

    const WINDOW: egui::Vec2 = egui::vec2(924.0, 600.0);

    struct Rig {
        quotas: Vec<ProviderQuota>,
        stats: Option<SystemStats>,
        outcome_unknown: BTreeSet<String>,
        unsupported: Vec<(&'static str, &'static str)>,
        status: String,
        today_cost: Option<String>,
    }

    fn quota(provider: QuotaProvider, profile: &str) -> ProviderQuota {
        let window = |label: &str, remaining| QuotaWindow {
            id: label.into(),
            label: label.into(),
            remaining_basis_points: Some(remaining),
            resets_at_ms: None,
            duration_seconds: None,
            usage_label: None,
        };
        ProviderQuota {
            hidden_from_status_bar: false,
            routing: None,
            profile: profile.into(),
            provider,
            state: QuotaState::Ready,
            fetched_at_ms: Some(1),
            windows: vec![window("5h", 7500), window("7d", 4000)],
            issue: None,
        }
    }

    /// Every service, two of them with a second profile, each with two windows.
    fn every_service() -> Vec<ProviderQuota> {
        vec![
            quota(QuotaProvider::Codex, "personal"),
            quota(QuotaProvider::Codex, "work"),
            quota(QuotaProvider::Claude, "personal"),
            quota(QuotaProvider::Claude, "team"),
            quota(QuotaProvider::Cursor, "default"),
            quota(QuotaProvider::Kimi, "default"),
            quota(QuotaProvider::OpencodeGo, "default"),
            quota(QuotaProvider::Neuralwatt, "gateway"),
        ]
    }

    /// The footer with everything it can hold at once: cost, quotas, both warnings, a long
    /// connection text and all machine bars.
    fn crowded() -> Rig {
        Rig {
            quotas: every_service(),
            stats: Some(machine()),
            outcome_unknown: ["request-a", "request-b"].map(String::from).into(),
            unsupported: vec![("Browser", "Not in this build")],
            status: "Connection failed. ".repeat(30).trim().to_owned(),
            today_cost: Some("$12.34".into()),
        }
    }

    fn harness(rig: Rig, size: egui::Vec2) -> Harness<'static, Rig> {
        Harness::builder()
            .allow_missing_glyphs()
            .with_size(size)
            .build_ui_state(
                |ui, rig: &mut Rig| {
                    crate::theme::install(ui.ctx());
                    let mut effects = Vec::new();
                    egui::Panel::bottom("core-footer")
                        .resizable(false)
                        .frame(egui::Frame::NONE.inner_margin(egui::vec2(6.0, 3.0)))
                        .show(ui, |ui| {
                            shell::footer(
                                ui,
                                shell::FooterState {
                                    quotas: &rig.quotas,
                                    stats: rig.stats.as_ref(),
                                    today_cost: rig.today_cost.clone(),
                                    status: &rig.status,
                                    status_detail: None,
                                    connected: true,
                                    outcome_unknown: &rig.outcome_unknown,
                                    unsupported: &rig.unsupported,
                                    titles: &[],
                                    placeholders: &[],
                                    sides: Default::default(),
                                    report_mark: Default::default(),
                                },
                                &mut effects,
                            );
                        });
                },
                rig,
            )
    }

    /// The rectangles of the controls that must not move, left to right.
    struct Fixed {
        gear: egui::Rect,
        usage: egui::Rect,
        outcomes: egui::Rect,
        unsupported: egui::Rect,
        status: egui::Rect,
        cpu: egui::Rect,
        disk: egui::Rect,
    }

    impl Fixed {
        fn read(harness: &Harness<'_, Rig>) -> Self {
            let rect = |label: &str| harness.get_by_label_contains(label).rect();
            Self {
                gear: harness.get_by_label("⚙").rect(),
                usage: rect("$12.34 today"),
                outcomes: rect("2 outcomes unknown"),
                unsupported: rect("Unsupported"),
                status: rect("Connection failed."),
                cpu: harness.get_by_label("CPU").rect(),
                disk: harness.get_by_label("Disk").rect(),
            }
        }

        fn all(&self) -> [egui::Rect; 7] {
            [
                self.gear,
                self.usage,
                self.outcomes,
                self.unsupported,
                self.status,
                self.cpu,
                self.disk,
            ]
        }
    }

    fn scroll_quota_strip(harness: &mut Harness<'_, Rig>, fixed: &Fixed, delta: f32) {
        let y = fixed.usage.center().y;
        let x = (fixed.usage.right() + fixed.outcomes.left()) / 2.0;
        harness.hover_at(egui::pos2(x, y));
        harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(delta, 0.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(30);
    }

    // Given: a 924×600 window (the 960 one less the room the footer's left-column button left,
    //        so that the footer is as crowded as it was) whose footer holds the cost, every service's quota, both warnings,
    //        a long connection text and the machine bars
    // When: the footer is drawn, and the quota strip is scrolled sideways to its end
    // Then: it stays one row, the fixed controls keep their current texts, fit the window and do
    //       not overlap; the first scroll leaves them where they were, and the last service,
    //       out of reach before, is then inside the strip
    #[test]
    fn a_narrow_footer_scrolls_only_the_quota_strip_and_keeps_every_control_in_view() {
        let mut harness = harness(crowded(), WINDOW);
        harness.run_steps(4);
        let window = egui::Rect::from_min_size(egui::Pos2::ZERO, WINDOW);
        let before = Fixed::read(&harness);
        capture(&mut harness, "footer-narrow-start");

        for rect in before.all() {
            assert!(
                window.contains_rect(rect),
                "inside the window: {rect:?} of {window:?}"
            );
        }
        let ordered = [
            before.gear,
            before.usage,
            before.outcomes,
            before.unsupported,
            before.status,
            before.cpu,
            before.disk,
        ];
        for pair in ordered.windows(2) {
            assert!(
                pair[0].right() <= pair[1].left() + 0.5,
                "no overlap, left to right: {:?} {:?}",
                pair[0],
                pair[1]
            );
        }
        let row = before.usage.center().y;
        for rect in before.all() {
            assert!(
                (rect.center().y - row).abs() < 8.0 && rect.bottom() > WINDOW.y - 40.0,
                "one footer row: {rect:?} against {row}"
            );
        }

        let last = harness
            .get_by_label("Neuralwatt gateway 7d remaining")
            .rect();
        assert!(
            last.right() > before.outcomes.left(),
            "the last service is out of reach before scrolling: {last:?} {:?}",
            before.outcomes
        );
        scroll_quota_strip(&mut harness, &before, -5000.0);
        capture(&mut harness, "footer-narrow-end");

        let after = Fixed::read(&harness);
        for (was, is) in before.all().iter().zip(after.all()) {
            assert_eq!(*was, is, "a fixed control stays where it was");
        }
        let last = harness
            .get_by_label("Neuralwatt gateway 7d remaining")
            .rect();
        assert!(
            last.left() >= after.usage.right() && last.right() <= after.outcomes.left(),
            "the last service is inside the strip at its end: {last:?} {:?} {:?}",
            after.usage,
            after.outcomes
        );
    }

    // Given: the narrowest window the app allows and the same crowded footer
    // Then: every fixed control is inside the window
    #[test]
    fn the_crowded_footer_keeps_every_control_in_view_at_the_narrowest_window() {
        let size = egui::Vec2::from(crate::window::MIN_INNER_SIZE);
        let mut harness = harness(crowded(), size);
        harness.run_steps(4);
        let window = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
        for rect in Fixed::read(&harness).all() {
            assert!(
                window.contains_rect(rect),
                "inside the window: {rect:?} of {window:?}"
            );
        }
    }

    fn capture(harness: &mut Harness<'_, Rig>, suffix: &str) {
        let Ok(path) = std::env::var("EVORCH_CORE_CLIENT_CAPTURE") else {
            return;
        };
        let mut path = std::path::PathBuf::from(path);
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        path.set_file_name(format!("{stem}-{suffix}.png"));
        harness.render().unwrap().save(path).unwrap();
    }

    // Given: a wide window with the same crowded footer
    // When: it is drawn and the wheel is turned over the quota strip
    // Then: every service already fits, so the last one is in the strip and nothing moves
    #[test]
    fn a_wide_footer_needs_no_scrolling() {
        let mut harness = harness(crowded(), egui::vec2(3600.0, 600.0));
        harness.run_steps(4);
        let before = Fixed::read(&harness);
        let last = harness
            .get_by_label("Neuralwatt gateway 7d remaining")
            .rect();
        assert!(
            last.right() <= before.outcomes.left(),
            "the last service fits: {last:?} {:?}",
            before.outcomes
        );
        scroll_quota_strip(&mut harness, &before, -5000.0);
        assert_eq!(
            harness
                .get_by_label("Neuralwatt gateway 7d remaining")
                .rect(),
            last,
            "nothing to scroll"
        );
    }

    // Given: a narrow footer scrolled a little, with another profile chosen for Codex
    // When: the outcomes unknown and the machine reading go away
    // Then: the strip keeps its scroll offset and the chosen profile
    #[test]
    fn the_strip_keeps_its_scroll_and_chosen_profile_when_other_items_come_and_go() {
        let mut harness = harness(crowded(), WINDOW);
        harness.run_steps(4);
        let fixed = Fixed::read(&harness);
        harness.get_by_label_contains("Codex · personal").click();
        harness.run_steps(3);
        harness.get_by_label("work · Codex").click();
        harness.run_steps(3);
        assert!(harness.query_all_by_label_contains("Codex · work").count() > 0);
        let unscrolled = harness.get_by_label_contains("Cursor · default").rect();
        scroll_quota_strip(&mut harness, &fixed, -150.0);
        let scrolled = harness.get_by_label_contains("Cursor · default").rect();
        assert!(
            scrolled.left() < unscrolled.left() - 50.0,
            "scrolled: {scrolled:?} {unscrolled:?}"
        );
        capture(&mut harness, "footer-scrolled");

        harness.state_mut().stats = None;
        harness.state_mut().outcome_unknown.clear();
        harness.run_steps(10);
        assert!(harness.query_all_by_label_contains("Codex · work").count() > 0);
        assert_eq!(
            harness
                .query_all_by_label_contains("Codex · personal")
                .count(),
            0,
            "the chosen profile stayed"
        );
        assert_eq!(
            harness.get_by_label_contains("Cursor · default").rect(),
            scrolled,
            "the offset stayed"
        );
    }

    // Given: the whole window at its smallest size, with every service's quota, both warnings, a
    //        long connection text, the machine bars and the cost of today
    // When: it is drawn, and the quota strip is scrolled sideways
    // Then: the footer is one row and the controls keep their places, as in the footer alone
    #[test]
    fn the_whole_window_at_its_smallest_size_keeps_one_footer_row() {
        let mut screen = screen(WINDOW);
        let actions = screen.settle();
        let quota_tag =
            actions
                .iter()
                .find_map(|action| match action {
                    Action::Feature(FeatureAction {
                        feature: FeatureId::Diagnostics,
                        tag,
                        request:
                            FeatureRequest::Query(Query::Diagnostics(
                                DiagnosticsQuery::GetProviderQuotas(_),
                            )),
                    }) => Some(*tag),
                    _ => None,
                })
                .expect("the quotas were asked");
        let (tag, operation) = todays_summary(actions);
        {
            let mut shared = screen.shared.lock().unwrap();
            shared.status = "Connection failed. ".repeat(30).trim().to_owned();
            shared
                .outcome_unknown
                .extend(["request-a", "request-b"].map(String::from));
            shared.features.reply(
                FeatureId::Diagnostics,
                quota_tag,
                FeatureReply::Query(Ok(QueryReply::Diagnostics(
                    DiagnosticsReply::ProviderQuotas(
                        workbench_protocol::namespaces::diagnostics::ProviderQuotas {
                            profiles: every_service(),
                        },
                    ),
                ))),
            );
            shared
                .features
                .reply(FeatureId::Diagnostics, tag, today(operation, 12_340_000));
            shared.features.event(&stats_event(machine()));
        }
        screen.harness.run_steps(4);
        let usage = screen.harness.get_by_label("$12.34 today").rect();
        let cpu = screen.harness.get_by_label("CPU").rect();
        let outcomes = screen
            .harness
            .get_by_label_contains("2 outcomes unknown")
            .rect();
        assert!(
            (usage.center().y - cpu.center().y).abs() < 8.0 && usage.bottom() > WINDOW.y - 40.0,
            "one footer row at the bottom: {usage:?} {cpu:?}"
        );
        assert!(usage.right() < outcomes.left() && outcomes.right() < cpu.left());
        let last = screen
            .harness
            .get_by_label("Neuralwatt gateway 7d remaining")
            .rect();
        assert!(
            last.right() > outcomes.left(),
            "out of reach before scrolling"
        );
        screen.capture("footer-window-start");
        screen.harness.hover_at(egui::pos2(
            (usage.right() + outcomes.left()) / 2.0,
            usage.center().y,
        ));
        screen.harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(-5000.0, 0.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        screen.harness.run_steps(30);
        let last = screen
            .harness
            .get_by_label("Neuralwatt gateway 7d remaining")
            .rect();
        assert!(
            last.left() >= usage.right() && last.right() <= outcomes.left(),
            "scrolled to the last service: {last:?}"
        );
        assert_eq!(
            screen.harness.get_by_label("$12.34 today").rect(),
            usage,
            "the controls did not move"
        );
        screen.harness.hover_at(egui::pos2(480.0, 250.0));
        screen.harness.run_steps(4);
        screen.capture("footer-window-end");
    }

    // Given: a narrow footer whose quota strip was scrolled to its last service
    // When: the window is made wider, so that the strip's end moves or it needs no scrolling, and
    //       then narrow again
    // Then: the strip shows the place that was reached, as if the width had not changed
    #[test]
    fn a_width_round_trip_gives_the_quota_strip_back_its_place() {
        let mut harness = harness(crowded(), WINDOW);
        harness.run_steps(4);
        let fixed = Fixed::read(&harness);
        scroll_quota_strip(&mut harness, &fixed, -5000.0);
        let last = || "Neuralwatt gateway 7d remaining";
        let reached = harness.get_by_label(last()).rect();

        for width in [1300.0, 3600.0, 1100.0, WINDOW.x] {
            harness.set_size(egui::vec2(width, WINDOW.y));
            harness.run_steps(10);
        }
        assert_eq!(
            harness.get_by_label(last()).rect(),
            reached,
            "back at the place reached"
        );
    }

    fn nudge(harness: &mut Harness<'_, Rig>, delta: f32) {
        harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(delta, 0.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
    }

    /// Where `label` sits from the left end of the quota strip, whatever the window's width.
    fn from_strip_start(harness: &Harness<'_, Rig>, label: &str) -> f32 {
        let usage = harness.get_by_label_contains("$12.34 today").rect();
        harness.get_by_label(label).rect().left() - usage.right()
    }

    // Given: a footer at a fixed width, the strip not at an end
    // When: the wheel turns by a quarter of a point a frame, 120 frames
    // Then: the strip moved by about 30 points (every bit of the input counts), and the fixed
    //       controls did not
    #[test]
    fn tiny_wheel_steps_at_a_fixed_width_all_count() {
        let mut harness = harness(crowded(), WINDOW);
        harness.run_steps(4);
        let fixed = Fixed::read(&harness);
        let service = "Cursor default 5h remaining";
        let start = from_strip_start(&harness, service);
        let y = fixed.usage.center().y;
        harness.hover_at(egui::pos2(
            (fixed.usage.right() + fixed.outcomes.left()) / 2.0,
            y,
        ));
        for _ in 0..120 {
            nudge(&mut harness, -0.25);
        }
        harness.run_steps(20);
        let moved = start - from_strip_start(&harness, service);
        assert!(
            (25.0..=35.0).contains(&moved),
            "120 steps of 0.25 moved the strip by {moved}"
        );
        for (was, is) in fixed.all().iter().zip(Fixed::read(&harness).all()) {
            assert_eq!(*was, is, "a fixed control stays where it was");
        }
    }

    // Given: a footer scrolled to its end
    // When: in the frame the window gets wider, the wheel also turns a little back, and the
    //       window is then made narrow again
    // Then: the strip is where that last move left it, not back at the old end
    #[test]
    fn a_small_move_in_the_frame_the_width_changes_is_kept() {
        let mut harness = harness(crowded(), WINDOW);
        harness.run_steps(4);
        let fixed = Fixed::read(&harness);
        let service = "Neuralwatt gateway 7d remaining";
        scroll_quota_strip(&mut harness, &fixed, -5000.0);
        let end = from_strip_start(&harness, service);

        harness.set_size(egui::vec2(1300.0, WINDOW.y));
        nudge(&mut harness, 0.25);
        harness.run_steps(10);
        let wide = from_strip_start(&harness, service);
        harness.set_size(WINDOW);
        harness.run_steps(10);
        let back = from_strip_start(&harness, service);
        assert!((back - wide).abs() < 0.5, "kept: {wide} then {back}");
        assert!(
            (back - end).abs() > 20.0,
            "not taken back to the old end: {end} then {back}"
        );
    }

    // Given: a footer scrolled part of the way
    // When: the window gets a width with a fraction, and then its first width again, with no
    //       input at all
    // Then: the strip is where it was
    #[test]
    fn a_fractional_width_round_trip_without_input_keeps_the_place() {
        let mut harness = harness(crowded(), WINDOW);
        harness.run_steps(4);
        let fixed = Fixed::read(&harness);
        let service = "Cursor default 5h remaining";
        scroll_quota_strip(&mut harness, &fixed, -150.0);
        let before = from_strip_start(&harness, service);
        for width in [1103.37, 977.91, WINDOW.x] {
            harness.set_size(egui::vec2(width, WINDOW.y));
            harness.run_steps(10);
        }
        let after = from_strip_start(&harness, service);
        assert!((after - before).abs() < 0.5, "{before} then {after}");
    }
}

// Given: each state of the mark at the right of "Report a problem…"
// When: ⚙ is opened and the entry is clicked
// Then: the entry shows its mark, and the click asks for the form whatever the mark says
#[test]
fn report_a_problem_is_a_settings_entry_with_a_mark_and_is_always_clickable() {
    use super::super::features::improvement::ReportMark;
    for mark in [
        ReportMark::Help,
        ReportMark::Off,
        ReportMark::NoGh,
        ReportMark::OldGh,
        ReportMark::SignIn,
    ] {
        let mut effects = Vec::new();
        {
            let outcome_unknown = std::collections::BTreeSet::new();
            let mut harness = egui_kittest::Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(1440.0, 600.0))
                .build_ui(|ui| {
                    crate::theme::install(ui.ctx());
                    shell::footer(
                        ui,
                        shell::FooterState {
                            quotas: &[],
                            stats: None,
                            today_cost: None,
                            status: "Connected",
                            status_detail: None,
                            connected: true,
                            outcome_unknown: &outcome_unknown,
                            unsupported: &[],
                            titles: &[],
                            placeholders: &[],
                            sides: Default::default(),
                            report_mark: mark,
                        },
                        &mut effects,
                    );
                });
            harness.run();
            harness.get_by_label("⚙").click();
            harness.run_steps(2);
            harness.get_by_label("Report a problem…").click();
            harness.run_steps(2);
        }
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, shell::Effect::ReportProblem)),
            "{mark:?}"
        );
    }
}
