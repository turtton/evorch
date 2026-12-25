//! The product client of the SDK backend in its live configuration, run against a synthetic
//! dedicated profile and a loopback TLS stand-in of the official hosts (`#[path]` shared): the
//! launch, the credential check, the sandbox and the relay are the product's; only the
//! destination is redirected (a test-only feature) and every credential is made when the test
//! runs. No real account and no real service is involved.
//!
//! A rig owns process-wide state (the host services, the redirect of the live hosts): run these
//! tests with nextest, which gives each test a process of its own (the CI does); two rigs in one
//! process, as plain `cargo test` threads would make, are not supported.
#![allow(dead_code)]

use std::path::PathBuf;

use providers::{
    ChatRequest, ChatResponse, ContentBlock, Message, ObservationContext, ProviderAuth,
    ProviderClient, ProviderError, Role, ToolSpec,
    provider::claude_agent_sdk::{
        AccountId, ClaudeAgentSdkClient, LoopbackUpstream, OFFLINE_ACCOUNT_ID, SdkLaunch,
        SdkSettings, install_host_services,
        measure::{
            driver::{ClientDriver, RequestShape},
            fixture::MAX_OUTPUT_TOKENS,
        },
        open_bundles_outside_the_store_for_tests, redirect_live_launches_to,
    },
};
use sandbox::SpawnLedger;
use serde_json::json;

use super::{
    mock::Mock,
    profile::{Profile, private_dir},
};

pub const MODEL: &str = "claude-sonnet-5-6";
pub const SYSTEM: &str = "You are a measurement fixture. Answer as briefly as you can.";

pub struct LiveRig {
    pub mock: Mock,
    pub profile: Profile,
    pub client: ClaudeAgentSdkClient,
    pub settings: SdkSettings,
    pub auth: ProviderAuth,
    pub ledger: SpawnLedger,
    pub account: AccountId,
    pub base: PathBuf,
    _root: tempfile::TempDir,
    _work: tempfile::TempDir,
}

/// What a rig is made of; the defaults are a valid plan login the profile belongs to.
pub struct RigSpec {
    pub subscription: &'static str,
    pub expired: bool,
    /// The account the run is bound to; `None` is the profile's own.
    pub expected: Option<AccountId>,
    /// A stand-in bundle (a test's own, outside the Nix store) in place of the pinned one.
    pub bundle: Option<PathBuf>,
    /// The offline launch (dummy credential, the stand-in as the only upstream): the positive
    /// control of a check that the live launch passes.
    pub offline: bool,
}

impl Default for RigSpec {
    fn default() -> Self {
        Self {
            subscription: "max",
            expired: false,
            expected: None,
            bundle: None,
            offline: false,
        }
    }
}

impl LiveRig {
    pub async fn new() -> Self {
        Self::with(RigSpec::default()).await
    }

    pub async fn with(spec: RigSpec) -> Self {
        let mock = Mock::start().await;
        let root = private_dir();
        let profile = Profile::create(root.path(), spec.subscription, spec.expired);
        if !spec.offline {
            profile.serve(&mock);
        }
        let work = tempfile::Builder::new()
            .prefix("sdk")
            .tempdir_in(crate::mock::SHORT_TMP)
            .unwrap();
        let ca = work.path().join("ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let ledger = SpawnLedger::new();
        let base = work.path().join("sdk");
        install_host_services(ledger.clone(), &base).unwrap();
        redirect_live_launches_to(Some(LoopbackUpstream::new(mock.addr, ca.clone()).unwrap()));
        let ca_for_offline = ca;
        let account = profile.account();
        let expected = spec.expected.unwrap_or_else(|| account.clone());
        if spec.bundle.is_some() {
            open_bundles_outside_the_store_for_tests(true);
        }
        let bundle_dir = spec.bundle.clone().unwrap_or_else(|| {
            std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE")
                .map(PathBuf::from)
                .expect("EVORCH_CLAUDE_AGENT_SDK_BUNDLE must name the output of `nix build .#claude-agent-sdk-bridge`; these tests never skip")
        });
        let settings = SdkSettings {
            profile: "claude".into(),
            account_id: if spec.offline {
                OFFLINE_ACCOUNT_ID.to_owned()
            } else {
                expected.as_str().to_owned()
            },
            models: vec![MODEL.into()],
            bundle_dir,
            launch: if spec.offline {
                SdkLaunch::Offline {
                    addr: mock.addr,
                    ca: ca_for_offline,
                }
            } else {
                SdkLaunch::Live {
                    store: profile.dir.clone(),
                    expected,
                }
            },
        };
        Self {
            mock,
            client: ClaudeAgentSdkClient::new(settings.clone(), None),
            settings,
            auth: ProviderAuth::new(if spec.offline {
                OFFLINE_ACCOUNT_ID
            } else {
                account.as_str()
            }),
            profile,
            ledger,
            account,
            base,
            _root: root,
            _work: work,
        }
    }

    /// The harness's driver over a client of its own, with the instructions and catalog of
    /// [`Self::request`], and the local check of the host side before any reservation.
    pub fn driver(&self) -> ClientDriver<ClaudeAgentSdkClient> {
        let settings = self.measured_settings();
        self.driver_unchecked().with_local_check(settings)
    }

    /// The measurement is always the measured launch: a credential that needed a refresh
    /// while a session started ends the start before any input is handed over.
    fn measured_settings(&self) -> SdkSettings {
        let mut settings = self.settings.clone();
        if let SdkLaunch::Live { store, expected } = settings.launch.clone() {
            settings.launch = SdkLaunch::LiveMeasured { store, expected };
        }
        settings
    }

    /// [`Self::driver`] without the local check: what the harness did before it, to meet a
    /// launch failure at the first call.
    pub fn driver_unchecked(&self) -> ClientDriver<ClaudeAgentSdkClient> {
        let tools = Self::request("shape", &[]).tools;
        ClientDriver::new(
            ClaudeAgentSdkClient::new(self.measured_settings(), None),
            self.auth.clone(),
            RequestShape {
                model: MODEL.into(),
                system: SYSTEM.into(),
                tools,
                reasoning_effort: "low".into(),
            },
            true,
        )
    }

    pub fn text(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    /// A request of `run_id` carrying the whole conversation so far.
    pub fn request(run_id: &str, conversation: &[Message]) -> ChatRequest {
        let mut messages = vec![Self::text(Role::System, SYSTEM)];
        messages.extend_from_slice(conversation);
        ChatRequest {
            sdk_boundary: None,
            responses_replay: None,
            model: MODEL.into(),
            messages,
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "A host tool of the stage 2 measurement fixture".into(),
                description_overridden: false,
                codex_nullable_closed_v1: false,
                input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
            }],
            temperature: None,
            max_tokens: Some(MAX_OUTPUT_TOKENS),
            reasoning_effort: Some("low".into()),
            service_tier: None,
            access_program: None,
            output_schema: None,
            tool_choice: None,
            observation: Some(ObservationContext {
                run_id: run_id.into(),
                ..Default::default()
            }),
        }
    }

    pub async fn send(
        &self,
        run_id: &str,
        conversation: &[Message],
    ) -> Result<ChatResponse, ProviderError> {
        self.client
            .send(&self.auth, &Self::request(run_id, conversation))
            .await
    }

    /// Waits long enough for a send the CLI makes on its own (a retry) to have arrived.
    pub async fn settle(&self) {
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    }
}
