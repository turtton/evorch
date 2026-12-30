//! The screens of the evidence: the real `CoreClientScreen`, drawn through its public API from
//! a synthetic fixture, at a fixed size and DPI with the Graphite theme.
//!
//! Nothing here reaches outside the process: the shared state is filled by hand, the
//! client queue is a channel this module reads itself, the Diff pane reads a fixture and
//! no terminal spawner is set. Every request the screen makes is either answered from the
//! fixture or refused; a request this module does not know fails the capture.

use std::sync::{Arc, Mutex};

use egui_kittest::{Harness, kittest::Queryable};
use gui::core_client::{
    CoreClientScreen, Shared,
    connection::Action,
    features::{FeatureAction, FeatureId, FeatureReply, FeatureRequest},
    local::LocalPanes,
};
use image::RgbaImage;
use serde_json::json;
use workbench_protocol::{
    events::UiEvent,
    handshake::Capability,
    ids::{ProjectId, RunId, ThreadId},
    namespaces::{
        ExecutionQuery, ExecutionReply, WorkspaceEvent, WorkspaceQuery, WorkspaceReply,
        artifacts::ArtifactsReply,
        conversation::{
            ComposingPreview, ConversationQuery, ConversationReply, PreparingTool,
            ReasoningPreview, ReminderPage, ThreadReminderSummary,
        },
        diagnostics::{
            DiagnosticsQuery, DiagnosticsReply, ProviderQuota, ProviderQuotas, QuotaProvider,
            QuotaState, QuotaWindow,
        },
        execution::{
            ThreadExecution,
            plan::{PlanProgress, PlanSummary},
            shell::{ShellJobState, ShellJobView, ShellOutput},
        },
        lifecycle::{LifecycleQuery, restart::RestartQuery},
        settings::{
            CredentialRef, ModelKind, ModelView, ProviderKind, ProviderView, SettingsQuery,
            SettingsReply, SettingsRevision, SettingsSnapshot,
        },
        workspace::{FamilyView, LineageType, ProjectAccessView, ThreadDetail, TrustLevel},
    },
    queries::{Query, QueryReply},
    views::{
        ApprovalView, CommittedMessage, Page, ProjectSummary, QuestionView, RunSummary,
        ThreadSummary,
    },
    wire::{ReceivedBytes, Revision},
};

pub const THEME: &str = "graphite";
pub const DPI: f32 = 1.0;
const WIDTH: f32 = 1440.0;
const HEIGHT: f32 = 900.0;
/// A frame cap for "the screen stopped asking to be redrawn".
const MAX_FRAMES: u64 = 64;

pub struct ScenarioSpec {
    pub id: &'static str,
    /// Drawn texts the screen must show before it is captured.
    pub required: &'static [&'static str],
}

pub const SCENARIOS: &[ScenarioSpec] = &[
    ScenarioSpec {
        id: "workspace-conversation",
        required: &[
            "Add project",
            "Collapse threads of evorch",
            "Message",
            "Reminders",
            "ログイン後のリダイレクトを修正",
            "work/gpt-5",
            "Codex · work · 64% 5h · 15% 7d",
        ],
    },
    ScenarioSpec {
        id: "long-transcript",
        required: &["Latest message in the long transcript", "Message"],
    },
    ScenarioSpec {
        id: "sidebar-categories",
        required: &[
            "Category Work",
            "Category Archive",
            "No projects \u{b7} drag one here",
        ],
    },
    ScenarioSpec {
        id: "attention",
        required: &["Tool approval needed", "Question for you", "Message"],
    },
    ScenarioSpec {
        id: "tool-calls",
        required: &["Failed", "Message"],
    },
    ScenarioSpec {
        id: "failed-auto-restart",
        required: &[
            "Failed \u{b7} restarted automatically",
            "Thread status: Failed, restarted automatically",
            "Stop",
        ],
    },
    ScenarioSpec {
        id: "failed-auto-restart-stopped",
        required: &["Failed", "Continue"],
    },
    ScenarioSpec {
        id: "shell-output",
        required: &["Shell output · job-1 · Running", SHELL_TAIL, "Message"],
    },
    ScenarioSpec {
        id: "branch-versions",
        required: &[
            "Branch from here",
            "Version 2/3",
            "Previous version",
            "Next version",
            "Branch point: history above is from “ログイン後のリダイレクトを修正”. This conversation continues below.",
        ],
    },
    ScenarioSpec {
        id: "settings-models",
        required: &["Add", "Refresh credentials", "ACCOUNT", "qwen3-coder"],
    },
    ScenarioSpec {
        id: "config-file-completion",
        required: &["config.toml", "log_dir", "log_level"],
    },
    ScenarioSpec {
        id: "config-file-include-notice",
        required: &["config.toml", INCLUDE_NOTICES[0], INCLUDE_NOTICES[1]],
    },
    ScenarioSpec {
        id: "conversation-composing",
        required: &[
            "Composing…",
            COMPOSING_TEXT,
            COMPOSING_REASONING,
            COMPOSING_ARGUMENTS,
        ],
    },
    ScenarioSpec {
        id: "core-lifecycle",
        required: &["Core", "Restart core…"],
    },
    ScenarioSpec {
        id: "core-lifecycle-stop",
        required: &["Core", "Confirm core stop"],
    },
    ScenarioSpec {
        id: "core-lifecycle-blocked",
        required: &[
            "Status: Waiting for a safe point (revision 4)",
            "Run run-1 is waiting for approval. Approve or deny it, or stop the run.",
        ],
    },
];

/// What the fixture's core says a running shell job has printed; one drawn text.
const SHELL_TAIL: &str =
    "Compiling auth v0.1.0\nCompiling session v0.1.0\nFinished `release` profile in 12.3s";
const SHELL_JOB_UID: &str = "uid-fixture";

fn page<T>(items: Vec<T>) -> Page<T> {
    Page {
        items,
        next_cursor: None,
        snapshot_revision: Revision(1),
    }
}

pub fn size() -> (u32, u32) {
    (WIDTH as u32, HEIGHT as u32)
}

// ---------------------------------------------------------------- fixture data

const PROJECTS: [(&str, &str, &str); 2] = [
    ("proj-1", "evorch", "/fixture/evorch"),
    ("proj-2", "website", "/fixture/website"),
];

struct Fixture {
    id: &'static str,
    project: &'static str,
    title: &'static str,
    state: &'static str,
    parent: Option<&'static str>,
    root_run: Option<&'static str>,
    pinned: bool,
    updated: u64,
}

const fn thread(id: &'static str, title: &'static str, updated: u64) -> Fixture {
    Fixture {
        id,
        project: "proj-1",
        title,
        state: "idle",
        parent: None,
        root_run: None,
        pinned: false,
        updated,
    }
}

/// `waiting`: the first thread waits on the user, as in the attention scenario.
fn threads(waiting: bool) -> Vec<Fixture> {
    vec![
        Fixture {
            state: if waiting { "waiting_for_user" } else { "idle" },
            root_run: Some("run-1"),
            ..thread("thr-1", "ログイン後のリダイレクトを修正", 1_793_799_134_000)
        },
        Fixture {
            pinned: true,
            ..thread("thr-2", "Refactor the storage writer", 1_793_799_000_000)
        },
        Fixture {
            parent: Some("thr-1"),
            ..thread("thr-3", "Try a session-scoped redirect", 1_793_799_120_000)
        },
        Fixture {
            project: "proj-2",
            ..thread("thr-4", "Landing page copy", 1_793_799_030_000)
        },
    ]
}

/// The other versions of the first turn of thr-1 (ADR 0045 E8): forks made from it.
fn branch_fixtures() -> Vec<Fixture> {
    vec![
        thread(
            "thr-b1",
            "リダイレクトをセッションに保存する案",
            1_793_799_140_000,
        ),
        thread("thr-b2", "next を検証してから使う案", 1_793_799_150_000),
    ]
}

fn view<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> T {
    serde_json::from_value(value).expect("the fixture is valid")
}

fn message(index: u64, role: &str, text: &str) -> CommittedMessage {
    tool_message(index, role, text, "succeeded")
}

fn tool_message(index: u64, role: &str, text: &str, status: &str) -> CommittedMessage {
    let tool = (role == "tool").then(|| {
        json!({
            "tool_name": "shell", "call_id": format!("call-{index}"),
            "input_summary": text.lines().next().unwrap_or(""), "status": status,
        })
    });
    view(json!({
        "thread": "thr-1", "run": "run-1", "index": index.to_string(), "role": role,
        "content": {"type": "inline", "payload": {"text": text}},
        "tool": tool,
    }))
}

fn project(id: &str, name: &str) -> ProjectSummary {
    view(json!({"id": id, "display_name": name, "thread_count": 2, "revision": "1"}))
}

fn detail(fixture: &Fixture) -> ThreadDetail {
    let id = |id: &str| ThreadId::new(id).expect("a fixture id");
    ThreadDetail {
        thread: id(fixture.id),
        project: ProjectId::new(fixture.project).expect("a fixture id"),
        title: fixture.title.into(),
        family: Some(id(fixture.parent.unwrap_or(fixture.id))),
        parent_thread: fixture.parent.map(id),
        lineage: fixture.parent.map(|_| LineageType::Fork),
        root_run: fixture
            .root_run
            .map(|run| RunId::new(run).expect("a fixture id")),
        active_root: None,
        model_choice: workbench_protocol::commands::ModelChoice::RoleDefault,
        chat_role: None,
        extra_read_dirs: Vec::new(),
        archived: false,
        pinned: fixture.pinned,
        revision: Revision(3),
        sandbox_review: None,
    }
}

fn populated(attention: bool) -> Shared {
    let mut shared = Shared::default();
    shared.connected = true;
    shared.status = "Connected".into();
    shared.capabilities = Capability::IMPLEMENTED.to_vec();
    let cache = &mut shared.cache;
    for (id, name, _) in PROJECTS {
        cache.projects.insert(id.into(), project(id, name));
    }
    for fixture in threads(attention) {
        let summary: ThreadSummary = view(json!({
            "id": fixture.id, "project": fixture.project, "title": fixture.title,
            "state": fixture.state, "lead_thread": null,
            "archived": false, "pinned": fixture.pinned,
            "tree": {"family": detail(&fixture).family, "parent_thread": detail(&fixture).parent_thread,
                "lineage": detail(&fixture).lineage, "root_run": fixture.root_run},
            "revision": "3", "updated_at": fixture.updated.to_string(),
        }));
        cache.threads.insert(fixture.id.into(), summary);
    }
    let phase = if attention {
        "waiting_for_user"
    } else {
        "done"
    };
    let run: RunSummary = view(json!({
        "id": "run-1", "thread": "thr-1", "role": "orchestrator", "phase": phase, "revision": "4",
    }));
    cache.runs.insert("run-1".into(), run);
    let closing = if attention {
        "`next` を使うように変更しました。テストを実行してよいか確認してください。"
    } else {
        "`next` を使うように変更し、テストもすべて成功しました。"
    };
    // Use the same entry point as a real reply so transcript rows have layout revisions.
    cache.history_page(
        "thr-1",
        page(vec![
            message(0, "user", "ログイン後のページが、`next` を指定しても `/home` になります。直してください。"),
            message(
                1,
                "assistant",
                "原因を調べます。次の2つのファイルを確認します。\n\n- `src/auth/login.rs`\n- `src/auth/session.rs`\n\n```rust\nfn after_login(next: Option<&str>) -> Redirect {\n    redirect_to(next.unwrap_or(\"/home\"))\n}\n```",
            ),
            message(2, "tool", "exit code: 0\nsrc/auth/login.rs:42: redirect_to(\"/home\")"),
            message(3, "tool", "--- a/src/auth/login.rs\n+++ b/src/auth/login.rs\n-redirect_to(\"/home\")\n+redirect_to(next.unwrap_or(\"/home\"))"),
            message(4, "assistant", closing),
        ]),
        false,
    );
    if attention {
        let question: QuestionView = view(json!({
            "id": "q-1",
            "requester": {"run": "run-1", "thread": "thr-1", "root_run": "run-1"},
            "target": {"type": "user"},
            "management_revision": "1", "routing_revision": "1", "blocking": true,
            "group": {"id": "qgroup-1", "title": "ログイン後の戻り先", "index": 0, "size": 1},
            "heading": "戻り先",
            "body": "不正な `next` は /home と / のどちらへ戻しますか。",
            "options": ["/home", "/"],
            "revision": "2",
            "sequence": "1",
            "raised_by": {"actor": "agent", "agent_run_id": "run-1", "surface": "none"},
        }));
        cache.questions.insert("q-1".into(), question);
        let approval: ApprovalView = view(json!({
            "id": "ap-1", "core_epoch": "7", "revision": "2", "thread": "thr-1", "run": "run-1",
            "tool_name": "shell", "summary": "cargo test -p auth", "summary_truncated": false,
            "input_bytes": "22", "state": "pending",
        }));
        cache.approvals.insert("ap-1".into(), approval);
    }
    shared
}

fn answer(
    query: &WorkspaceQuery,
    attention: bool,
    categories: bool,
) -> Result<WorkspaceReply, String> {
    Ok(match query {
        // The categories scenario: the second project in a category, an empty one after it.
        WorkspaceQuery::GetProjectLayout {} => {
            WorkspaceReply::ProjectLayout(Box::new(view(json!({
                "uncategorized": ["proj-2"],
                "categories": if categories {
                    json!([
                        {"id": "cat-work", "name": "Work", "projects": ["proj-1"]},
                        {"id": "cat-archive", "name": "Archive", "projects": []}
                    ])
                } else {
                    json!([])
                },
                "revision": "1",
            }))))
        }
        WorkspaceQuery::ListFamilies(_) => {
            let fixtures = threads(attention);
            let families = fixtures
                .iter()
                .filter(|t| t.parent.is_none())
                .map(|root| FamilyView {
                    key: ThreadId::new(root.id).expect("a fixture id"),
                    membership_epoch: 0,
                    members: fixtures
                        .iter()
                        .filter(|t| t.parent.unwrap_or(t.id) == root.id)
                        .count() as u32,
                    archived: false,
                    archived_at: None,
                    archive_revision: Revision(1),
                    pinned: root.pinned,
                    pin_revision: Revision(1),
                });
            WorkspaceReply::Families(page(families.collect()))
        }
        WorkspaceQuery::ListProjects(_) => WorkspaceReply::Projects(page(
            PROJECTS
                .iter()
                .map(|(id, name, _)| project(id, name))
                .collect(),
        )),
        WorkspaceQuery::GetThreadDetail(target) => {
            let fixture = threads(attention)
                .into_iter()
                .chain(branch_fixtures())
                .find(|t| t.id == target.thread.as_str())
                .ok_or_else(|| format!("no fixture thread {}", target.thread.as_str()))?;
            WorkspaceReply::ThreadDetail(Box::new(detail(&fixture)))
        }
        WorkspaceQuery::GetProjectAccess(target) => {
            let (id, name, root) = PROJECTS
                .iter()
                .find(|(id, ..)| *id == target.project.as_str())
                .ok_or_else(|| format!("no fixture project {}", target.project.as_str()))?;
            WorkspaceReply::ProjectAccess(Box::new(ProjectAccessView {
                project: ProjectId::new(*id).expect("a fixture id"),
                name: (*name).into(),
                root: (*root).into(),
                trust: TrustLevel::Approved,
                allowed_directories: Vec::new(),
                revision: Revision(1),
            }))
        }
        WorkspaceQuery::GetNewThreadDefaults(target) => WorkspaceReply::NewThreadDefaults(
            workbench_protocol::namespaces::workspace::NewThreadDefaults {
                project: target.project.clone(),
                sandbox_review: None,
            },
        ),
        WorkspaceQuery::ListSkills(_) => WorkspaceReply::Skills(Vec::new()),
        // No scenario opens the thread search, so the core finds nothing: an explicit
        // arm, not a wildcard that would answer queries the fixture does not know.
        WorkspaceQuery::SearchThreads(_) => WorkspaceReply::ThreadSearchResults(
            workbench_protocol::namespaces::workspace::ThreadSearchResults {
                hits: Vec::new(),
                next_cursor: None,
                index: None,
                title_scan_limited: false,
            },
        ),
        other => {
            return Err(format!(
                "the fixture does not answer the workspace query {other:?}"
            ));
        }
    })
}

const DOCUMENT: &str = r#"version = 3
[providers.local]
type = "openai-compatible"
base_url = "http://localhost:11434/v1"
api_key_env = "LOCAL_KEY"
models = ["qwen3-coder", "gpt-oss-20b"]
default_model = "qwen3-coder"
"#;

fn provider(
    name: &str,
    kind: ProviderKind,
    models: &[&str],
    credential: CredentialRef,
) -> ProviderView {
    let quota = matches!(
        kind,
        ProviderKind::OpenaiCodex
            | ProviderKind::AnthropicSubscription
            | ProviderKind::Cursor
            | ProviderKind::KimiSubscription
    );
    ProviderView {
        name: name.into(),
        kind,
        base_url: String::new(),
        credential,
        models: models
            .iter()
            .map(|id| ModelView {
                id: (*id).into(),
                enabled: true,
                kind: ModelKind::Chat,
                context_override: None,
            })
            .collect(),
        excluded_models: vec![],
        default_model: models[0].into(),
        show_quota: quota,
        quota_supported: quota,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
        supports_fast: false,
    }
}

/// Two Codex profiles (the footer picks the first) and one Claude profile.
fn quotas() -> ProviderQuotas {
    let quota = |profile: &str, provider, windows: [(&str, u16); 2]| ProviderQuota {
        hidden_from_status_bar: false,
        routing: None,
        profile: profile.into(),
        provider,
        state: QuotaState::Ready,
        fetched_at_ms: Some(1),
        windows: windows
            .into_iter()
            .map(|(label, remaining)| QuotaWindow {
                id: label.into(),
                label: label.into(),
                remaining_basis_points: Some(remaining),
                resets_at_ms: None,
                duration_seconds: None,
                usage_label: None,
            })
            .collect(),
        issue: None,
    };
    ProviderQuotas {
        profiles: vec![
            quota("work", QuotaProvider::Codex, [("5h", 6400), ("7d", 1500)]),
            quota(
                "personal",
                QuotaProvider::Codex,
                [("5h", 9000), ("7d", 8100)],
            ),
            quota("team", QuotaProvider::Claude, [("5h", 9000), ("7d", 3800)]),
        ],
    }
}

/// What the core says of the credentials of the three providers of the settings fixture.
fn credential_status() -> workbench_protocol::namespaces::auth::AuthStatus {
    use workbench_protocol::namespaces::auth::{
        AuthStatus, CredentialSlot, CredentialState, LoginMethod,
    };
    let keyring = |account: &str| CredentialRef::Keyring {
        service: "evorch".into(),
        account: account.into(),
    };
    let signed_in = CredentialState::Present {
        expires_at_unix: None,
    };
    AuthStatus {
        revision: Revision(1),
        slots: vec![
            CredentialSlot {
                sdk: None,
                profile: "local".into(),
                kind: ProviderKind::OpenaiCompatible,
                storage: CredentialRef::Env {
                    var: "LOCAL_KEY".into(),
                },
                state: CredentialState::Missing,
                login: None,
                fingerprint: None,
            },
            CredentialSlot {
                sdk: None,
                profile: "codex".into(),
                kind: ProviderKind::OpenaiCodex,
                storage: keyring("codex"),
                state: signed_in,
                login: Some(LoginMethod::Codex),
                fingerprint: None,
            },
            CredentialSlot {
                sdk: None,
                profile: "claude".into(),
                kind: ProviderKind::AnthropicSubscription,
                storage: keyring("claude"),
                state: signed_in,
                login: Some(LoginMethod::Claude),
                fingerprint: None,
            },
        ],
    }
}

/// What the Config file tab says about the files the include list leaves out or cannot find.
const INCLUDE_NOTICES: [&str; 2] = [
    "Add include = [\"config.d/*.toml\"] at the top of config.toml, before any [table] to read the 2 file(s) in config.d that are not read (10-work.toml, 20-tools.toml).",
    "Included file not found, so it is skipped: /home/user/dotfiles/evorch/work.toml",
];

fn settings_snapshot(include_notices: bool) -> SettingsSnapshot {
    let revision = SettingsRevision::new("a".repeat(64)).expect("a fixture revision");
    let keyring = |account: &str| CredentialRef::Keyring {
        service: "evorch".into(),
        account: account.into(),
    };
    SettingsSnapshot {
        include_notices: if include_notices {
            INCLUDE_NOTICES
                .iter()
                .map(|notice| (*notice).into())
                .collect()
        } else {
            Vec::new()
        },
        resident_sessions: None,
        revision: revision.clone(),
        applied_revision: Some(revision),
        apply_failure: None,
        document: DOCUMENT.into(),
        providers: vec![
            ProviderView {
                base_url: "http://localhost:11434/v1".into(),
                ..provider(
                    "local",
                    ProviderKind::OpenaiCompatible,
                    &["qwen3-coder", "gpt-oss-20b"],
                    CredentialRef::Env {
                        var: "LOCAL_KEY".into(),
                    },
                )
            },
            provider(
                "codex",
                ProviderKind::OpenaiCodex,
                &["gpt-5.3-codex", "gpt-5.2"],
                keyring("codex"),
            ),
            provider(
                "claude",
                ProviderKind::AnthropicSubscription,
                &["claude-sonnet-5-5"],
                keyring("claude"),
            ),
        ],
        problem: None,
        provider_templates: vec![],
    }
}

// ---------------------------------------------------------------- the screen

/// What a [`Responder`] says of a query.
pub enum Answered {
    /// The reply to send back.
    Reply(QueryReply),
    /// The question stays open, as the screen's own tests leave the reads of panes the shot does
    /// not show.
    Hold,
    /// Not this responder's: the scenario's own answer follows.
    Pass,
}

/// A fixture's own answers, asked before the scenario's default ones (the README shots).
pub trait Responder {
    /// # Errors
    /// A query this fixture must answer but cannot: the capture fails with the text.
    fn answer(&mut self, feature: FeatureId, query: &Query) -> Result<Answered, String>;

    /// The committed rows of a subagent's pane; empty when the fixture keeps none for it.
    ///
    /// # Errors
    /// A row of the fixture that cannot be turned into a message: the capture fails with the text.
    fn run_messages(&mut self, _run: &RunId) -> Result<Vec<CommittedMessage>, String> {
        Ok(Vec::new())
    }
}

pub struct Built {
    pub(super) harness: Harness<'static, CoreClientScreen>,
    pub(super) shared: Arc<Mutex<Shared>>,
    actions: tokio::sync::mpsc::Receiver<Action>,
    attention: bool,
    categories: bool,
    held_queries: usize,
    restart_blocked: Option<bool>,
    include_notices: bool,
    responder: Option<Box<dyn Responder>>,
}

fn action_name(action: &Action) -> String {
    match action {
        Action::CleanStop { .. } => "clean stop".into(),
        Action::Command { .. } => "command".into(),
        Action::History(thread, run, older) => {
            let run = run.as_ref().map(|(run, _)| run);
            format!("history of {} {run:?} older={older}", thread.as_str())
        }
        Action::Body(_) => "body".into(),
        Action::ApprovalInput(_) => "approval input".into(),
        Action::QuestionContext(..) => "question context".into(),
        Action::ReadClickTarget(_) => "click target read".into(),
        Action::Upload { .. } => "upload".into(),
        Action::Feature(action) => {
            format!("{:?} request", action.feature)
        }
        Action::Html(_) => "html read".into(),
        Action::Data(_) => "data".into(),
        Action::Receipts(_) => "receipts".into(),
        Action::ShellOutput { request, .. } => format!("shell output of {}", request.job_uid),
        Action::Update(_) => "update".into(),
        Action::Web(_) => "web outbox".into(),
        Action::Reconnect => "reconnect".into(),
        Action::Shutdown => "shutdown".into(),
    }
}

impl Built {
    fn new(attention: bool, thread: &str) -> Self {
        Self::with_parts(
            populated(attention),
            attention,
            ("proj-1", thread),
            (WIDTH, HEIGHT),
            DPI,
        )
    }

    /// The screen of `thread` over `shared`, drawn at `size` (logical points) and `dpi`.
    pub(super) fn with_parts(
        shared: Shared,
        attention: bool,
        (project, thread): (&str, &str),
        size: (f32, f32),
        dpi: f32,
    ) -> Self {
        let (tx, actions) = tokio::sync::mpsc::channel(256);
        let shared = Arc::new(Mutex::new(shared));
        let local = LocalPanes::new(Arc::new(gui::diff::FixtureDiffSource::empty()), None)
            .with_home("/fixture/home".into());
        let screen = CoreClientScreen::new(
            shared.clone(),
            tx,
            Some(ProjectId::new(project).expect("a fixture id")),
            Some(ThreadId::new(thread).expect("a fixture id")),
        )
        .with_local_panes(local);
        let harness = Harness::builder()
            // egui_dock 0.23 draws its separators as unnamed splitters.
            .with_accessibility_check(false)
            .allow_missing_glyphs()
            .with_size(egui::vec2(size.0, size.1))
            .with_pixels_per_point(dpi)
            .with_max_steps(MAX_FRAMES)
            .build_ui_state(|ui, screen: &mut CoreClientScreen| screen.ui(ui), screen);
        gui::theme::style::install_preset(&harness.ctx, gui::theme::style::ThemePreset::Graphite);
        Self {
            harness,
            shared,
            actions,
            attention,
            categories: false,
            held_queries: 0,
            restart_blocked: None,
            include_notices: false,
            responder: None,
        }
    }

    pub(super) fn set_responder(&mut self, responder: Box<dyn Responder>) {
        self.responder = Some(responder);
    }

    /// Enough stable text above the viewport to exercise offscreen reuse at capture time.
    fn show_long_transcript(&mut self) {
        const EARLIER_ROWS: u64 = 128;
        let mut history: Vec<_> = (0..EARLIER_ROWS)
            .map(|index| {
                let role = if index % 2 == 0 { "user" } else { "assistant" };
                message(index, role, &format!("Earlier message {}", index + 1))
            })
            .collect();
        history.push(message(
            EARLIER_ROWS,
            "user",
            "Latest message in the long transcript",
        ));
        self.shared
            .lock()
            .expect("the fixture is not poisoned")
            .cache
            .history_page("thr-1", page(history), false);
    }

    /// thr-1 whose root failed: after an automatic restart (`restarted`, so the core reports the
    /// execution and Stop is offered) or as a plain failure (Continue is offered).
    fn show_failed_root(&mut self, restarted: bool) {
        let mut shared = self.shared.lock().expect("the fixture is not poisoned");
        let run = shared
            .cache
            .runs
            .get_mut("run-1")
            .expect("the fixture has run-1");
        run.phase = workbench_protocol::views::RunPhase::Failed;
        run.automatic_wake_failure = restarted.then(|| RunId::new("run-1-restart").expect("an id"));
    }

    /// A first turn whose calls fold once the person writes again, and a second turn whose
    /// calls stay in sight with one that failed.
    fn show_tool_calls(&mut self) {
        let history = vec![
            message(0, "user", "ログイン処理の呼び出し箇所を調べてください。"),
            message(1, "assistant", "`redirect_to` の呼び出しを検索します。"),
            message(2, "tool", "rg redirect_to src/auth"),
            message(3, "tool", "sed -n 30,60p src/auth/login.rs"),
            message(4, "user", "テストも実行してください。"),
            message(5, "assistant", "テストを実行します。"),
            message(6, "tool", "cargo build -p auth"),
            tool_message(7, "tool", "cargo test -p auth", "failed"),
        ];
        self.shared
            .lock()
            .expect("the fixture is not poisoned")
            .cache
            .history_page("thr-1", page(history), false);
    }

    /// thr-1 with two completed turns and two forks of the first, the second of which is
    /// shown: the first turn it inherited, the branch point, and its own turn, each footer
    /// offering a branch and the versions of its turn.
    fn show_branch_versions(&mut self) {
        let row =
            |thread: &str, run: &str, index: u64, role: &str, text: &str, len: Option<u64>| {
                view::<CommittedMessage>(json!({
                    "thread": thread, "run": run, "index": index.to_string(), "role": role,
                    "content": {"type": "inline", "payload": {"text": text}},
                    "context_len": len.map(|len| len.to_string()),
                }))
            };
        let fork = |fixture: &Fixture| -> ThreadSummary {
            let record = detail(fixture);
            view(json!({
                "id": fixture.id, "project": fixture.project, "title": fixture.title,
                "state": fixture.state, "archived": record.archived, "pinned": record.pinned,
                "tree": {"family": record.family, "parent_thread": record.parent_thread,
                    "lineage": record.lineage, "root_run": record.root_run, "active_root": record.active_root},
                "branch_origin": {"parent_thread": "thr-1",
                    "point": {"source_run_id": "run-1", "context_len": "2"}},
                "revision": "3", "updated_at": "1793799140000",
            }))
        };
        let mut shared = self.shared.lock().expect("the fixture is not poisoned");
        let cache = &mut shared.cache;
        let parent = vec![
            row(
                "thr-1",
                "run-1",
                0,
                "user",
                "ログイン後のページが、`next` を指定しても `/home` になります。直してください。",
                None,
            ),
            row(
                "thr-1",
                "run-1",
                1,
                "assistant",
                "原因を調べます。ログイン処理が `next` を読んでいないようです。",
                None,
            ),
            row("thr-1", "run-1", 2, "turn_boundary", "", Some(2)),
            row(
                "thr-1",
                "run-1",
                3,
                "user",
                "`next` を使うように直してください。",
                None,
            ),
            row(
                "thr-1",
                "run-1",
                4,
                "assistant",
                "`next` を使うように変更しました。",
                None,
            ),
            row("thr-1", "run-1", 5, "turn_boundary", "", Some(5)),
        ];
        cache.history_page("thr-1", page(parent), false);
        for fixture in branch_fixtures() {
            cache.threads.insert(fixture.id.into(), fork(&fixture));
            cache.history_page(fixture.id, page(Vec::new()), false);
        }
        cache.runs.insert(
            "run-b1".into(),
            view(json!({
                "id": "run-b1", "thread": "thr-b1", "role": "orchestrator",
                "phase": "done", "revision": "4",
            })),
        );
        let own = vec![
            row(
                "thr-b1",
                "run-b1",
                0,
                "user",
                "セッションに保存する方法で直してください。",
                None,
            ),
            row(
                "thr-b1",
                "run-b1",
                1,
                "assistant",
                "リダイレクト先をセッションに保存し、ログイン後に読み出すようにしました。",
                None,
            ),
            row("thr-b1", "run-b1", 2, "turn_boundary", "", Some(4)),
        ];
        cache.history_page("thr-b1", page(own), false);
    }

    /// A call that started a shell job and went on without waiting for it, a later reply that
    /// folds the call's group, and the job still running: nothing is pressed, so the group is
    /// open and the call's card shows the job's output beside its own result.
    fn show_shell_output(&mut self) {
        let history = vec![
            message(0, "user", "ビルドを実行して、終わるまで待ってください。"),
            message(1, "assistant", "ビルドを開始します。"),
            message(2, "tool", "cargo build --release\nProcess running: job-1"),
            message(3, "assistant", "ビルドの完了を待っています。"),
        ];
        let job: ShellJobView = ShellJobView {
            thread: ThreadId::new("thr-1").expect("a fixture id"),
            run: RunId::new("run-1").expect("a fixture id"),
            job_uid: SHELL_JOB_UID.into(),
            handle: "job-1".into(),
            source_call_id: Some("call-2".into()),
            command: Some("cargo build --release".into()),
            state: ShellJobState::Running,
            exit_code: None,
            observed_seq: 0,
        };
        let mut shared = self.shared.lock().expect("the fixture is not poisoned");
        shared.cache.history_page("thr-1", page(history), false);
        shared.cache.shell_jobs.insert(job);
    }

    /// Runs frames and answers what the screen asks from the fixture until it asks nothing
    /// more and the workspace feature has what it needs.
    pub(super) fn settle(&mut self) -> Result<(), String> {
        let mut unknown: Vec<String> = Vec::new();
        for _ in 0..16 {
            self.harness.run_steps(1);
            let mut answered = false;
            while let Ok(action) = self.actions.try_recv() {
                if let Action::ShellOutput {
                    projection,
                    request,
                } = &action
                {
                    if request.job_uid != SHELL_JOB_UID || request.offset != 0 {
                        unknown.push(action_name(&action));
                        continue;
                    }
                    let output = ShellOutput {
                        thread: request.thread.clone(),
                        run: request.run.clone(),
                        job_uid: request.job_uid.clone(),
                        available_from: 0,
                        offset: 0,
                        chunk: SHELL_TAIL.into(),
                        output_end: SHELL_TAIL.len() as u64,
                    };
                    let key = gui::core_client::transcript_shell_output::key_of_request(request);
                    let mut shared = self
                        .shared
                        .lock()
                        .map_err(|_| "the shared state is poisoned".to_owned())?;
                    gui::core_client::transcript_shell_output::answer(
                        &mut shared,
                        *projection,
                        &key,
                        Ok(output),
                    );
                    answered = true;
                    continue;
                }
                // Every question card reads its group's context; these groups have no reports.
                if let Action::QuestionContext(_, group) = &action {
                    let context = workbench_protocol::views::QuestionGroupContextView {
                        group: group.clone(),
                        reports: Vec::new(),
                        unreadable_reports: 0,
                        refs: Vec::new(),
                        unreadable_refs: 0,
                        wake: None,
                    };
                    self.shared
                        .lock()
                        .map_err(|_| "the shared state is poisoned".to_owned())?
                        .cache
                        .question_contexts
                        .insert(
                            group.to_string(),
                            gui::core_client::cache::QuestionContext::Loaded(Box::new(context)),
                        );
                    answered = true;
                    continue;
                }
                // A fixture with its own responder gives a subagent pane what the responder
                // keeps for the run (its first page only); the pages of a thread are empty.
                if let (Action::History(thread, run, older), true) =
                    (&action, self.responder.is_some())
                {
                    let rows = match (run, self.responder.as_mut()) {
                        (Some((run, _)), Some(responder)) if !*older => {
                            responder.run_messages(run)?
                        }
                        _ => Vec::new(),
                    };
                    let mut shared = self
                        .shared
                        .lock()
                        .map_err(|_| "the shared state is poisoned".to_owned())?;
                    match run {
                        Some((run, _)) => {
                            shared
                                .cache
                                .run_history_page(run.as_str(), page(rows), *older);
                        }
                        None => {
                            shared
                                .cache
                                .history_page(thread.as_str(), page(Vec::new()), *older)
                        }
                    }
                    answered = true;
                    continue;
                }
                let Action::Feature(FeatureAction {
                    feature,
                    tag,
                    request,
                }) = action
                else {
                    unknown.push(action_name(&action));
                    continue;
                };
                if let FeatureRequest::Command(workbench_protocol::commands::Command::Auth(
                    workbench_protocol::namespaces::auth::AuthCommand::RefreshCredentials(refresh),
                )) = &request
                {
                    // The Providers section has the core read the providers again when it opens.
                    let ready = workbench_protocol::namespaces::auth::AuthOperationView {
                        operation: workbench_protocol::operation::OperationView {
                            operation_id: refresh.operation_id.clone(),
                            state: workbench_protocol::operation::OperationState::Ready,
                            revision: Revision(1),
                            result: None,
                        },
                        kind:
                            workbench_protocol::namespaces::auth::AuthOperationKind::RefreshStatus,
                        profile: None,
                        message: None,
                    };
                    self.shared
                        .lock()
                        .map_err(|_| "the shared state is poisoned".to_owned())?
                        .features
                        .reply(
                            feature,
                            tag,
                            FeatureReply::Command(Ok(
                                workbench_protocol::commands::CommandReply::with_result(
                                    workbench_protocol::commands::CommandResult::Auth(
                                        workbench_protocol::namespaces::auth::AuthResult::Operation(
                                            ready,
                                        ),
                                    ),
                                ),
                            )),
                        );
                    answered = true;
                    continue;
                }
                if let FeatureRequest::Command(workbench_protocol::commands::Command::Settings(
                    workbench_protocol::namespaces::settings::SettingsCommand::RefreshSettings(
                        refresh,
                    ),
                )) = &request
                {
                    // The Config file tab has the core read the file again when it opens; the
                    // file is the one the snapshot shows.
                    let ready = workbench_protocol::namespaces::settings::SettingsOperationView {
                        route_append: None,
                        operation: workbench_protocol::operation::OperationView {
                            operation_id: refresh.operation_id.clone(),
                            state: workbench_protocol::operation::OperationState::Ready,
                            revision: Revision(1),
                            result: None,
                        },
                        kind:
                            workbench_protocol::namespaces::settings::SettingsOperationKind::Refresh,
                        revision: None,
                        message: None,
                    };
                    self.shared
                        .lock()
                        .map_err(|_| "the shared state is poisoned".to_owned())?
                        .features
                        .reply(
                            feature,
                            tag,
                            FeatureReply::Command(Ok(
                                workbench_protocol::commands::CommandReply::with_result(
                                    workbench_protocol::commands::CommandResult::Settings(
                                        workbench_protocol::namespaces::settings::SettingsResult::Operation(
                                            ready,
                                        ),
                                    ),
                                ),
                            )),
                        );
                    answered = true;
                    continue;
                }
                if let (Some(responder), FeatureRequest::Query(query)) =
                    (self.responder.as_mut(), &request)
                {
                    match responder.answer(feature, query)? {
                        Answered::Reply(reply) => {
                            self.shared
                                .lock()
                                .map_err(|_| "the shared state is poisoned".to_owned())?
                                .features
                                .reply(feature, tag, FeatureReply::Query(Ok(reply)));
                            answered = true;
                            continue;
                        }
                        Answered::Hold => {
                            self.held_queries += 1;
                            continue;
                        }
                        Answered::Pass => {}
                    }
                }
                let reply = match (feature, request) {
                    (FeatureId::Workspace, FeatureRequest::Query(Query::Workspace(query))) => {
                        QueryReply::Workspace(answer(&query, self.attention, self.categories)?)
                    }
                    (
                        FeatureId::Restart,
                        FeatureRequest::Query(Query::Lifecycle(LifecycleQuery::Restart(query))),
                    ) if let Some(blocked) = self.restart_blocked => restart_reply(query, blocked)?,
                    (
                        _,
                        FeatureRequest::Query(Query::Settings(
                            SettingsQuery::GetSettingsSnapshot {},
                        )),
                    ) => QueryReply::Settings(SettingsReply::Settings(Box::new(
                        settings_snapshot(self.include_notices),
                    ))),
                    (
                        _,
                        FeatureRequest::Query(Query::Improvement(
                            workbench_protocol::namespaces::improvement::ImprovementQuery::GetIssueReporting(_),
                        )),
                    ) => QueryReply::Improvement(
                        workbench_protocol::namespaces::improvement::ImprovementReply::IssueReporting(
                            workbench_protocol::namespaces::improvement::submission::IssueReportingStatus {
                                reporting: Some(
                                    workbench_protocol::namespaces::improvement::submission::IssueReporting {
                                        mode: workbench_protocol::namespaces::improvement::submission::ReportingMode::Confirm,
                                        repository: "github.com/example/evorch".into(),
                                        settings_digest: "c".repeat(64),
                                    },
                                ),
                                gh: workbench_protocol::namespaces::improvement::submission::GhState::SignedIn {
                                    account: Some("octocat".into()),
                                },
                            },
                        ),
                    ),
                    (
                        _,
                        FeatureRequest::Query(Query::Settings(
                            SettingsQuery::GetFeatureSettings {},
                        )),
                    ) => QueryReply::Settings(SettingsReply::FeatureSettings(Box::new(
                        feature_settings(),
                    ))),
                    (
                        _,
                        FeatureRequest::Query(Query::Auth(
                            workbench_protocol::namespaces::auth::AuthQuery::GetCredentialStatus {},
                        )),
                    ) => QueryReply::Auth(workbench_protocol::namespaces::auth::AuthReply::Status(
                        credential_status(),
                    )),
                    (
                        _,
                        FeatureRequest::Query(Query::Settings(SettingsQuery::ModelChoices {
                            project,
                        })),
                    ) => {
                        use workbench_protocol::namespaces::settings::{
                            ProjectModelChoices, RoleModelChoice,
                        };
                        let role = RoleModelChoice {
                            model: "fixture/default".into(),
                            reasoning_effort: None,
                            daybreak: Default::default(),
                            speed: Default::default(),
                        };
                        QueryReply::Settings(SettingsReply::ModelChoices(ProjectModelChoices {
                            project,
                            profiles: Vec::new(),
                            worker: role.clone(),
                            orchestrator: role,
                        }))
                    }
                    (
                        _,
                        FeatureRequest::Query(Query::Settings(
                            SettingsQuery::GetProjectDiscordStatus { project },
                        )),
                    ) => QueryReply::Settings(SettingsReply::ProjectDiscordStatus(
                        workbench_protocol::namespaces::settings::ProjectDiscordStatus {
                            project,
                            revision: 1,
                            binding_status:
                                workbench_protocol::namespaces::settings::DiscordBindingStatus::NotConfigured,
                        },
                    )),
                    (
                        _,
                        FeatureRequest::Query(Query::Execution(
                            ExecutionQuery::GetThreadExecution(target),
                        )),
                    ) => QueryReply::Execution(ExecutionReply::ThreadExecution(Box::new(
                        ThreadExecution {
                            thread: target.thread,
                            root_run: Some(RunId::new("run-1").expect("a fixture id")),
                            goal: None,
                            ledger: None,
                            learning: Vec::new(),
                        },
                    ))),
                    (
                        FeatureId::Execution,
                        FeatureRequest::Query(Query::Execution(
                            ExecutionQuery::GetConversationPlan(target),
                        )),
                    ) => QueryReply::Execution(ExecutionReply::ConversationPlan(Box::new(
                        PlanSummary {
                            thread: target.thread,
                            plan_id: None,
                            revision: Revision(1),
                            progress: PlanProgress::default(),
                            updated_at_unix_ms: None,
                            lane_leaves: 0,
                        },
                    ))),
                    (
                        FeatureId::Execution,
                        FeatureRequest::Query(Query::Execution(ExecutionQuery::GetRun(target))),
                    ) if matches!(
                        (target.thread.as_str(), target.run.as_str()),
                        ("thr-1", "run-1") | ("thr-b1", "run-b1")
                    ) =>
                    {
                        let summary =
                            self.shared.lock().unwrap().cache.runs[target.run.as_str()].clone();
                        let live = target.run.as_str() == "run-1";
                        QueryReply::Execution(ExecutionReply::Run(Box::new(view(json!({
                            "summary": summary,
                            "name": "Root",
                            "model": live.then_some("work/gpt-5"),
                            "lifecycle": if live && self.attention { "active" } else { "terminal" },
                            "source": if live { "live" } else { "history_only" },
                            "child_count": 0,
                            "revision": "4",
                        })))))
                    }
                    (
                        FeatureId::Execution,
                        FeatureRequest::Query(Query::Execution(ExecutionQuery::ListRunDetails(_))),
                    ) => QueryReply::Execution(ExecutionReply::RunDetails(Page {
                        items: Vec::new(),
                        next_cursor: None,
                        snapshot_revision: Revision(1),
                    })),
                    (
                        FeatureId::Workspace,
                        FeatureRequest::Query(Query::Conversation(
                            ConversationQuery::ListReminders(target),
                        )),
                    ) => QueryReply::Conversation(ConversationReply::Reminders(ReminderPage {
                        summary: ThreadReminderSummary {
                            can_schedule: target.thread.as_str() == "thr-1",
                            ..Default::default()
                        },
                        default_zone: workbench_protocol::conversation::ReminderDefaultZone {
                            name: "UTC".into(),
                            origin: workbench_protocol::conversation::ReminderZoneOrigin::Host,
                        },
                        reminders: Page {
                            items: Vec::new(),
                            next_cursor: None,
                            snapshot_revision: Revision(1),
                        },
                    })),
                    // The sidebar looks the lanes of each row up by itself; the fixture has none
                    // and leaves the question open, as the screen's own tests do.
                    (FeatureId::Lanes, FeatureRequest::Query(_)) => {
                        self.held_queries += 1;
                        continue;
                    }
                    (_, FeatureRequest::Query(Query::Artifacts(_))) => {
                        QueryReply::Artifacts(ArtifactsReply::List {
                            artifacts: Vec::new(),
                            next: None,
                        })
                    }
                    // The footer shows the subscription quotas.
                    (
                        FeatureId::Diagnostics,
                        FeatureRequest::Query(Query::Diagnostics(
                            DiagnosticsQuery::GetProviderQuotas(_),
                        )),
                    ) => QueryReply::Diagnostics(DiagnosticsReply::ProviderQuotas(quotas())),
                    // Features of panes these screens do not show; their first reads stay open too.
                    (
                        _,
                        FeatureRequest::Query(
                            Query::Diagnostics(_) | Query::PullRequests(_) | Query::Evaluation(_),
                        ),
                    ) => {
                        self.held_queries += 1;
                        continue;
                    }
                    (feature, request) => {
                        unknown.push(format!("{feature:?} {request:?}"));
                        continue;
                    }
                };
                self.shared
                    .lock()
                    .map_err(|_| "the shared state is poisoned".to_owned())?
                    .features
                    .reply(feature, tag, FeatureReply::Query(Ok(reply)));
                answered = true;
            }
            let settled = self
                .shared
                .lock()
                .map_err(|_| "the shared state is poisoned".to_owned())?
                .features
                .workspace()
                .is_some_and(|workspace| workspace.settled());
            if !answered && settled {
                return if unknown.is_empty() {
                    Ok(())
                } else {
                    unknown.sort();
                    unknown.dedup();
                    Err(format!(
                        "the screen made requests the fixture does not answer:\n  {}",
                        unknown.join("\n  ")
                    ))
                };
            }
        }
        Err("the workspace feature kept asking".into())
    }

    pub(super) fn open_model_settings(&mut self) -> Result<(), String> {
        self.harness.get_by_label("⚙").click();
        self.harness.run_steps(2);
        match self.harness.query_by_label("Model Settings") {
            Some(item) => item.click(),
            None => self.harness.get_by_label_contains("Model Settings").click(),
        }
        self.harness.run_steps(2);
        self.settle()?;
        // The modal sizes itself over its first frames before it is complete.
        self.harness.run_steps(8);
        Ok(())
    }

    /// The Config file tab of a snapshot whose notices say what the include list leaves out.
    fn open_config_file_tab(&mut self) -> Result<(), String> {
        self.harness.get_by_label("⚙").click();
        self.harness.run_steps(2);
        self.harness.get_by_label_contains("Config file").click();
        self.harness.run_steps(2);
        self.settle()?;
        self.harness.run_steps(4);
        Ok(())
    }

    /// The Config file tab with a synthetic setting typed in: every colour of the editor, and the
    /// completions that open at `log_`.
    fn open_config_file_completion(&mut self) -> Result<(), String> {
        self.harness.get_by_label("⚙").click();
        self.harness.run_steps(2);
        self.harness.get_by_label_contains("Config file").click();
        self.harness.run_steps(2);
        self.settle()?;
        self.harness.run_steps(4);
        self.harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .focus();
        self.harness.run_steps(4);
        self.harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .type_text(
                "\n# Logging\n[diagnostics]\npersistence = \"warnings\"\nretain_terminal_task_progress = true\nlog_",
            );
        self.harness.run_steps(6);
        self.settle()
    }

    fn open_core_lifecycle(&mut self, blocked: bool) -> Result<(), String> {
        self.restart_blocked = Some(blocked);
        {
            let mut shared = self.shared.lock().unwrap();
            shared.capabilities.push(Capability::SafeRestart);
            shared.features.begin_session(&[], Vec::new());
        }
        self.harness.get_by_label("⚙").click();
        self.harness.run_steps(2);
        self.harness
            .get_by_label("Restart · Stop · Update…")
            .click();
        self.harness.run_steps(3);
        self.settle()
    }

    /// Every text and value the screen exposes to accessibility tools.
    pub fn texts(&self) -> Vec<String> {
        let found = std::cell::RefCell::new(Vec::new());
        let _ = self
            .harness
            .query_all_by(|node| {
                let mut found = found.borrow_mut();
                found.extend(node.label().map(|s| s.to_string()));
                found.extend(node.value().map(|s| s.to_string()));
                false
            })
            .count();
        let mut texts = found.into_inner();
        texts.sort();
        texts.dedup();
        texts
    }

    /// The screen is ready when it shows what the scenario is about, nothing it drew carries
    /// a path or setting of this process, and no frame asks to be drawn again at once.
    pub fn check_ready(&mut self, spec: &ScenarioSpec, forbidden: &[String]) -> Result<(), String> {
        self.harness
            .try_run()
            .map_err(|error| format!("{} keeps asking to be redrawn: {error}", spec.id))?;
        let texts = self.texts();
        for label in spec.required {
            if !texts.iter().any(|text| text == label) {
                return Err(format!("{} does not show {label:?}", spec.id));
            }
        }
        if let Some((text, needle)) = super::environment::find_leak(&texts, forbidden) {
            return Err(format!(
                "{} draws {text:?}, which contains {needle:?} of this process",
                spec.id
            ));
        }
        Ok(())
    }

    pub fn render(&mut self) -> Result<RgbaImage, String> {
        self.harness.render()
    }
}

/// The screen of `id`, settled and ready to be drawn or inspected.
pub fn build(id: &str, forbidden: &[String]) -> Result<Built, String> {
    let spec = SCENARIOS
        .iter()
        .find(|spec| spec.id == id)
        .ok_or_else(|| format!("unknown scenario {id:?}"))?;
    let thread = if id == "branch-versions" {
        "thr-b1"
    } else {
        "thr-1"
    };
    let mut built = Built::new(id == "attention", thread);
    built.categories = id == "sidebar-categories";
    if built.categories {
        // A change of the shared sidebar makes it list the projects and read their layout.
        built
            .shared
            .lock()
            .unwrap()
            .features
            .event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
                revision: Revision(2),
            }));
    }
    if id == "branch-versions" {
        built.show_branch_versions();
    }
    if id == "long-transcript" {
        built.show_long_transcript();
    }
    if id == "tool-calls" {
        built.show_tool_calls();
    }
    if matches!(id, "failed-auto-restart" | "failed-auto-restart-stopped") {
        built.show_failed_root(id == "failed-auto-restart");
    }
    if id == "shell-output" {
        built.show_shell_output();
    }
    if id == "config-file-include-notice" {
        built.include_notices = true;
    }
    if id == "conversation-composing" {
        set_composing_fixture(&mut built.shared.lock().unwrap());
    }
    built.settle()?;
    if id == "settings-models" {
        built.open_model_settings()?;
    }
    if id == "config-file-completion" {
        built.open_config_file_completion()?;
    }
    if id == "config-file-include-notice" {
        built.open_config_file_tab()?;
    }
    if matches!(
        id,
        "core-lifecycle" | "core-lifecycle-blocked" | "core-lifecycle-stop"
    ) {
        built.open_core_lifecycle(id == "core-lifecycle-blocked")?;
        if id == "core-lifecycle-stop" {
            built.harness.get_by_label("Stop tab").click_accesskit();
            built.harness.run_steps(3);
            built.settle()?;
        }
    }
    // No pointer: no hover highlight, no tooltip and no cursor drawn into the picture.
    built.harness.event(egui::Event::PointerGone);
    built.harness.run_steps(2);
    built.check_ready(spec, forbidden)?;
    Ok(built)
}

fn restart_reply(query: RestartQuery, blocked: bool) -> Result<QueryReply, String> {
    use workbench_protocol::{
        ids::RestartId,
        namespaces::lifecycle::{
            AdminId, LifecycleReply, RestartPhase,
            restart::{
                RestartBlocker, RestartBlockerKind, RestartManagementStatus, RestartReply,
                RestartStatus, RestartTarget, RestartTargets, ShellBlockers,
            },
        },
        wire::InstanceEpoch,
    };

    let core_epoch = InstanceEpoch(7);
    let reply = match query {
        RestartQuery::Targets => RestartReply::Targets(RestartTargets {
            core_epoch,
            revision: Revision(4),
            targets: vec![RestartTarget {
                id: AdminId::new("current").unwrap(),
                revision: Revision(1),
            }],
            truncated: false,
        }),
        RestartQuery::Status => RestartReply::Status(Box::new(RestartManagementStatus {
            audit: Default::default(),
            core_epoch,
            status: RestartStatus {
                restart_id: blocked.then(|| RestartId::new("restart-1").unwrap()),
                phase: if blocked {
                    RestartPhase::WaitingSafePoint
                } else {
                    RestartPhase::Running
                },
                revision: 4,
                blockers: if blocked {
                    vec![RestartBlocker {
                        run: RunId::new("run-1").unwrap(),
                        kind: RestartBlockerKind::ApprovalPending,
                    }]
                } else {
                    vec![]
                },
                blocker_total: u64::from(blocked),
                blocker_omitted: 0,
                active_producers: u64::from(blocked),
                cancel_reason: None,
            },
            diagnostic: None,
            resolving: None,
            refusal: None,
        })),
        RestartQuery::ShellBlockers => RestartReply::ShellBlockers(ShellBlockers {
            blockers: vec![],
            total: Revision(0),
            omitted: Revision(0),
        }),
        other => return Err(format!("the restart fixture does not answer {other:?}")),
    };
    Ok(QueryReply::Lifecycle(LifecycleReply::Restart(reply)))
}

const COMPOSING_TEXT: &str = "I’ll check how the redirect preserves the original destination.";
const COMPOSING_REASONING: &str = "The redirect target is read before the session is restored.";
const COMPOSING_ARGUMENTS: &str = "{\"path\":\"src/auth/redirect.rs\"";

fn set_composing_fixture(shared: &mut Shared) {
    shared.cache.replace_composing(
        ThreadId::new("thr-1").expect("a fixture id"),
        RunId::new("run-1").expect("a fixture id"),
        Some(ComposingPreview {
            text: Some(COMPOSING_TEXT.into()),
            reasoning: Some(ReasoningPreview {
                text: COMPOSING_REASONING.into(),
                truncated: false,
            }),
            tools: vec![PreparingTool {
                index: 0,
                call_id: Some("call-1".into()),
                name: "edit_file".into(),
                received_bytes: ReceivedBytes(COMPOSING_ARGUMENTS.len() as u64),
                arguments_tail: COMPOSING_ARGUMENTS.into(),
            }],
        }),
    );
}

/// The Features the fixture core runs: everything at its default, idle compaction off, so
/// Model Settings shows its usual sections.
fn feature_settings() -> workbench_protocol::namespaces::settings::FeatureSettingsView {
    use workbench_protocol::namespaces::settings::{
        BrowserFeature, FeatureSettingsView, FeatureValues, IdleCompactionFeature,
        PullRequestFeature, SettingsRevision, ThreadCleanupFeature,
    };
    let values = FeatureValues {
        pull_requests: PullRequestFeature {
            enabled: false,
            auto_fix_enabled: false,
            include_in_review: true,
            pending_poll_seconds: 30,
            stable_poll_seconds: 300,
            timeout_seconds: 30,
        },
        agent_web_tools: true,
        sandbox_escalation: Default::default(),
        browser: BrowserFeature {
            enabled: false,
            executable: None,
            max_pages: 8,
            max_tabs: 4,
            coordinate_actions: false,
        },
        thread_cleanup: ThreadCleanupFeature {
            auto_archive_after_days: 0,
            closed_lane_archive_after_days: 1,
            archived_delete_after_days: 0,
        },
        self_improvement: workbench_protocol::namespaces::settings::SelfImprovementFeature {
            enabled: false,
            boundary_learning: false,
            max_candidates: 200,
            daily_limit: 20,
        },
        issue_reporting:
            workbench_protocol::namespaces::improvement::submission::ReportingMode::Confirm,
        idle_compaction: IdleCompactionFeature {
            enabled: false,
            threshold_percent: 40,
            compaction_enabled: true,
            providers: Vec::new(),
        },
        web_access: workbench_protocol::namespaces::settings::WebAccessFeature {
            enabled: false,
            port: 7878,
            allowed_hosts: Some(Vec::new()),
            allowed_hosts_count: 0,
            allowed_origins_count: 0,
        },
        run_js: workbench_protocol::namespaces::settings::RunJsFeature {
            enabled: false,
            scopes: Some(vec!["worker:wide".into(), "worker:focused".into()]),
            scopes_count: 2,
        },
    };
    FeatureSettingsView {
        revision: SettingsRevision::new("a".repeat(64)).expect("a fixture revision"),
        saved: values.clone(),
        running: values,
        restart_pending: Vec::new(),
        idle_defaults: Vec::new(),
        problem: None,
        web_access: None,
        run_js: run_js_options(),
    }
}

/// What the fixture core offers run_js to: the capable roles with their listed categories.
fn run_js_options() -> workbench_protocol::namespaces::settings::RunJsOptions {
    use workbench_protocol::namespaces::settings::{RunJsOptions, RunJsRoleOption};
    let role = |role: &str, categories: &[&str]| RunJsRoleOption {
        role: role.into(),
        categories: categories.iter().map(|c| (*c).to_owned()).collect(),
    };
    RunJsOptions {
        available: true,
        roles: vec![
            role(
                "worker",
                &[
                    "quick",
                    "wide",
                    "focused",
                    "module-fix",
                    "visual",
                    "writing",
                    "research",
                ],
            ),
            role("reviewer", &["plan-review"]),
            role("explorer", &[]),
            role("web_researcher", &[]),
            role("planner", &[]),
            role("advisor", &["requirements", "optimization"]),
        ],
    }
}
