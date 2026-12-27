//! [`FlyProvider`]: the control operations go to the REST client, exec to the WebSocket
//! session, and upload is the default over exec.
//!
//! The token is read from the store for each operation and only ever becomes the
//! `Authorization` header of a request to the fixed origin.

#[cfg(feature = "test-support")]
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use sandbox::CredentialStore;
use url::Url;

use super::rest::FlyClient;
use super::ws::{Dialer, Endpoint, SessionKind};
#[cfg(feature = "test-support")]
use super::ws::{ExecProbe, WsConnect};
use super::{ids, workspace};
use crate::token::{self, Token};
use crate::{
    Capabilities, CheckpointId, CheckpointRef, CloudError, CloudProvider, CreateSpec,
    EnvironmentId, EnvironmentInfo, ExecSpec, ExecStream, Op, ProviderKind, SpendLimit, UsageQuery,
    UsageReport,
};

/// The longest query of an exec request, which carries the command and its environment.
const MAX_QUERY: usize = 8 * 1024;

/// What the user's configuration says about Fly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlyOptions {
    /// Fly Sprites does not let a region be chosen, so only `None` is accepted.
    pub region: Option<String>,
}

/// Stand-ins for the fixed destinations of a [`FlyProvider`]. Tests only.
#[cfg(feature = "test-support")]
pub struct FlyTestEndpoints {
    /// A loopback `http` origin.
    pub rest_base: Url,
    pub ws: Arc<dyn WsConnect>,
    /// The root of a sprite is `workspace_base/<name>/workspace`.
    pub workspace_base: PathBuf,
    /// With roots, TLS is spoken over `ws` as in production.
    pub tls_roots: Option<tokio_rustls::rustls::RootCertStore>,
    pub probe: Option<tokio::sync::mpsc::UnboundedSender<ExecProbe>>,
}

/// Fly Sprites. It keeps no state about environments: every answer is the provider's.
pub struct FlyProvider {
    client: FlyClient,
    endpoint: Endpoint,
    credentials: Arc<dyn CredentialStore>,
    key: String,
    workspace_base: Option<PathBuf>,
}

impl FlyProvider {
    /// A provider that uses the token stored for the config directory with `config_identity`.
    ///
    /// # Errors
    /// A region is configured, or the HTTP client could not be set up.
    pub fn new(
        options: FlyOptions,
        credentials: Arc<dyn CredentialStore>,
        config_identity: &str,
    ) -> Result<Self, CloudError> {
        if options.region.is_some() {
            return Err(CloudError::InvalidInput { what: "region" });
        }
        let client = FlyClient::new().map_err(|error| CloudError::Io {
            op: Op::Exec,
            source: std::io::Error::other(error),
        })?;
        Ok(Self {
            client,
            endpoint: Endpoint {
                dialer: Dialer::production(),
                probe: None,
            },
            credentials,
            key: token::key(ProviderKind::Fly, config_identity),
            workspace_base: None,
        })
    }

    /// A provider of a local fake.
    ///
    /// # Panics
    /// `rest_base` is not a loopback `http` origin.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn with_test_endpoints(
        credentials: Arc<dyn CredentialStore>,
        config_identity: &str,
        endpoints: FlyTestEndpoints,
    ) -> Self {
        let loopback = endpoints.rest_base.scheme() == "http"
            && endpoints.rest_base.host_str().is_some_and(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|address| address.is_loopback())
            });
        assert!(loopback, "a test endpoint is a loopback http origin");
        Self {
            client: FlyClient::for_test(endpoints.rest_base.as_str()),
            endpoint: Endpoint {
                dialer: Dialer {
                    connect: endpoints.ws,
                    tls: endpoints.tls_roots.map(super::ws::tls_config),
                },
                probe: endpoints.probe,
            },
            credentials,
            key: token::key(ProviderKind::Fly, config_identity),
            workspace_base: Some(endpoints.workspace_base),
        }
    }

    async fn token(&self, op: Op) -> Result<Token, CloudError> {
        let (credentials, key) = (Arc::clone(&self.credentials), self.key.clone());
        tokio::task::spawn_blocking(move || token::load(credentials.as_ref(), &key))
            .await
            .map_err(|error| CloudError::Io {
                op,
                source: std::io::Error::other(error),
            })?
    }

    /// The exec request of one command on the sprite `name`.
    fn exec_url(
        &self,
        name: &str,
        argv: &[String],
        envs: &[(String, String)],
        directory: Option<&str>,
    ) -> Result<Url, CloudError> {
        let mut url = self.client.url(&["v1", "sprites", name, "exec"])?;
        {
            let mut query = url.query_pairs_mut();
            for argument in argv {
                query.append_pair("cmd", argument);
            }
            for (name, value) in envs {
                query.append_pair("env", &format!("{name}={value}"));
            }
            if let Some(directory) = directory {
                query.append_pair("dir", directory);
            }
            query.append_pair("tty", "false");
        }
        Ok(url)
    }
}

#[async_trait]
impl CloudProvider for FlyProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Fly
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            fork: true,
            readable_spend_limit: true,
            usage_api: true,
            egress_control: true,
        }
    }

    async fn create(&self, spec: &CreateSpec) -> Result<EnvironmentInfo, CloudError> {
        let token = self.token(Op::Create).await?;
        self.client.create(&token, spec).await
    }

    async fn fork(
        &self,
        from: &CheckpointRef,
        spec: &CreateSpec,
    ) -> Result<EnvironmentInfo, CloudError> {
        let token = self.token(Op::Fork).await?;
        self.client.fork(&token, from, spec).await
    }

    async fn checkpoint(
        &self,
        env: &EnvironmentId,
        comment: Option<&str>,
    ) -> Result<CheckpointId, CloudError> {
        let token = self.token(Op::Checkpoint).await?;
        self.client.checkpoint(&token, env, comment).await
    }

    async fn sleep(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        let token = self.token(Op::Sleep).await?;
        self.client.sleep(&token, env).await
    }

    async fn wake(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        let token = self.token(Op::Wake).await?;
        self.client.wake(&token, env).await
    }

    async fn destroy(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        let token = self.token(Op::Destroy).await?;
        self.client.destroy(&token, env).await
    }

    async fn list(&self) -> Result<Vec<EnvironmentInfo>, CloudError> {
        let token = self.token(Op::List).await?;
        self.client.list(&token).await
    }

    async fn usage(&self, query: &UsageQuery) -> Result<UsageReport, CloudError> {
        let token = self.token(Op::Usage).await?;
        self.client.usage(&token, query).await
    }

    async fn spend_limit(&self, env: &EnvironmentId) -> Result<SpendLimit, CloudError> {
        let token = self.token(Op::SpendLimit).await?;
        self.client.spend_limit(&token, env).await
    }

    async fn exec(&self, env: &EnvironmentId, spec: &ExecSpec) -> Result<ExecStream, CloudError> {
        // Everything is checked before the first connection.
        let name = ids::sprite_name(env)?;
        let token = self.token(Op::Exec).await?;
        let carries_token = |text: &str| text.contains(token.expose());
        if spec.argv().iter().any(|argument| carries_token(argument))
            || spec.envs().iter().any(|(_, value)| carries_token(value))
            || spec.cwd().is_some_and(|cwd| carries_token(cwd.as_str()))
        {
            return Err(CloudError::InvalidInput { what: "command" });
        }
        let root = workspace::root(self.workspace_base.as_deref(), name)?;
        let directory = workspace::directory(&root, spec.cwd())?;
        let command = self.exec_url(name, spec.argv(), spec.envs(), Some(&directory))?;
        if command.query().map_or(0, str::len) > MAX_QUERY {
            return Err(CloudError::InvalidInput { what: "command" });
        }

        let asked = spec.cwd().map(|_| directory.as_str());
        let check = self.exec_url(name, &workspace::check(&root, asked), &[], None)?;
        workspace::prepare(&self.endpoint, &check, &token, asked.is_some()).await?;
        self.endpoint
            .open(&command, &token, SessionKind::Main)
            .await
    }
}
