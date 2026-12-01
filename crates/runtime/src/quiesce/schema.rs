use crate::RunId;
use serde::{Deserialize, Serialize};

use super::InactiveCompactions;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum QuiesceState {
    #[default]
    Running,
    Quiescing,
    WaitingForSafePoints,
    Checkpointed,
    Failed {
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    OperatorStopped,
    CliDisconnected,
    Cancelled,
    Terminal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ResumeWait {
    Admission,
    AdmissionQueued,
    Activity { activity: event_bus::RunActivity },
    SafePoint,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurableInput {
    pub id: String,
    pub text: String,
    pub trusted_user: bool,
    pub model_preference_update: crate::ModelPreferenceUpdate,
}

/// Exact provider input, after route/tool/image selection. Request metadata skipped
/// by ChatRequest's wire serde is stored separately. No credentials or clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderInput {
    pub profile: String,
    pub protocol: model::ApiProtocol,
    pub edit_tool: config::EditToolConfig,
    pub affinity_key: String,
    pub request: providers::ChatRequest,
    pub replay: Option<providers::responses_replay::ResponsesReplayContext>,
}

impl ProviderInput {
    pub(crate) fn member_key(&self) -> routing::MemberKey {
        let model = self
            .replay
            .as_ref()
            .map_or(self.request.model.as_str(), |metadata| {
                metadata.route_model.as_str()
            });
        let speed = match self.replay.as_ref().map(|metadata| metadata.speed) {
            None | Some(providers::ResponsesSpeed::Standard) => config::ModelSpeed::Standard,
            Some(providers::ResponsesSpeed::Fast) => config::ModelSpeed::Fast,
            Some(providers::ResponsesSpeed::Ultrafast) => config::ModelSpeed::Ultrafast,
        };
        let daybreak = match self.request.access_program {
            None => config::DaybreakAccess::Off,
            Some(providers::DaybreakProgram::Blue) => config::DaybreakAccess::Blue,
            Some(providers::DaybreakProgram::Red) => config::DaybreakAccess::Red,
        };
        routing::member_key(
            &self.profile,
            model,
            config::ModelAttributes::new(speed, daybreak),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeIntent {
    pub version: u32,
    pub run_id: RunId,
    pub incarnation: String,
    pub parent_run_id: Option<RunId>,
    pub role: String,
    pub wait: ResumeWait,
    /// An unregistered run has not appended its starting input yet.
    pub initial_input: Option<DurableInput>,
    pub inputs: Vec<DurableInput>,
    pub active: bool,
    #[serde(default)]
    pub replay_secret_detected: bool,
    /// Deferred user Continue evidence, not authority to resume after a restart.
    pub resume_requested: bool,
    pub stop_reason: Option<StopReason>,
    pub checkpoint: Option<crate::checkpoint::RunCheckpoint>,
    pub snapshot: Option<crate::checkpoint::SnapshotReference>,
    pub tool_intent: Vec<crate::restore::InterruptedToolCall>,
    pub provider_input: Option<ProviderInput>,
    /// These are explicit replacement boundaries, never inferred from reconnect.
    pub boundary_pending: bool,
    pub responses_replay: crate::ResponsesReplayState,
    pub compactions: Vec<crate::CompactionCheckpoint>,
    pub route_pins: Vec<crate::RoutePinRecord>,
}

impl ResumeIntent {
    pub(crate) fn revoke_replay(&mut self) {
        self.replay_secret_detected = true;
        self.provider_input = None;
        self.checkpoint = None;
        self.compactions.clear();
        self.responses_replay = Default::default();
        self.route_pins.clear();
        self.boundary_pending = false;
    }

    pub(crate) fn validate_replay(&self) -> Result<bool, storage::StorageError> {
        storage::resume_intent::validate_replay(&storage::resume_intent::ResumeIntentRecord {
            run_id: self.run_id.to_string(),
            incarnation: self.incarnation.clone(),
            payload: serde_json::to_string(self).map_err(|_| {
                storage::StorageError::Serialization("invalid resume intent".into())
            })?,
        })
    }

    pub(crate) fn terminal_replay_revoked(&self) -> bool {
        let mut terminal = self.clone();
        terminal.revoke_replay();
        terminal.active = false;
        terminal.resume_requested = false;
        self.stop_reason.is_none() && *self == terminal
    }

    /// Re-admission loads history and compactions from the run-context snapshot,
    /// not from the intent. Keep tools: capture and cache diagnostics use the
    /// exact previously sent catalog, including for terminal graph members.
    pub(super) fn release_inactive_payloads(&mut self, compactions: InactiveCompactions) {
        if self.active {
            return;
        }
        if let Some(input) = &mut self.provider_input {
            input.request.messages = Vec::new();
        }
        if matches!(compactions, InactiveCompactions::Release) {
            self.compactions = Vec::new();
        }
    }
    pub(crate) fn decode(row: storage::resume_intent::ResumeIntentRecord) -> Result<Self, String> {
        let intent: Self = serde_json::from_str(&row.payload)
            .map_err(|_| "invalid resume intent payload".to_owned())?;
        if intent.version != 1
            || intent.run_id.to_string() != row.run_id
            || intent.incarnation != row.incarnation
        {
            return Err("invalid resume intent identity/version".into());
        }
        Ok(intent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A provider input as a build before speed and Daybreak attributes saved it: neither the
    /// request nor the replay metadata names an attribute. The literal is the old on-disk form.
    const LEGACY_INPUT: &str = r#"{
        "profile": "codex-personal",
        "protocol": "openai-responses",
        "edit_tool": "apply-patch",
        "affinity_key": "run-1",
        "request": {"model": "gpt-6-sol", "messages": [], "output_schema": null},
        "replay": {"route_model": "gpt-6-sol", "speed": "standard", "expected_scope": null}
    }"#;

    fn key(
        profile: &str,
        model: &str,
        speed: config::ModelSpeed,
        daybreak: config::DaybreakAccess,
    ) -> routing::MemberKey {
        routing::member_key(
            profile,
            model,
            config::ModelAttributes::new(speed, daybreak),
        )
    }

    #[test]
    fn a_provider_input_saved_without_attributes_is_the_standard_off_member() {
        let input: ProviderInput = serde_json::from_str(LEGACY_INPUT).unwrap();
        assert_eq!(
            input.member_key(),
            key(
                "codex-personal",
                "gpt-6-sol",
                config::ModelSpeed::Standard,
                config::DaybreakAccess::Off
            )
        );
    }

    #[test]
    fn the_member_is_read_from_what_was_sent_not_from_the_current_config() {
        let mut input: ProviderInput = serde_json::from_str(LEGACY_INPUT).unwrap();
        input.request.access_program = Some(providers::DaybreakProgram::Red);
        input.replay.as_mut().unwrap().speed = providers::ResponsesSpeed::Ultrafast;
        // A saved request without replay metadata still reads its slug and program.
        let mut bare = input.clone();
        bare.replay = None;
        assert_eq!(
            input.member_key(),
            key(
                "codex-personal",
                "gpt-6-sol",
                config::ModelSpeed::Ultrafast,
                config::DaybreakAccess::Red
            )
        );
        assert_eq!(
            bare.member_key(),
            key(
                "codex-personal",
                "gpt-6-sol",
                config::ModelSpeed::Standard,
                config::DaybreakAccess::Red
            )
        );
        // The round trip keeps the attributes, and standard/off still writes the old form.
        let saved: ProviderInput =
            serde_json::from_str(&serde_json::to_string(&input).unwrap()).unwrap();
        assert_eq!(saved.member_key(), input.member_key());
        let legacy: ProviderInput = serde_json::from_str(LEGACY_INPUT).unwrap();
        let written = serde_json::to_value(&legacy).unwrap();
        assert!(written["request"].get("access_program").is_none());
    }
}
