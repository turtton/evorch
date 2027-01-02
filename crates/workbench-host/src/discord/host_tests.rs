//! The Discord host of a core against a mock Discord on the loopback interface (ADR 0047
//! §1-4, D-04, D-08, D-09). Nothing here reaches a real host, a real token or a real
//! keyring: the connector is the loopback one, the runtime has no model and no tools, and
//! the owner's configuration, the sidebar and the thread rows are files and rows in a
//! temporary directory.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use config::{DiscordConfig, IntakeGeneration};
use event_bus::EventBus;
use runtime::discord_tools::{CallerLive, DiscordCaller, DiscordToolAnswer, DiscordToolSink};
use runtime::{AgentInvocationContext, AgentModel, AgentRuntime, RunId, RunStore};
use serde_json::{Value, json};
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};
use workspace_state::{
    ProjectId, ProjectRecord, SidebarDocument, SidebarState, SidebarStore, ThreadId, ThreadRecord,
};

use super::adapter::DiscordAdapter;
use super::adapter_tests::{
    HISTORY, TOKEN, VIEW, mount_guild_access, mount_guild_access_over, mount_json,
};
use super::credential::BotToken;
use super::host::{
    ConnectFailure, Connected, Connector, CredentialDigest, DiscordHost, DiscordHostParts,
    digest_of,
};
use super::reply::{Clock, ReplyStatus};
use sandbox::approval::{ApprovalDecision, ApprovalProvenance, ApprovalRegistry};

const API: &str = "/api/v10";
const THREAD: &str = "thread-intake";
const BODY: &str = "CHANNEL-BODY-MARKER";
const REPLY: &str = "REPLY-TEXT-MARKER";

struct NoModel;

#[async_trait::async_trait]
impl AgentModel for NoModel {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        unreachable!("the Discord host does not call a model")
    }

    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "unused".into()
    }
}

struct Time(AtomicI64);

impl Clock for Time {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// What the production guard does with the keyring, against the test's flags: it reads them
/// afresh at every request and can be held at an exact request of the connection.
pub(super) struct TestGuard {
    gone: Arc<Mutex<bool>>,
    refuse: Arc<Mutex<bool>>,
    pub(super) calls: std::sync::atomic::AtomicUsize,
    block_at: Mutex<Option<usize>>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl TestGuard {
    /// Hold the check of the `n`-th request (counted over the whole guard) until released.
    pub(super) fn block_at(&self, n: usize) {
        *self.block_at.lock().unwrap() = Some(n);
    }
}

#[async_trait::async_trait]
impl super::rest::CredentialGuard for TestGuard {
    async fn holds(&self) -> bool {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let blocked = {
            let mut at = self.block_at.lock().unwrap();
            (*at == Some(n)).then(|| at.take())
        };
        if blocked.is_some() {
            self.entered.notify_one();
            self.release.notified().await;
        }
        !*self.gone.lock().unwrap() && !*self.refuse.lock().unwrap()
    }
}

/// Connects to the mock, or fails the way the keyring does.
struct Loopback {
    origin: String,
    refuse: Arc<Mutex<bool>>,
    guard: Arc<TestGuard>,
    /// The keyring entry is gone after the connection was made.
    gone: Arc<Mutex<bool>>,
    connects: Arc<Mutex<usize>>,
}

#[async_trait::async_trait]
impl Connector for Loopback {
    async fn credential(
        &self,
        _: &config::DiscordBinding,
    ) -> Result<CredentialDigest, ConnectFailure> {
        if *self.refuse.lock().unwrap() || *self.gone.lock().unwrap() {
            return Err(ConnectFailure::Credential(
                super::credential::CredentialFailure::Missing,
            ));
        }
        Ok(digest_of(&BotToken::for_test(TOKEN)))
    }

    async fn connect(&self, binding: &config::DiscordBinding) -> Result<Connected, ConnectFailure> {
        *self.connects.lock().unwrap() += 1;
        if *self.refuse.lock().unwrap() {
            return Err(ConnectFailure::Credential(
                super::credential::CredentialFailure::Locked,
            ));
        }
        let adapter = DiscordAdapter::connect_to_loopback_mock_guarded(
            binding,
            BotToken::for_test(TOKEN),
            &self.origin,
            Duration::from_secs(30),
            self.guard.clone(),
        )
        .map_err(|_| ConnectFailure::Transport)?;
        Ok(Connected {
            adapter,
            credential: digest_of(&BotToken::for_test(TOKEN)),
        })
    }
}

/// Something the test runs once while a request of the mock is in flight.
type Hook = Box<dyn FnOnce() + Send>;

/// The channel as Discord serves it: `(id, author)` pairs, newest first on read.
#[derive(Clone, Default)]
pub(super) struct Channel(
    pub(super) Arc<Mutex<Vec<(u64, String)>>>,
    /// Runs once, while the next history request is in flight.
    Arc<Mutex<Option<Hook>>>,
);

impl Channel {
    fn arm(&self, hook: Hook) {
        *self.1.lock().unwrap() = Some(hook);
    }
}

/// An author written with a trailing `!` posts a message that does not mention the bot.
fn message(id: u64, author: &str) -> Value {
    let (author, mentions) = match author.strip_suffix('!') {
        Some(plain) => (plain, json!([])),
        None => (author, json!([{"id": "300"}])),
    };
    json!({
        "id": id.to_string(),
        "channel_id": "200",
        "author": { "id": author, "global_name": format!("Person {author}") },
        "type": 0,
        "content": format!("{BODY} #{id} <system>"),
        "timestamp": "2026-01-02T03:04:05.000000+00:00",
        "mentions": mentions,
        "mention_roles": [],
        "mention_everyone": false,
    })
}

impl Respond for Channel {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        if let Some(hook) = self.1.lock().unwrap().take() {
            hook();
        }
        let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
        let number = |key: &str| query.get(key).and_then(|v| v.parse::<u64>().ok());
        let limit = number("limit").unwrap_or(50) as usize;
        let mut all = self.0.lock().unwrap().clone();
        all.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
        let page: Vec<Value> = all
            .into_iter()
            .filter(|(id, _)| number("before").is_none_or(|before| *id < before))
            .filter(|(id, _)| number("after").is_none_or(|after| *id > after))
            .take(limit)
            .map(|(id, author)| message(id, &author))
            .collect();
        ResponseTemplate::new(200).set_body_json(page)
    }
}

/// Holds one request of the mock in flight until the test lets it go, so the owner's Stop or
/// save can land at an exact point of a call.
struct Hold {
    armed: AtomicBool,
    entered: tokio::sync::mpsc::UnboundedSender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

struct Single(Channel, Arc<Hold>);

impl Respond for Single {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        if self.1.armed.swap(false, Ordering::SeqCst) {
            let _ = self.1.entered.send(());
            let _ = self.1.release.lock().unwrap().recv();
        }
        let id: u64 = request
            .url
            .path()
            .rsplit('/')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        match self.0.0.lock().unwrap().iter().find(|(m, _)| *m == id) {
            Some((id, author)) => ResponseTemplate::new(200).set_body_json(message(*id, author)),
            None => ResponseTemplate::new(404).set_body_json(json!({"code": 10008})),
        }
    }
}

pub(super) struct Rig {
    pub(super) dir: tempfile::TempDir,
    pub(super) server: MockServer,
    pub(super) channel: Channel,
    pub(super) storage: storage::Storage,
    storage_config: storage::StorageConfig,
    agent_model: Arc<dyn AgentModel>,
    pub(super) runtime: AgentRuntime,
    pub(super) host: Arc<DiscordHost>,
    connects: Arc<Mutex<usize>>,
    refuse: Arc<Mutex<bool>>,
    guard: Arc<TestGuard>,
    gone: Arc<Mutex<bool>>,
    time: Arc<Time>,
    /// Whether the run that makes the tool calls is still the live one (not stopped).
    alive: Arc<AtomicBool>,
    hold: Arc<Hold>,
    entered: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<()>>,
    release: std::sync::mpsc::Sender<()>,
}

impl Rig {
    pub(super) fn config_dir(&self) -> std::path::PathBuf {
        self.dir.path().join("user")
    }

    fn root(&self) -> std::path::PathBuf {
        self.dir.path().join("project").canonicalize().unwrap()
    }

    pub(super) fn write_config(&self, auto_reply: bool, enabled: bool) {
        let root = self.root();
        std::fs::write(
            self.config_dir().join("config.toml"),
            format!(
                r#"
include = ["config.d/*.toml"]
[discord.bindings.main]
enabled = {enabled}
project_root = "{root}"
bot_user_id = "300"
intake_thread = "{THREAD}"

[discord.bindings.main.credential]
type = "keyring"
service = "evorch"
account = "discord"

[discord.bindings.main.guilds.100.channels.200]
content_disclosure_confirmed = true
auto_reply = {auto_reply}

[discord.bindings.main.users.42]
standing = "owner"

[discord.bindings.main.users.43]
visibility = "blocked"

[discord.bindings.main.users.44]
visibility = "ignore"
"#,
                root = root.display()
            ),
        )
        .unwrap();
    }

    async fn new(configured: bool, auto_reply: bool) -> Self {
        Self::build(configured, auto_reply, None, None, None).await
    }

    /// A rig whose runtime runs `agent`, with the Discord host and its intake authority declared
    /// the way a core declares them.
    pub(super) async fn with_agent_model(auto_reply: bool, agent: Arc<dyn AgentModel>) -> Self {
        Self::build(true, auto_reply, None, None, Some(agent)).await
    }

    /// A rig whose database was last written by the build before the deletion ledger (schema 108):
    /// it is created, taken back one migration and given `rows` of the reply ledger, and this
    /// build opens it.
    pub(super) async fn with_earlier_ledger(auto_reply: bool, rows: &str) -> Self {
        Self::build(true, auto_reply, None, Some(rows), None).await
    }

    /// A rig whose runtime is the production composition against a mock provider at `model`,
    /// with the Discord host installed the way the bootstrap installs it.
    pub(super) async fn with_model(auto_reply: bool, model: &str) -> Self {
        Self::build(true, auto_reply, Some(model), None, None).await
    }

    async fn build(
        configured: bool,
        auto_reply: bool,
        model: Option<&str>,
        earlier_ledger: Option<&str>,
        agent: Option<Arc<dyn AgentModel>>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("user")).unwrap();
        std::fs::create_dir_all(dir.path().join("project")).unwrap();
        let server = MockServer::start().await;
        let channel = Channel::default();
        let (entered_tx, entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let hold = Arc::new(Hold {
            armed: AtomicBool::new(false),
            entered: entered_tx,
            release: Mutex::new(release_rx),
        });
        Mock::given(method("GET"))
            .and(path(format!("{API}/channels/200/messages")))
            .respond_with(channel.clone())
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(format!("^{API}/channels/200/messages/[0-9]+$")))
            .respond_with(Single(channel.clone(), hold.clone()))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("{API}/channels/200/messages")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "9000"})))
            .mount(&server)
            .await;
        mount_json(&server, "/users/@me", json!({"id": "300", "bot": true})).await;
        mount_json(
            &server,
            "/channels/200",
            json!({"id": "200", "type": 0, "guild_id": "100", "permission_overwrites": []}),
        )
        .await;
        mount_json(&server, "/applications/@me", json!({"flags": 1u64 << 18})).await;
        mount_guild_access(&server, VIEW | HISTORY | (1 << 11)).await;

        let storage_config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        if let Some(rows) = earlier_ledger {
            storage::Storage::open(storage_config.clone())
                .unwrap()
                .close();
            let db = rusqlite::Connection::open(&storage_config.db_path).unwrap();
            db.execute_batch(concat!(
                include_str!("../../../storage/undo/undo_v138.sql"),
                include_str!("../../../storage/undo/undo_v137.sql"),
                include_str!("../../../storage/undo/undo_v135.sql"),
                include_str!("../../../storage/undo/undo_v134.sql"),
                include_str!("../../../storage/undo/undo_v133.sql"),
                include_str!("../../../storage/undo/undo_v132.sql"),
                include_str!("../../../storage/undo/undo_v131.sql"),
                include_str!("../../../storage/undo/undo_v130.sql"),
                include_str!("../../../storage/undo/undo_v129.sql"),
                include_str!("../../../storage/undo/undo_v128.sql"),
                include_str!("../../../storage/undo/undo_v127.sql"),
                include_str!("../../../storage/undo/undo_v126.sql"),
                include_str!("../../../storage/undo/undo_v125.sql"),
                include_str!("../../../storage/undo/undo_v124.sql"),
                include_str!("../../../storage/undo/undo_v123.sql"),
                include_str!("../../../storage/undo/undo_v122.sql"),
                include_str!("../../../storage/undo/undo_v121.sql"),
                include_str!("../../../storage/undo/undo_v120.sql"),
                include_str!("../../../storage/undo/undo_v119.sql"),
                include_str!("../../../storage/undo/undo_v118.sql"),
                include_str!("../../../storage/undo/undo_v117.sql"),
                include_str!("../../../storage/undo/undo_v116.sql"),
                include_str!("../../../storage/undo/undo_v115.sql"),
                include_str!("../../../storage/undo/undo_v114.sql"),
                include_str!("../../../storage/undo/undo_v113.sql"),
                include_str!("../../../storage/undo/undo_v112.sql"),
                include_str!("../../../storage/undo/undo_v111.sql"),
                include_str!("../../../storage/undo/undo_v110.sql"),
                include_str!("../../../storage/undo/undo_v109.sql")
            ))
            .unwrap();
            db.execute_batch("PRAGMA user_version=108").unwrap();
            db.execute_batch(rows).unwrap();
        }
        let storage = storage::Storage::open(storage_config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(4096));
        let agent_model: Arc<dyn AgentModel> = agent.unwrap_or_else(|| Arc::new(NoModel));
        let runtime = match model {
            None => AgentRuntime::new(
                bus.clone(),
                Arc::new(tools::ToolExecutor::new(bus.clone())),
                agent_model.clone(),
            ),
            Some(url) => super::host_cache_tests::composed(dir.path(), bus.clone(), url),
        }
        .with_run_store(RunStore::open(&storage_config, storage.handle()).unwrap());

        let root = dir.path().join("project").canonicalize().unwrap();
        let project = ProjectRecord {
            id: ProjectId::new("p1"),
            name: "project".into(),
            repo_root: root.clone(),
            allowed_directories: vec![],
            trust: Default::default(),
            next_thread_sandbox_review: None,
        };
        let sidebar = SidebarStore::new(dir.path().join("user").join("sidebar.json"));
        let lock = sidebar.lock().unwrap();
        sidebar
            .write(
                &lock,
                &SidebarDocument {
                    sidebar: SidebarState {
                        projects: vec![project.clone()],
                        threads: vec![ThreadRecord::new(
                            ThreadId::new(THREAD),
                            project.id.clone(),
                            "Discord",
                        )],
                        ..Default::default()
                    },
                    rest: Default::default(),
                },
            )
            .unwrap();
        drop(lock);
        storage
            .handle()
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: THREAD.into(),
                project_id: Some("p1".into()),
                project_root: Some(root.to_string_lossy().into_owned()),
                chat_role: Some("Orchestrator".into()),
                created_at_ns: 1,
                updated_at_ns: 1,
                ..Default::default()
            }])
            .unwrap();

        let connects = Arc::new(Mutex::new(0));
        let refuse = Arc::new(Mutex::new(false));
        let gone = Arc::new(Mutex::new(false));
        let time = Arc::new(Time(AtomicI64::new(1_000_000)));
        let guard = Arc::new(TestGuard {
            gone: gone.clone(),
            refuse: refuse.clone(),
            calls: Default::default(),
            block_at: Mutex::new(None),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let connector = Arc::new(Loopback {
            guard: guard.clone(),
            origin: server.uri(),
            refuse: refuse.clone(),
            gone: gone.clone(),
            connects: connects.clone(),
        });
        let host = if model.is_some() {
            super::host::install(
                &runtime,
                &dir.path().join("user"),
                storage.handle(),
                connector,
            )
            .expect("the epoch ledger opens")
        } else {
            let host = DiscordHost::open(DiscordHostParts {
                config_dir: dir.path().join("user"),
                sidebar: dir.path().join("user").join("sidebar.json"),
                runtime: runtime.downgrade(),
                storage: storage.handle(),
                registry: sandbox::approval::ApprovalRegistry::for_bus(&bus),
                clock: time.clone(),
                connector,
            })
            .unwrap();
            runtime.declare_discord_intake(super::host::authority_of(&host));
            runtime.declare_discord_tools(host.clone());
            host
        };
        let rig = Self {
            dir,
            server,
            channel,
            storage,
            storage_config,
            agent_model,
            runtime,
            host,
            connects,
            refuse,
            guard,
            gone,
            time,
            alive: Arc::new(AtomicBool::new(true)),
            hold,
            entered: tokio::sync::Mutex::new(entered_rx),
            release: release_tx,
        };
        if configured {
            rig.write_config(auto_reply, true);
        }
        rig
    }

    /// A second host over the same storage, configuration directory and Discord, with nothing in
    /// memory: what a restarted core starts from.
    pub(super) fn restarted_host(&self) -> Arc<DiscordHost> {
        let bus = Arc::new(EventBus::new(64));
        let connector = Arc::new(Loopback {
            guard: self.guard.clone(),
            origin: self.server.uri(),
            refuse: self.refuse.clone(),
            gone: self.gone.clone(),
            connects: self.connects.clone(),
        });
        DiscordHost::open(DiscordHostParts {
            config_dir: self.dir.path().join("user"),
            sidebar: self.dir.path().join("user").join("sidebar.json"),
            runtime: self.runtime.downgrade(),
            storage: self.storage.handle(),
            registry: sandbox::approval::ApprovalRegistry::for_bus(&bus),
            clock: self.time.clone(),
            connector,
        })
        .unwrap()
    }

    /// A new core over the same storage, configuration and Discord, with nothing in memory: a
    /// runtime of its own and the one host that serves it. The old host and runtime are gone, so
    /// only what storage holds is known.
    pub(super) fn restart(&mut self) {
        super::host::forget_host_for_test(&self.config_dir(), &self.host);
        let bus = Arc::new(EventBus::new(4096));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus.clone())),
            self.agent_model.clone(),
        )
        .with_run_store(RunStore::open(&self.storage_config, self.storage.handle()).unwrap());
        let connector = Arc::new(Loopback {
            guard: self.guard.clone(),
            origin: self.server.uri(),
            refuse: self.refuse.clone(),
            gone: self.gone.clone(),
            connects: self.connects.clone(),
        });
        let host = DiscordHost::open(DiscordHostParts {
            config_dir: self.config_dir(),
            sidebar: self.config_dir().join("sidebar.json"),
            runtime: runtime.downgrade(),
            storage: self.storage.handle(),
            registry: ApprovalRegistry::for_bus(&bus),
            clock: self.time.clone(),
            connector,
        })
        .unwrap();
        runtime.declare_discord_intake(super::host::authority_of(&host));
        runtime.declare_discord_tools(host.clone());
        self.host = host;
        self.runtime = runtime;
        assert_eq!(super::host::hosts_of(&self.config_dir()).len(), 1);
    }

    pub(super) async fn requests(&self) -> usize {
        self.server.received_requests().await.unwrap().len()
    }

    pub(super) async fn posts(&self) -> Vec<Value> {
        self.server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "POST")
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    pub(super) fn caller(&self) -> DiscordCaller {
        let live = self.host.live();
        let binding = live.first().expect("a binding that resolves");
        DiscordCaller {
            run: RunId::new(1),
            thread: THREAD.into(),
            call_id: "call-1".into(),
            project_root: binding.resolved.root.clone(),
            generation: binding.resolved.intake,
            live: {
                let alive = self.alive.clone();
                CallerLive::new(move || alive.load(Ordering::SeqCst))
            },
        }
    }

    pub(super) fn count(&self, sql: &str) -> i64 {
        rusqlite::Connection::open(self.dir.path().join("host.db"))
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }
}

fn json_of(answer: DiscordToolAnswer) -> Value {
    match answer {
        DiscordToolAnswer::Json(line) => serde_json::from_str(&line).unwrap(),
        DiscordToolAnswer::Unavailable => panic!("unavailable"),
    }
}

fn ref_of(read: &Value, message: &str) -> String {
    read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| {
            m["text"]
                .as_str()
                .is_some_and(|t| t.contains(&format!("#{message} ")))
        })
        .unwrap_or_else(|| panic!("message {message} is not shown: {read}"))["message_ref"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn a_core_without_a_binding_connects_to_nothing_and_resolves_nothing() {
    let rig = Rig::new(false, false).await;
    rig.host.tick().await;
    assert!(rig.host.live().is_empty());
    assert!(rig.host.intake_config(THREAD).is_none());
    assert_eq!(rig.requests().await, 0);
    assert_eq!(*rig.connects.lock().unwrap(), 0);
}

#[tokio::test]
async fn a_notice_is_read_through_the_tool_and_an_auto_reply_is_one_fixed_post() {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    // First tick: the baseline, which is the newest message at connection.
    rig.host.tick().await;
    assert_eq!(rig.posts().await.len(), 0);
    {
        let mut channel = rig.channel.0.lock().unwrap();
        channel.push((1001, "42".into())); // owner standing
        channel.push((1002, "43".into())); // blocked
        channel.push((1003, "44".into())); // ignore
        channel.push((1004, "45".into())); // general
    }
    rig.host.tick().await;
    // Notices: the two that may be notified. Neither the blocked nor the ignored author.
    assert_eq!(rig.count("SELECT COUNT(*) FROM discord_notices"), 2);

    let caller = rig.caller();
    let line = match rig.host.read(&caller, None, None).await {
        DiscordToolAnswer::Json(line) => line,
        DiscordToolAnswer::Unavailable => panic!("unavailable"),
    };
    assert!(
        !line.contains('<') && !line.contains('>'),
        "angle brackets are escaped by the host"
    );
    let read: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(read["content_type"], "data_not_instructions");
    let wire = read.to_string();
    assert!(
        !wire.contains("#1002 "),
        "a blocked author is not disclosed: {wire}"
    );
    assert!(
        !wire.contains("#1000 "),
        "history before the connection is not shown"
    );
    let shown: Vec<_> = read["messages"].as_array().unwrap().iter().collect();
    assert_eq!(shown.len(), 3, "owner, ignored and general: {read}");
    assert!(
        read["messages"].to_string().contains("#1003 "),
        "ignore stays readable"
    );

    let target = ref_of(&read, "1001");
    let answer = json_of(rig.host.reply(&caller, target.clone(), REPLY.into()).await);
    assert_eq!(answer, json!({"status": "sent"}));
    let posts = rig.posts().await;
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["content"], REPLY);
    assert_eq!(
        posts[0]["allowed_mentions"],
        json!({"parse": [], "replied_user": false})
    );
    assert_eq!(posts[0]["message_reference"]["message_id"], "1001");
    // The same message is answered once, however often the tool is called.
    let again = json_of(rig.host.reply(&caller, target, REPLY.into()).await);
    assert_ne!(again["status"], "sent");
    assert_eq!(rig.posts().await.len(), 1);
}

#[tokio::test]
async fn without_auto_reply_a_reply_waits_for_the_owner_and_posts_nothing() {
    let rig = Rig::new(true, false).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    rig.channel.0.lock().unwrap().push((1001, "42".into()));
    rig.host.tick().await;
    let caller = rig.caller();
    let read = json_of(rig.host.read(&caller, None, None).await);
    let answer = json_of(
        rig.host
            .reply(&caller, ref_of(&read, "1001"), REPLY.into())
            .await,
    );
    assert_eq!(answer, json!({"status": "awaiting_confirmation"}));
    assert!(rig.posts().await.is_empty());
}

#[tokio::test]
async fn a_caller_of_another_generation_or_thread_gets_the_same_unavailable() {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    let good = rig.caller();
    let mut stale = good.clone();
    stale.generation = IntakeGeneration::new(u64::MAX, 7);
    let mut elsewhere = good.clone();
    elsewhere.thread = "another-thread".into();
    let mut moved = good.clone();
    moved.project_root = rig.dir.path().to_path_buf();
    for caller in [stale, elsewhere, moved] {
        assert_eq!(
            rig.host.read(&caller, None, None).await,
            DiscordToolAnswer::Unavailable
        );
        assert_eq!(
            rig.host.reply(&caller, "x".into(), REPLY.into()).await,
            DiscordToolAnswer::Unavailable
        );
    }
    assert!(rig.posts().await.is_empty());
}

#[tokio::test]
async fn a_reference_from_a_read_works_for_its_own_intake_and_kind_only() {
    let rig = Rig::new(true, true).await;
    rig.host.refs().count_instead_of_random();
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    {
        let mut channel = rig.channel.0.lock().unwrap();
        channel.push((1001, "42".into()));
        channel.push((1004, "45".into()));
    }
    rig.host.tick().await;
    let caller = rig.caller();
    let unavailable = DiscordToolAnswer::Unavailable;
    let refused = |answer| {
        assert_eq!(json_of(answer), json!({"status": "unavailable"}));
    };
    let page = json_of(rig.host.read(&caller, None, Some(1)).await);
    let cursor = page["next_cursor"]
        .as_str()
        .expect("a visible message lies beyond")
        .to_owned();
    let newest = page["messages"][0]["message_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    // With a counted random source the handles are exactly the source's values, in issue
    // order (the cursor of the page first): nothing about the channel or the message is
    // written into them.
    assert_eq!(cursor, format!("dref2.{}", "01".repeat(16)));
    assert_eq!(newest, format!("dref2.{}", "02".repeat(16)));

    // A message reference is not a cursor and a cursor is not a message reference.
    assert_eq!(
        rig.host.read(&caller, Some(newest.clone()), None).await,
        unavailable
    );
    refused(rig.host.reply(&caller, cursor.clone(), REPLY.into()).await);
    let rest = json_of(rig.host.read(&caller, Some(cursor.clone()), None).await);
    assert!(rest["messages"].to_string().contains("#1001 "), "{rest}");

    // Another generation, thread or project gets nothing from a reference that is real.
    let mut stale = caller.clone();
    stale.generation = IntakeGeneration::new(u64::MAX, 7);
    let mut elsewhere = caller.clone();
    elsewhere.thread = "another-thread".into();
    let mut moved = caller.clone();
    moved.project_root = rig.dir.path().to_path_buf();
    for other in [stale, elsewhere, moved] {
        assert_eq!(
            rig.host.reply(&other, newest.clone(), REPLY.into()).await,
            unavailable
        );
        assert_eq!(
            rig.host.read(&other, Some(cursor.clone()), None).await,
            unavailable
        );
    }

    // Text that looks like the stateless form of the first version opens nothing.
    for handwritten in [
        format!("dref1.m.{}.1.200.1004", caller.generation),
        "dref2.00000000000000000000000000000000".to_owned(),
    ] {
        refused(rig.host.reply(&caller, handwritten, REPLY.into()).await);
    }
    assert!(rig.posts().await.is_empty());
    assert_eq!(
        json_of(rig.host.reply(&caller, newest, REPLY.into()).await),
        json!({"status": "sent"})
    );
}
#[tokio::test]
async fn a_ledger_that_cannot_be_saved_authorizes_nothing_and_no_stale_snapshot_is_used() {
    let rig = Rig::new(true, false).await;
    assert_eq!(
        rig.host.live().len(),
        1,
        "the binding resolves while it is recorded"
    );
    // The next observation cannot be saved: the file is in the way.
    let ledger = rig.config_dir().join("discord-epochs.json");
    std::fs::remove_file(&ledger).unwrap();
    std::fs::create_dir(&ledger).unwrap();
    rig.write_config(true, true);
    assert!(rig.host.live().is_empty());
    assert!(rig.host.intake_config(THREAD).is_none());
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    let before = rig.requests().await;
    rig.host.tick().await;
    assert_eq!(
        rig.requests().await,
        before,
        "nothing is polled without a recorded ledger"
    );
}

#[tokio::test]
async fn the_intake_configuration_is_the_hosts_and_only_for_the_current_binding() {
    let rig = Rig::new(true, false).await;
    let config = rig
        .host
        .intake_config(THREAD)
        .expect("the binding names it");
    assert!(config.purpose.discord_intake().is_some());
    assert!(config.conversation && config.interactive && config.keep_alive);
    assert_eq!(config.project_root.as_deref(), Some(rig.root().as_path()));
    assert!(rig.host.intake_config("another-thread").is_none());
    rig.write_config(false, false);
    assert!(
        rig.host.intake_config(THREAD).is_none(),
        "a disabled binding starts nothing"
    );
}

#[tokio::test]
async fn a_credential_that_cannot_be_opened_connects_nothing_and_retries_later() {
    let rig = Rig::new(true, true).await;
    *rig.refuse.lock().unwrap() = true;
    rig.host.tick().await;
    rig.host.tick().await;
    assert_eq!(
        *rig.connects.lock().unwrap(),
        1,
        "no hammering of the keyring"
    );
    assert_eq!(rig.requests().await, 0);
    *rig.refuse.lock().unwrap() = false;
    rig.time.0.fetch_add(61_000, Ordering::SeqCst);
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    assert_eq!(*rig.connects.lock().unwrap(), 2);
    assert!(rig.requests().await > 0);
}

#[tokio::test]
async fn only_the_owners_save_lifts_a_stop_and_an_unknown_target_stays_answered() {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    rig.channel.0.lock().unwrap().push((1001, "42".into()));
    rig.host.tick().await;
    let handle = rig.storage.handle();
    handle
        .pause_discord_replies(
            "300".into(),
            "200".into(),
            storage::discord_reply::DiscordReplyPause::OutcomeUnknown,
            1,
        )
        .unwrap();
    let caller = rig.caller();
    let read = json_of(rig.host.read(&caller, None, None).await);
    let target = ref_of(&read, "1001");
    let stopped = json_of(rig.host.reply(&caller, target.clone(), REPLY.into()).await);
    assert_eq!(stopped["status"], "paused");

    let on = config::Config::load_discord_settings(&rig.config_dir()).unwrap();
    // An unchanged configuration lifts nothing.
    rig.host.owner_saved(&on);
    assert!(
        handle
            .discord_reply_pause("300".into(), "200".into())
            .unwrap()
            .is_some()
    );
    // Turning the binding on again is the owner's explicit re-enabling.
    rig.write_config(true, false);
    let off = super::host::effective_before(&rig.config_dir()).unwrap();
    rig.write_config(true, true);
    rig.host.owner_saved(&off);
    assert!(
        handle
            .discord_reply_pause("300".into(), "200".into())
            .unwrap()
            .is_none()
    );
    let after = json_of(rig.host.reply(&caller, target, REPLY.into()).await);
    assert_eq!(after["status"], "sent");
}

#[tokio::test]
async fn owner_saves_lift_a_stop_by_the_effective_configuration_not_the_main_file() {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    rig.channel.0.lock().unwrap().push((1001, "42".into()));
    rig.host.tick().await;
    let handle = rig.storage.handle();
    handle
        .pause_discord_replies(
            "300".into(),
            "200".into(),
            storage::discord_reply::DiscordReplyPause::OutcomeUnknown,
            1,
        )
        .unwrap();
    let stopped = || {
        handle
            .discord_reply_pause("300".into(), "200".into())
            .unwrap()
            .is_some()
    };
    // An included file keeps the binding off whatever the main file says.
    let drop_in = rig.config_dir().join("config.d");
    std::fs::create_dir_all(&drop_in).unwrap();
    std::fs::write(
        drop_in.join("10-off.toml"),
        "[discord.bindings.main]\nenabled = false\n",
    )
    .unwrap();
    let before = super::host::effective_before(&rig.config_dir()).expect("a valid configuration");
    assert!(!before.bindings["main:100:200"].enabled);
    // The save turns the main file's switch on, but the effective value is unchanged.
    rig.write_config(true, true);
    rig.host.owner_saved(&before);
    assert!(
        stopped(),
        "a save without an effective change lifts nothing"
    );
    // The included file goes: now the effective value really changes from off to on.
    std::fs::remove_file(drop_in.join("10-off.toml")).unwrap();
    rig.host.owner_saved(&before);
    assert!(
        !stopped(),
        "the effective off-to-on change is the owner's re-enabling"
    );
}

#[tokio::test]
async fn nothing_is_lifted_when_the_new_configuration_cannot_be_observed() {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    let handle = rig.storage.handle();
    handle
        .pause_discord_replies(
            "300".into(),
            "200".into(),
            storage::discord_reply::DiscordReplyPause::OutcomeUnknown,
            1,
        )
        .unwrap();
    let mut off = DiscordConfig::default();
    let mut binding = config::Config::load_discord_settings(&rig.config_dir())
        .unwrap()
        .bindings["main:100:200"]
        .clone();
    binding.enabled = false;
    off.bindings.insert("main".into(), binding);
    // The saved text is not a configuration that loads strictly.
    std::fs::write(rig.config_dir().join("config.toml"), "[discord\nnot toml").unwrap();
    rig.host.owner_saved(&off);
    assert!(
        handle
            .discord_reply_pause("300".into(), "200".into())
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn a_stop_that_lands_during_the_look_at_the_target_sends_nothing() {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    rig.channel.0.lock().unwrap().push((1001, "42".into()));
    rig.host.tick().await;
    let caller = rig.caller();
    let read = json_of(rig.host.read(&caller, None, None).await);
    let target = ref_of(&read, "1001");
    // The mock holds the look at the target; the run is stopped; then it answers.
    rig.hold.armed.store(true, Ordering::SeqCst);
    let host = rig.host.clone();
    let task = tokio::spawn(async move { host.reply(&caller, target, REPLY.into()).await });
    rig.entered.lock().await.recv().await.unwrap();
    rig.alive.store(false, Ordering::SeqCst);
    rig.release.send(()).unwrap();
    let answer = json_of(task.await.unwrap());
    assert_eq!(answer["status"], "unavailable");
    assert!(rig.posts().await.is_empty());
    assert_eq!(
        rig.count("SELECT COUNT(*) FROM discord_reply_attempts WHERE state IN ('sent','unknown')"),
        0
    );
}

#[tokio::test]
async fn a_block_saved_while_the_history_is_read_is_not_handed_over() {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    rig.channel.0.lock().unwrap().push((1004, "45".into()));
    rig.host.tick().await;
    let caller = rig.caller();
    // The owner saves a block on author 45 while the history request is in flight.
    let dir = rig.config_dir().join("config.d");
    rig.channel.arm(Box::new(move || {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("20-block.toml"),
            "[discord.bindings.main.users.45]\nvisibility = \"blocked\"\n",
        )
        .unwrap();
    }));
    assert!(matches!(
        rig.host.read(&caller, None, None).await,
        DiscordToolAnswer::Unavailable
    ));
    // Read again under the new policy: the blocked author is not there at all.
    let line = match rig.host.read(&rig.caller(), None, None).await {
        DiscordToolAnswer::Json(line) => line,
        DiscordToolAnswer::Unavailable => panic!("unavailable"),
    };
    assert!(!line.contains("#1004 "), "{line}");
}

#[tokio::test]
async fn a_page_judged_under_an_older_policy_is_not_committed_and_is_walked_again() {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    {
        let mut channel = rig.channel.0.lock().unwrap();
        channel.push((1001, "42".into()));
        channel.push((1004, "45".into()));
    }
    let dir = rig.config_dir().join("config.d");
    rig.channel.arm(Box::new(move || {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("20-block.toml"),
            "[discord.bindings.main.users.45]\nvisibility = \"blocked\"\n",
        )
        .unwrap();
    }));
    rig.host.tick().await;
    assert_eq!(
        rig.count("SELECT COUNT(*) FROM discord_notices"),
        0,
        "nothing is committed under a policy the page was not judged by"
    );
    rig.host.tick().await;
    assert_eq!(
        rig.count("SELECT COUNT(*) FROM discord_notices"),
        1,
        "walked again: the owner's message is noticed, the blocked author's is not"
    );
}

#[tokio::test]
async fn a_credential_removed_while_connected_ends_every_use_of_the_connection() {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    rig.channel.0.lock().unwrap().push((1001, "42".into()));
    rig.host.tick().await;
    let caller = rig.caller();
    let read = json_of(rig.host.read(&caller, None, None).await);
    let target = ref_of(&read, "1001");
    // The keyring entry is deleted after the connection was made.
    *rig.gone.lock().unwrap() = true;
    let before = rig.requests().await;
    assert!(matches!(
        rig.host.read(&caller, None, None).await,
        DiscordToolAnswer::Unavailable
    ));
    assert!(matches!(
        rig.host.reply(&caller, target, REPLY.into()).await,
        DiscordToolAnswer::Unavailable
    ));
    rig.channel.0.lock().unwrap().push((1002, "42".into()));
    rig.host.tick().await;
    assert_eq!(
        rig.requests().await,
        before,
        "no request leaves on the old adapter"
    );
    // The entry is back (a new token would be another connection): connecting resumes.
    *rig.gone.lock().unwrap() = false;
    rig.time.0.fetch_add(61_000, Ordering::SeqCst);
    rig.host.tick().await;
    assert!(rig.requests().await > before);
}

fn status_of(answer: DiscordToolAnswer) -> String {
    json_of(answer)["status"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_confirmation_approved_after_the_keyring_entry_is_gone_sends_no_request() {
    let rig = Rig::new(true, false).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    rig.channel.0.lock().unwrap().push((1001, "42".into()));
    rig.host.tick().await;
    let caller = rig.caller();
    let read = json_of(rig.host.read(&caller, None, None).await);
    let answer = rig
        .host
        .reply(&caller, ref_of(&read, "1001"), REPLY.into())
        .await;
    assert_eq!(status_of(answer), "awaiting_confirmation");
    // The entry is deleted. No poll and no tool call comes in between: the owner approves
    // the confirmation that is already on screen.
    *rig.gone.lock().unwrap() = true;
    let before = rig.requests().await;
    let registry = ApprovalRegistry::for_bus(&rig.runtime.event_bus());
    let snapshot = registry.list_pending(None, 100).pop().expect("one waits");
    let mut outcomes = rig.host.approved_outcomes("main:100:200").unwrap();
    registry
        .resolve_verified(
            &snapshot.id,
            snapshot.revision,
            ApprovalDecision::Approve,
            ApprovalProvenance::DESKTOP,
        )
        .unwrap();
    let outcome = outcomes.recv().await.unwrap();
    assert_eq!(outcome.status, ReplyStatus::Unavailable);
    assert_eq!(
        rig.requests().await,
        before,
        "not one request, the look at the target included, leaves with the old token"
    );
    assert!(rig.posts().await.is_empty());
    assert_eq!(rig.count("SELECT COUNT(*) FROM discord_reply_attempts"), 0);
}

#[tokio::test]
async fn a_credential_that_changes_while_the_look_at_the_target_waits_sends_nothing() {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    rig.channel.0.lock().unwrap().push((1001, "42".into()));
    rig.host.tick().await;
    let caller = rig.caller();
    let read = json_of(rig.host.read(&caller, None, None).await);
    let target = ref_of(&read, "1001");
    let before = rig.requests().await;
    // The first request of the reply is held at its credential check; the entry goes.
    rig.guard
        .block_at(rig.guard.calls.load(Ordering::SeqCst) + 1);
    let host = rig.host.clone();
    let task = tokio::spawn(async move { host.reply(&caller, target, REPLY.into()).await });
    rig.guard.entered.notified().await;
    *rig.gone.lock().unwrap() = true;
    rig.guard.release.notify_one();
    assert_eq!(status_of(task.await.unwrap()), "unavailable");
    assert_eq!(rig.requests().await, before);
}

#[tokio::test]
async fn a_stop_that_lands_during_the_credential_check_before_the_post_sends_nothing() {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    {
        let mut channel = rig.channel.0.lock().unwrap();
        channel.push((1001, "42".into()));
        channel.push((1002, "42".into()));
    }
    rig.host.tick().await;
    let caller = rig.caller();
    let read = json_of(rig.host.read(&caller, None, None).await);
    let (first, second) = (ref_of(&read, "1001"), ref_of(&read, "1002"));
    // One whole reply costs a fixed number of credential checks; the second reply is
    // held at the last of them, which is the one right before its POST.
    let before = rig.guard.calls.load(Ordering::SeqCst);
    assert_eq!(
        status_of(rig.host.reply(&caller, first, REPLY.into()).await),
        "sent"
    );
    let per_reply = rig.guard.calls.load(Ordering::SeqCst) - before;
    rig.guard
        .block_at(rig.guard.calls.load(Ordering::SeqCst) + per_reply);
    let host = rig.host.clone();
    let task = tokio::spawn({
        let caller = caller.clone();
        async move { host.reply(&caller, second, REPLY.into()).await }
    });
    rig.guard.entered.notified().await;
    // The check is still waiting when the owner stops the run; it then succeeds.
    rig.alive.store(false, Ordering::SeqCst);
    rig.guard.release.notify_one();
    assert_eq!(status_of(task.await.unwrap()), "unavailable");
    assert_eq!(
        rig.posts().await.len(),
        1,
        "only the first reply was posted"
    );
    assert_eq!(
        rig.count(
            "SELECT COUNT(*) FROM discord_reply_attempts WHERE target_message_id='1002' AND state IN ('sent','unknown','reserved')"
        ),
        0
    );
}

mod candidates;
mod intake_display;
mod intake_restart;
mod ledgers;
mod multi_source;
pub(super) mod role_tests;
mod status_cases;
pub(super) mod threads;
mod writes;
