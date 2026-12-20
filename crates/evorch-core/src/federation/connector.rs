//! How the link reaches a cluster core. [`ClusterLink`] is the operation-level surface the bridge
//! needs, so tests can stand in a scripted cluster; [`CommandConnector`] is the real one: it
//! starts `kubectl exec -i <target> -- evorch-core connect-stdio` (or, for a registration of kind
//! `local`, this binary's own `connect-stdio`) and speaks the federation namespace over its stdio.
use async_trait::async_trait;
use config::{FederationCluster, FederationClusterKind};
use std::{process::Stdio, time::Duration};
use workbench_client::{
    ClientConfig, ClientError, StreamTransport, TransportError, WorkbenchClient,
};
use workbench_protocol::commands::{Command, CommandResult};
use workbench_protocol::handshake::{BuildInfo, Capability, LocalSurface};
use workbench_protocol::ids::ClientId;
use workbench_protocol::namespaces::federation::{
    FederationCommand, FederationOpResult, FederationQuery, FederationReply, FederationResult,
    FetchJournal, GetLaneStates, JournalPage, LaneStatesPage, LeadQuestionsPage, ListLeadQuestions,
    PeerRegistered, RegisterPeer,
};
use workbench_protocol::queries::{Query, QueryReply};

/// How long one request to a cluster may take before the link drops the connection and tries again.
/// It only bounds a hung relay; a reply is never expected to take this long.
pub const RPC_LIMIT: Duration = Duration::from_secs(30);
/// How long connecting and handshaking may take.
pub const CONNECT_LIMIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    /// The cluster answered and refused; `code` is its reason (for example `instance_mismatch`).
    Refused(String),
    /// The cluster could not be reached, or the connection broke. The request may or may not
    /// have been applied; the operation id makes sending it again safe.
    Unreachable(String),
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(code) => write!(f, "refused: {code}"),
            Self::Unreachable(detail) => write!(f, "unreachable: {detail}"),
        }
    }
}

impl From<ClientError> for LinkError {
    fn from(error: ClientError) -> Self {
        match error {
            ClientError::Server(e) => Self::Refused(e.message),
            ClientError::UnsupportedCapability(_) | ClientError::HandshakeRejected(_) => {
                Self::Refused("link_refused".to_owned())
            }
            ClientError::Transport(TransportError::OutcomeUnknown { .. }) => {
                Self::Unreachable("the outcome of a request is unknown".to_owned())
            }
            other => Self::Unreachable(other.to_string()),
        }
    }
}

#[async_trait]
pub trait ClusterLink: Send {
    async fn register(&mut self, peer_id: &str) -> Result<PeerRegistered, LinkError>;
    async fn operate(
        &mut self,
        command: FederationCommand,
    ) -> Result<FederationOpResult, LinkError>;
    async fn fetch(&mut self, query: FetchJournal) -> Result<JournalPage, LinkError>;
    async fn states(&mut self, query: GetLaneStates) -> Result<LaneStatesPage, LinkError>;
    async fn questions(&mut self, query: ListLeadQuestions)
    -> Result<LeadQuestionsPage, LinkError>;
}

#[async_trait]
pub trait FederationConnector: Send + Sync {
    async fn connect(&self, cluster: &FederationCluster)
    -> Result<Box<dyn ClusterLink>, LinkError>;
}

/// The argv that reaches a cluster core's relay. No shell sees it: every value is one argument.
#[must_use]
pub fn relay_argv(cluster: &FederationCluster) -> Vec<String> {
    let mut argv = Vec::new();
    match cluster.kind {
        FederationClusterKind::Kubectl => {
            let value = |v: &Option<String>| v.clone().unwrap_or_default();
            argv.extend([
                "kubectl".to_owned(),
                "--context".to_owned(),
                value(&cluster.kube_context),
                "--namespace".to_owned(),
                value(&cluster.namespace),
                "exec".to_owned(),
                "-i".to_owned(),
                value(&cluster.target),
            ]);
            if let Some(container) = &cluster.container {
                argv.extend(["-c".to_owned(), container.clone()]);
            }
            argv.extend([
                "--".to_owned(),
                "evorch-core".to_owned(),
                "connect-stdio".to_owned(),
            ]);
            if let Some(dir) = &cluster.remote_config_dir {
                argv.extend(["--config-dir".to_owned(), dir.clone()]);
            }
        }
        FederationClusterKind::Local => {
            argv.extend([
                std::env::current_exe()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "evorch-core".to_owned()),
                "connect-stdio".to_owned(),
            ]);
            if let Some(dir) = &cluster.local_config_dir {
                argv.extend(["--config-dir".to_owned(), dir.clone()]);
            }
        }
    }
    argv
}

/// Starts the relay as a child process. `kubectl` is looked up on `PATH` unless a program is named;
/// a test names the one it scripted, so no process-wide environment has to change.
#[derive(Default)]
pub struct CommandConnector {
    kubectl: Option<std::path::PathBuf>,
}

impl CommandConnector {
    #[must_use]
    pub fn with_kubectl(program: std::path::PathBuf) -> Self {
        Self {
            kubectl: Some(program),
        }
    }
}

struct ClientLink {
    client: WorkbenchClient,
    /// The relay lives as long as the link; dropping it kills the process group.
    _relay: tokio::process::Child,
    #[cfg(windows)]
    _job: std::os::windows::io::OwnedHandle,
}

#[async_trait]
impl FederationConnector for CommandConnector {
    async fn connect(
        &self,
        cluster: &FederationCluster,
    ) -> Result<Box<dyn ClusterLink>, LinkError> {
        let argv = relay_argv(cluster);
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| LinkError::Refused("link_refused".into()))?;
        let program = match (&self.kubectl, cluster.kind) {
            (Some(kubectl), FederationClusterKind::Kubectl) => kubectl.as_os_str().to_owned(),
            _ => program.into(),
        };
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(windows)]
        windows_security::job::apply_launch_policy(command.as_std_mut());
        let mut relay = command
            .spawn()
            .map_err(|e| LinkError::Unreachable(format!("cannot start the relay: {e}")))?;
        #[cfg(windows)]
        let job = {
            let raw = relay
                .raw_handle()
                .ok_or_else(|| LinkError::Unreachable("relay exited".into()))?;
            // SAFETY: relay owns the process handle throughout job assignment.
            let process = unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(raw) };
            windows_security::job::assign(&process)
                .map_err(|e| LinkError::Unreachable(format!("cannot supervise the relay: {e}")))?
        };
        let (Some(stdout), Some(stdin)) = (relay.stdout.take(), relay.stdin.take()) else {
            return Err(LinkError::Unreachable("the relay has no stdio".into()));
        };
        let mut config = ClientConfig::new(
            ClientId::new("evorch-federation")
                .map_err(|e| LinkError::Unreachable(e.to_string()))?,
            BuildInfo {
                name: "evorch-core".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                revision: None,
            },
        );
        config.local_surface = Some(LocalSurface::Federation);
        config.required_capabilities.push(Capability::Federation);
        let client = tokio::time::timeout(
            CONNECT_LIMIT,
            WorkbenchClient::connect(StreamTransport::new(stdout, stdin), config),
        )
        .await
        .map_err(|_| LinkError::Unreachable("connecting timed out".into()))??;
        Ok(Box::new(ClientLink {
            client,
            _relay: relay,
            #[cfg(windows)]
            _job: job,
        }))
    }
}

impl ClientLink {
    async fn command(&self, command: FederationCommand) -> Result<FederationResult, LinkError> {
        let reply =
            tokio::time::timeout(RPC_LIMIT, self.client.command(Command::Federation(command)))
                .await
                .map_err(|_| LinkError::Unreachable("the request timed out".into()))??;
        match reply.result.map(|r| *r) {
            Some(CommandResult::Federation(result)) => Ok(result),
            _ => Err(LinkError::Unreachable("an unexpected reply".into())),
        }
    }

    async fn query(&self, query: FederationQuery) -> Result<FederationReply, LinkError> {
        let reply = tokio::time::timeout(RPC_LIMIT, self.client.query(Query::Federation(query)))
            .await
            .map_err(|_| LinkError::Unreachable("the request timed out".into()))??;
        match reply {
            QueryReply::Federation(reply) => Ok(reply),
            _ => Err(LinkError::Unreachable("an unexpected reply".into())),
        }
    }
}

#[async_trait]
impl ClusterLink for ClientLink {
    async fn register(&mut self, peer_id: &str) -> Result<PeerRegistered, LinkError> {
        match self
            .command(FederationCommand::RegisterPeer(RegisterPeer {
                peer_id: peer_id.to_owned(),
            }))
            .await?
        {
            FederationResult::Registered(registered) => Ok(registered),
            FederationResult::Op(_) => Err(LinkError::Unreachable("an unexpected reply".into())),
        }
    }

    async fn operate(
        &mut self,
        command: FederationCommand,
    ) -> Result<FederationOpResult, LinkError> {
        match self.command(command).await? {
            FederationResult::Op(result) => Ok(result),
            FederationResult::Registered(_) => {
                Err(LinkError::Unreachable("an unexpected reply".into()))
            }
        }
    }

    async fn fetch(&mut self, query: FetchJournal) -> Result<JournalPage, LinkError> {
        match self.query(FederationQuery::FetchJournal(query)).await? {
            FederationReply::Journal(page) => Ok(page),
            _ => Err(LinkError::Unreachable("an unexpected reply".into())),
        }
    }

    async fn states(&mut self, query: GetLaneStates) -> Result<LaneStatesPage, LinkError> {
        match self
            .query(FederationQuery::GetRemoteLaneStates(query))
            .await?
        {
            FederationReply::LaneStates(page) => Ok(page),
            _ => Err(LinkError::Unreachable("an unexpected reply".into())),
        }
    }

    async fn questions(
        &mut self,
        query: ListLeadQuestions,
    ) -> Result<LeadQuestionsPage, LinkError> {
        match self
            .query(FederationQuery::ListLeadQuestions(query))
            .await?
        {
            FederationReply::LeadQuestions(page) => Ok(page),
            _ => Err(LinkError::Unreachable("an unexpected reply".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cluster(kind: FederationClusterKind) -> FederationCluster {
        FederationCluster {
            name: "homelab".into(),
            kind,
            kube_context: Some("admin@homelab".into()),
            namespace: Some("evorch".into()),
            target: Some("statefulset/evorch-core".into()),
            container: Some("core".into()),
            remote_config_dir: Some("/data/evorch/config".into()),
            local_config_dir: Some("/tmp/c".into()),
            projects: vec![],
        }
    }

    // Given: a registered cluster whose workload name could be anything
    // When: the relay command is built
    // Then: every value is a separate argument, nothing but the registration, the locator and
    //       the relay's own arguments is in it, and a local registration never reaches kubectl
    #[test]
    fn the_relay_is_an_argv_of_the_registration_and_its_locator() {
        assert_eq!(
            relay_argv(&cluster(FederationClusterKind::Kubectl)),
            [
                "kubectl",
                "--context",
                "admin@homelab",
                "--namespace",
                "evorch",
                "exec",
                "-i",
                "statefulset/evorch-core",
                "-c",
                "core",
                "--",
                "evorch-core",
                "connect-stdio",
                "--config-dir",
                "/data/evorch/config"
            ]
        );
        let local = relay_argv(&cluster(FederationClusterKind::Local));
        assert!(!local.iter().any(|a| a == "kubectl"));
        assert_eq!(&local[1..], ["connect-stdio", "--config-dir", "/tmp/c"]);
    }
}
