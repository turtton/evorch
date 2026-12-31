//! A real cluster core (C) for the federation tests: the product `evorch-core` as a subprocess
//! with a project registered and a loopback mock provider behind it, reached through the real
//! relay (`evorch-core connect-stdio`) and, from the lead's side, through a `kubectl` that is a
//! script. Whatever C writes it writes through its own lane tools and runtime; its database is
//! opened read-only here, except by the one test that runs the production open transaction on a
//! stopped core to leave the state a stop before the lane's start would.
#![allow(dead_code)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::io::{AsyncBufReadExt, BufReader};
use workbench_client::{ClientConfig, UnixTransport, WorkbenchClient};
use workbench_protocol::handshake::BuildInfo;
use workbench_protocol::ids::ClientId;

/// The project id C registers, and the one the lead's config maps its project to.
pub const REMOTE_PROJECT: &str = "remote-project";

/// The `config.toml` of a cluster core whose workers use the mock provider at `base_url`.
pub fn cluster_config(base_url: &str) -> String {
    format!(
        r#"
[core]
idle_grace_secs = 3600
[federation]
accept_peers = true
[providers.local]
type = "openai-compatible"
api_protocol = "openai-completions"
base_url = "{base_url}"
api_key_env = "B3_TEST_KEY"
models = ["mock-model"]
default_model = "mock-model"
[[routing.routes.worker]]
profile = "local"
[[routing.routes.orchestrator]]
profile = "local"
"#
    )
}

/// A `config.toml` with federation on and no provider at all: a worker cannot be admitted.
pub fn cluster_config_without_provider() -> String {
    "[core]\nidle_grace_secs = 3600\n[federation]\naccept_peers = true\n".to_owned()
}

pub struct RealCluster {
    pub dir: test_socket_dir::SplitDir,
    pub root: PathBuf,
    pub project: PathBuf,
    child: Option<tokio::process::Child>,
}

impl RealCluster {
    /// Start a cluster core on a fresh directory.
    pub async fn start(config: &str) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let project = root.join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(root.join("config.toml"), config).unwrap();
        let cache = root.join("cache/evorch");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::copy(
            test_support::model_catalog_dir().join("models-dev.json"),
            cache.join("models-dev.json"),
        )
        .unwrap();
        let mut sidebar = workspace_state::SidebarState::default();
        sidebar
            .add_project(
                workspace_state::ProjectId::new(REMOTE_PROJECT),
                "cluster project",
                &project,
            )
            .unwrap();
        sidebar.projects[0].trust = workspace_state::TrustState::Approved;
        std::fs::write(
            root.join("sidebar.json"),
            serde_json::to_vec(&sidebar).unwrap(),
        )
        .unwrap();
        let mut cluster = Self {
            dir,
            root,
            project,
            child: None,
        };
        cluster.spawn().await;
        cluster
    }

    /// The environment a core of this cluster and its relays run with.
    pub fn env(&self) -> Vec<(&'static str, std::ffi::OsString)> {
        vec![
            ("HOME", self.root.clone().into()),
            ("XDG_STATE_HOME", self.dir.sockets().join("state").into()),
            ("XDG_RUNTIME_DIR", self.dir.sockets().into()),
            ("XDG_CACHE_HOME", self.root.join("cache").into()),
            (
                "DBUS_SESSION_BUS_ADDRESS",
                test_support::absent_user_bus(self.dir.sockets()).into(),
            ),
            ("B3_TEST_KEY", "offline-key".into()),
        ]
    }

    async fn spawn(&mut self) {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_evorch-core"))
            .args(["--config-dir", self.root.to_str().unwrap(), "--foreground"])
            .envs(self.env())
            .current_dir(&self.project)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let ready: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().expect("readiness line"))
                .unwrap();
        assert_eq!(ready["status"], "ready", "{ready}");
        // Keep draining so the core never blocks on a full pipe.
        tokio::spawn(async move { while lines.next_line().await.ok().flatten().is_some() {} });
        self.child = Some(child);
    }

    /// Stop the core as a service manager would, and wait for it to end.
    pub async fn stop(&mut self) {
        let mut child = self.child.take().expect("the cluster core is running");
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(child.id().unwrap() as i32).unwrap(),
            rustix::process::Signal::TERM,
        )
        .unwrap();
        assert!(child.wait().await.unwrap().success());
    }

    /// Kill the core without a goodbye.
    pub async fn kill(&mut self) {
        let mut child = self.child.take().expect("the cluster core is running");
        child.kill().await.unwrap();
    }

    /// Start the core again on the same directories, with `config` if given.
    pub async fn restart(&mut self, config: Option<&str>) {
        if self.child.is_some() {
            self.stop().await;
        }
        if let Some(config) = config {
            std::fs::write(self.root.join("config.toml"), config).unwrap();
        }
        self.spawn().await;
    }

    /// A Human client of the cluster core, as its desktop would connect.
    pub async fn human(&self) -> WorkbenchClient {
        let identity = evorch_core::instance::ConfigIdentity::new(&self.root).unwrap();
        let socket = match identity.read_record().unwrap() {
            Some(record) => record.socket,
            None => identity.default_socket().unwrap(),
        };
        WorkbenchClient::connect(
            UnixTransport::connect(&socket).await.unwrap(),
            ClientConfig::new(
                ClientId::new("cluster-desktop").unwrap(),
                BuildInfo {
                    name: "test".into(),
                    version: "1".into(),
                    revision: None,
                },
            ),
        )
        .await
        .unwrap()
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open_with_flags(
            self.root.join("evorch-events.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
    }

    /// The cluster's journal rows for every peer, `(seq, notice id, kind, terminal)`, read from
    /// its database without going through the core.
    pub fn journal(&self) -> Vec<(i64, String, String, bool)> {
        let conn = self.db();
        let mut statement = conn
            .prepare(
                "SELECT seq,notice_id,kind,terminal FROM federation_journal ORDER BY peer_id,seq",
            )
            .unwrap();
        statement
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// The cluster's lane (there is one in these tests): its ledger id and root run.
    pub fn lanes(&self) -> Vec<String> {
        let conn = self.db();
        let mut statement = conn
            .prepare("SELECT lane_id FROM lanes ORDER BY lane_id")
            .unwrap();
        statement
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

/// A `kubectl` that is a script: it records the argv it was given, one line per call, and runs
/// the relay of `cluster` as the command after `--`, as `kubectl exec` would in the pod.
/// Returns the directory to put at the front of `PATH` and the file the argv is recorded in.
pub fn fake_kubectl(into: &Path, cluster: &RealCluster) -> (PathBuf, PathBuf) {
    let bin = into.join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = into.join("kubectl-argv.log");
    let mut script = String::from("#!/bin/sh\n");
    script.push_str(&format!("printf '%s\\n' \"$*\" >> '{}'\n", log.display()));
    for (name, value) in cluster.env() {
        script.push_str(&format!(
            "export {name}='{}'\n",
            value.to_string_lossy().replace('\'', "'\\''")
        ));
    }
    script.push_str("while [ \"$1\" != \"--\" ]; do shift; done\nshift\nshift\n");
    script.push_str(&format!(
        "exec '{}' \"$@\"\n",
        env!("CARGO_BIN_EXE_evorch-core")
    ));
    let path = bin.join("kubectl");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

impl RealCluster {
    /// How many closes the cluster's ledger holds.
    pub fn closes(&self) -> i64 {
        self.db()
            .query_row("SELECT COUNT(*) FROM lane_closes", [], |r| r.get(0))
            .unwrap()
    }
}

impl RealCluster {
    /// The thread of the cluster's one lane, where its user types.
    pub fn lane_thread(&self) -> String {
        self.db()
            .query_row(
                "SELECT thread_id FROM lanes ORDER BY lane_id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// Type `text` into the lane's thread as the cluster's user does.
    pub async fn human_input(&self, client: &WorkbenchClient, submission: &str, text: &str) {
        use workbench_client::ClientError;
        use workbench_protocol::commands::{Command, ComposerRole, SendChat};
        use workbench_protocol::errors::{ErrorCode, RetryAdvice};
        use workbench_protocol::ids::{ProjectId, SubmissionId, ThreadId};
        use workbench_protocol::namespaces::ConversationCommand;
        let command = Command::Conversation(ConversationCommand::SendChat(SendChat {
            project: ProjectId::new(REMOTE_PROJECT).unwrap(),
            thread: ThreadId::new(self.lane_thread()).unwrap(),
            submission_id: SubmissionId::new(submission).unwrap(),
            composer_role: ComposerRole::Worker,
            text: text.into(),
            skills: Vec::new(),
            attachments: Vec::new(),
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        }));
        loop {
            match client.command(command.clone()).await {
                Ok(_) => return,
                // Registration and model selection can both lose the sidebar lock
                // before admission. Neither code alone identifies that contention.
                Err(ClientError::Server(error))
                    if error.retry == RetryAdvice::SameRequest
                        && matches!(
                            (error.code, error.message.as_str()),
                            (
                                ErrorCode::Busy,
                                "the shared sidebar is being saved; send again"
                            ) | (
                                ErrorCode::StorageUnavailable,
                                "workspace: the shared sidebar is locked by another process"
                            )
                        ) => {}
                Err(error) => panic!("send {submission}: {error:?}"),
            }
            // Wait for the holder, not a sidebar update (readers lock too).
            // Drop our lock before resubmitting the same chat and submission id.
            let path = self.root.join("sidebar.json.lock");
            tokio::task::spawn_blocking(move || std::fs::File::open(path)?.lock_shared())
                .await
                .unwrap()
                .unwrap();
        }
    }
}

impl RealCluster {
    /// The cluster's user ends its one lane from the close dialog, naming the Ready `ready_seq`
    /// and the revisions the dialog read.
    pub async fn close_by_person(&self, client: &WorkbenchClient, ready_seq: u64, note: &str) {
        use workbench_protocol::commands::Command;
        use workbench_protocol::lane_attention::LaneId;
        use workbench_protocol::lane_management::{CloseLane, HumanLaneCloseKind};
        use workbench_protocol::namespaces::{LanesCommand, LanesQuery, LanesReply};
        use workbench_protocol::queries::{Query, QueryReply};
        use workbench_protocol::wire::Sequence;
        let lane_id = LaneId::new(self.lanes()[0].clone()).unwrap();
        let reply = client
            .query(Query::Lanes(LanesQuery::GetLaneClosePreview {
                lane_id: lane_id.clone(),
            }))
            .await
            .unwrap();
        let QueryReply::Lanes(LanesReply::LaneClosePreview(preview)) = reply else {
            panic!("expected a close preview");
        };
        client
            .command(Command::Lanes(LanesCommand::CloseLane(CloseLane {
                lane_id,
                kind: HumanLaneCloseKind::Complete,
                ready_seq: Some(Sequence(ready_seq)),
                expected_management_revision: preview.management_revision,
                expected_request_revision: preview.request_revision,
                note: note.into(),
            })))
            .await
            .unwrap();
    }
}

impl RealCluster {
    /// How many times the cluster applied the operation `op_id` (its stored results).
    pub fn applied_ops(&self, op_id: &str) -> i64 {
        self.db()
            .query_row(
                "SELECT COUNT(*) FROM federation_ops WHERE op_id=?1",
                [op_id],
                |r| r.get(0),
            )
            .unwrap()
    }
}

impl RealCluster {
    /// The questions the cluster's user is asked and has not answered, as its desktop lists them.
    pub async fn user_questions(
        &self,
        client: &WorkbenchClient,
    ) -> Vec<workbench_protocol::views::QuestionView> {
        use workbench_protocol::namespaces::{QuestionsQuery, QuestionsReply};
        use workbench_protocol::queries::{PendingQuery, Query, QueryReply};
        let reply = client
            .query(Query::Questions(QuestionsQuery::ListQuestions(
                PendingQuery {
                    thread: None,
                    pending_only: true,
                    page: Default::default(),
                },
            )))
            .await
            .unwrap();
        let QueryReply::Questions(QuestionsReply::Questions(page)) = reply else {
            panic!("expected a question list");
        };
        page.items
    }

    /// The cluster's user answers one whole group, `(question, answer)` for each member.
    pub async fn user_answers(
        &self,
        client: &WorkbenchClient,
        group: &str,
        answers: &[(&workbench_protocol::views::QuestionView, &str)],
    ) {
        use workbench_protocol::commands::{AnswerUserQuestionGroup, Command, QuestionGroupAnswer};
        use workbench_protocol::ids::{QuestionGroupId, ThreadId};
        use workbench_protocol::namespaces::QuestionsCommand;
        client
            .command(Command::Questions(
                QuestionsCommand::AnswerUserQuestionGroup(AnswerUserQuestionGroup {
                    thread: ThreadId::new(self.lane_thread()).unwrap(),
                    group_id: QuestionGroupId::new(group).unwrap(),
                    answers: answers
                        .iter()
                        .map(|(q, text)| QuestionGroupAnswer {
                            question_id: q.id.clone(),
                            question_revision: q.revision,
                            answer: (*text).into(),
                        })
                        .collect(),
                }),
            ))
            .await
            .unwrap();
    }
}

/// What the link sent to the cluster, request by request, and a reply to lose.
#[derive(Clone, Default)]
pub struct Tap {
    /// Every request that left the link, as the JSON it is on the wire: its kind and its fields.
    pub sent: std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
    /// When set, the next `close_lane` is applied by the cluster and its reply is lost.
    pub lose_close_reply: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Tap {
    pub fn requests(&self, kind: &str) -> Vec<serde_json::Value> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k == kind)
            .map(|(_, v)| v.clone())
            .collect()
    }
}

/// The production connector with its links wrapped to record what they send, and to lose the
/// reply of a close the real cluster core has applied.
pub struct TapConnector {
    inner: evorch_core::federation::connector::CommandConnector,
    tap: Tap,
}

impl TapConnector {
    pub fn new(kubectl: PathBuf, tap: Tap) -> Self {
        Self {
            inner: evorch_core::federation::connector::CommandConnector::with_kubectl(kubectl),
            tap,
        }
    }
}

#[async_trait::async_trait]
impl evorch_core::federation::connector::FederationConnector for TapConnector {
    async fn connect(
        &self,
        cluster: &config::FederationCluster,
    ) -> Result<
        Box<dyn evorch_core::federation::connector::ClusterLink>,
        evorch_core::federation::connector::LinkError,
    > {
        Ok(Box::new(TapLink {
            inner: self.inner.connect(cluster).await?,
            tap: self.tap.clone(),
        }))
    }
}

struct TapLink {
    inner: Box<dyn evorch_core::federation::connector::ClusterLink>,
    tap: Tap,
}

impl TapLink {
    fn note(&self, kind: &str, request: &impl serde::Serialize) {
        self.tap
            .sent
            .lock()
            .unwrap()
            .push((kind.to_owned(), serde_json::to_value(request).unwrap()));
    }
}

#[async_trait::async_trait]
impl evorch_core::federation::connector::ClusterLink for TapLink {
    async fn register(
        &mut self,
        peer_id: &str,
    ) -> Result<
        workbench_protocol::namespaces::federation::PeerRegistered,
        evorch_core::federation::connector::LinkError,
    > {
        self.note("register", &serde_json::json!({"peer_id": peer_id}));
        self.inner.register(peer_id).await
    }

    async fn operate(
        &mut self,
        command: workbench_protocol::namespaces::federation::FederationCommand,
    ) -> Result<
        workbench_protocol::namespaces::federation::FederationOpResult,
        evorch_core::federation::connector::LinkError,
    > {
        use workbench_protocol::namespaces::federation::FederationCommand;
        let (kind, is_close) = match &command {
            FederationCommand::RegisterPeer(_) => ("register_peer", false),
            FederationCommand::OpenRemoteLane(_) => ("open_lane", false),
            FederationCommand::SendRemoteInstruction(_) => ("send_instruction", false),
            FederationCommand::CloseRemoteLane(_) => ("close_lane", true),
            FederationCommand::AnswerRemoteGroup(_) => ("answer_group", false),
        };
        self.note(kind, &command);
        let result = self.inner.operate(command).await;
        if is_close
            && result.is_ok()
            && self
                .tap
                .lose_close_reply
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(evorch_core::federation::connector::LinkError::Unreachable(
                "the reply was lost".into(),
            ));
        }
        result
    }

    async fn fetch(
        &mut self,
        query: workbench_protocol::namespaces::federation::FetchJournal,
    ) -> Result<
        workbench_protocol::namespaces::federation::JournalPage,
        evorch_core::federation::connector::LinkError,
    > {
        self.note("fetch_journal", &query);
        self.inner.fetch(query).await
    }

    async fn states(
        &mut self,
        query: workbench_protocol::namespaces::federation::GetLaneStates,
    ) -> Result<
        workbench_protocol::namespaces::federation::LaneStatesPage,
        evorch_core::federation::connector::LinkError,
    > {
        self.note("get_lane_states", &query);
        self.inner.states(query).await
    }

    async fn questions(
        &mut self,
        query: workbench_protocol::namespaces::federation::ListLeadQuestions,
    ) -> Result<
        workbench_protocol::namespaces::federation::LeadQuestionsPage,
        evorch_core::federation::connector::LinkError,
    > {
        self.note("list_lead_questions", &query);
        self.inner.questions(query).await
    }
}

impl RealCluster {
    /// The close ids the cluster's ledger holds.
    pub fn close_ids(&self) -> Vec<String> {
        let conn = self.db();
        let mut statement = conn
            .prepare("SELECT close_id FROM lane_closes ORDER BY close_id")
            .unwrap();
        statement
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// The result the cluster stored for the operation `op_id`, which it returns to a retry.
    pub fn stored_result(&self, op_id: &str) -> Option<String> {
        self.db()
            .query_row(
                "SELECT result_json FROM federation_ops WHERE op_id=?1",
                [op_id],
                |r| r.get(0),
            )
            .ok()
    }
}
