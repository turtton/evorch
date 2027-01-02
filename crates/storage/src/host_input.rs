//! Delivery receipts for host chat input (one per GUI submission).

use crate::StorageError;

/// How far one host submission got towards its agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostInputStatus {
    /// The runtime took it; the run may still hold it in its inbox.
    Accepted,
    /// The host withdrew it before context adoption. Never shown in history.
    Withdrawn,
    /// A committed run context snapshot contains it.
    Delivered,
    /// Its run ended before reading it.
    Dropped,
    /// The runtime could not tell whether the agent received it.
    Unknown,
}

impl HostInputStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Withdrawn => "withdrawn",
            Self::Delivered => "delivered",
            Self::Dropped => "dropped",
            Self::Unknown => "unknown",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "accepted" => Self::Accepted,
            "withdrawn" => Self::Withdrawn,
            "delivered" => Self::Delivered,
            "dropped" => Self::Dropped,
            "unknown" => Self::Unknown,
            _ => return None,
        })
    }

    /// Every state but `Accepted` is final.
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Accepted)
    }
}

/// Prompt ID prefix every cloud recovery notice receipt carries: its ID is the notice ID.
/// Only this kind is required to use it; other kinds keep accepting any ID.
pub const CLOUD_RECOVERY_PREFIX: &str = "cloud-recovery-";
const INTERRUPTION_ID_MAX_BYTES: usize = 256;

/// What storage holds under one cloud recovery notice ID, read column by column: a column
/// of another type, or text that is not UTF-8, is `None` in its own row only. The input
/// text is never returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeReceiptRow {
    pub prompt_id: String,
    pub run_id: Option<String>,
    pub status: Option<String>,
    /// The stored provenance as it is, not yet decoded.
    pub provenance_text: Option<String>,
    pub text_empty: bool,
    pub evidence_null: bool,
}

/// A durable input receipt. For User provenance, `text` is kept verbatim so an
/// undelivered submission can be edited again. Lane notifications carry no human
/// text or approval evidence and survive host-input reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInputReceipt {
    pub provenance: HostInputProvenance,
    pub prompt_id: String,
    pub run_id: String,
    pub root_run_id: String,
    pub text: String,
    pub status: HostInputStatus,
    pub reason: Option<String>,
    pub accepted_at_ns: i64,
    pub status_at_ns: i64,
    /// The review evidence row this submission recorded, when it recorded one.
    pub evidence_id: Option<String>,
}

/// Human input delivery metadata without selecting text, images or evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInputReceiptHeader {
    pub prompt_id: String,
    pub run_id: String,
    pub status: HostInputStatus,
    pub reason: Option<String>,
}

/// The `Dropped` reason of an input whose run was refused by the Discord intake check,
/// so it never started.
pub const INTAKE_UNVERIFIED: &str = "intake_unverified";

/// A committed human submission or confirmed reminder delivery.
/// Texts larger than 16 KiB are read by ID through the ordinary receipt API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveredHostInput {
    pub prompt_id: String,
    pub run_id: String,
    pub text: Option<String>,
    pub text_bytes: u64,
    pub accepted_at_ns: i64,
    /// Earliest accepted human receipt in this run, including non-delivered states.
    pub first_in_run: bool,
    pub reminder: Option<crate::reminders::Reminder>,
    pub discord_report: Option<DiscordReport>,
}

/// What a delivered receipt of a Discord notice stands for once the ledger confirms it. Such a receipt
/// carries no text (its own text is empty): the history shows it as a row the host words from this.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum DiscordReport {
    /// The word a lead recorded for a candidate, in the intake's history.
    Outcome(DiscordOutcomeReport),
    /// The post a lead was handed, in the lead's history.
    Candidate(DiscordCandidateShown),
}

/// The word a lead recorded for a candidate the intake proposed, and the lead's conversation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DiscordOutcomeReport {
    pub candidate_id: String,
    /// The intake conversation the receipt was written for (the ledger's, not the receipt's claim).
    pub intake_thread: String,
    pub outcome: crate::discord_candidate::DiscordCandidateOutcome,
    pub lead_thread: String,
    /// The lead conversation's title as stored (cut at 256 characters), when it has one.
    pub lead_title: Option<String>,
}

/// A candidate the lead's run took into its history: where its intake and the saved read are, as the
/// ledger holds them, and the lead's conversation the receipt was written for.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DiscordCandidateShown {
    pub announcement: crate::discord_candidate::DiscordCandidateAnnouncement,
    pub lead_thread: String,
}

/// A [`DeliveredHostInput`] without its text, for every run at once.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeliveredHostInputHeader {
    pub prompt_id: String,
    pub run_id: String,
    pub accepted_at_ns: i64,
    pub text_bytes: u64,
    pub first_in_run: bool,
    pub is_reminder: bool,
    pub is_discord_report: bool,
}

/// What the runtime recorded for a submission: the host's own words and the
/// skills it attached to them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInputOrigin {
    pub prompt_id: String,
    pub text: String,
    pub skills: Vec<String>,
    /// Why the skill names could not be read for this submission alone (the
    /// text is still the receipt's); `skills` is empty then.
    pub unreadable: Option<String>,
}

impl HostInputReceipt {
    /// Applies the same text limits as review evidence: no truncation or redaction.
    ///
    /// # Errors
    /// Rejects an empty ID, oversized or secret-bearing text.
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.prompt_id.is_empty() || self.run_id.is_empty() || self.root_run_id.is_empty() {
            return Err(StorageError::Serialization(
                "host input receipt requires prompt, run and root IDs".into(),
            ));
        }
        if let HostInputProvenance::LaneNotification {
            notification_id,
            destination_thread_id,
        }
        | HostInputProvenance::HarnessNotice {
            notification_id,
            destination_thread_id,
        }
        | HostInputProvenance::Reminder {
            notification_id,
            destination_thread_id,
        }
        | HostInputProvenance::DiscordNotice {
            notification_id,
            destination_thread_id,
        }
        | HostInputProvenance::GithubNotice {
            notification_id,
            destination_thread_id,
        }
        | HostInputProvenance::GithubCandidate {
            candidate_id: notification_id,
            destination_thread_id,
        }
        | HostInputProvenance::GithubInbox {
            item_id: notification_id,
            destination_thread_id,
        }
        | HostInputProvenance::DiscordCandidate {
            candidate_id: notification_id,
            destination_thread_id,
        }
        | HostInputProvenance::DiscordOutcome {
            candidate_id: notification_id,
            destination_thread_id,
            ..
        } = &self.provenance
            && (notification_id.is_empty()
                || destination_thread_id.is_empty()
                || self.evidence_id.is_some()
                || !self.text.is_empty())
        {
            return Err(StorageError::Serialization(
                "non-user receipt cannot carry human text or approval evidence".into(),
            ));
        }
        if let HostInputProvenance::CloudRecoveryNotice { interruption_id } = &self.provenance
            && (interruption_id.is_empty()
                || interruption_id.len() > INTERRUPTION_ID_MAX_BYTES
                || !self.prompt_id.starts_with(CLOUD_RECOVERY_PREFIX)
                || self.status != HostInputStatus::Delivered
                || self.evidence_id.is_some()
                || !self.text.is_empty())
        {
            return Err(StorageError::Serialization(
                "cloud recovery receipt must be a delivered, bodiless notice of one interruption"
                    .into(),
            ));
        }
        for (field, text) in [
            ("text", Some(self.text.as_str())),
            ("reason", self.reason.as_deref()),
        ] {
            if let Some(text) = text {
                if text.len() > 256 * 1024 {
                    return Err(StorageError::Serialization(format!(
                        "host input receipt {field} exceeds 256 KiB"
                    )));
                }
                crate::entity::SecretGuard::from_env().check_text(
                    "host_input_receipt",
                    field,
                    text,
                )?;
            }
        }
        Ok(())
    }
}

/// A requested move of one receipt out of `Accepted`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInputTransition {
    pub prompt_id: String,
    pub status: HostInputStatus,
    pub reason: Option<String>,
}

impl HostInputTransition {
    pub fn new(
        prompt_id: impl Into<String>,
        status: HostInputStatus,
        reason: Option<&str>,
    ) -> Self {
        Self {
            prompt_id: prompt_id.into(),
            status,
            reason: reason.map(String::from),
        }
    }
}

/// Receipt changes committed in the same transaction as a run context snapshot.
///
/// Only `Accepted` receipts move; a receipt already in a final state keeps it.
/// Unknown prompt IDs are ignored, so a snapshot never fails over a receipt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostInputWrite {
    /// New receipts, inserted as given. A duplicate prompt ID fails the write.
    pub inserts: Vec<HostInputReceipt>,
    pub transitions: Vec<HostInputTransition>,
    /// Before the inserts, mark this snapshot run's receipts that cannot be
    /// delivered by any earlier incarnation: `Accepted` ones, and `Delivered`
    /// ones missing from the snapshot's host inputs. Used when a run is restored.
    pub reconcile_reason: Option<String>,
}

impl HostInputWrite {
    pub fn is_empty(&self) -> bool {
        self.inserts.is_empty() && self.transitions.is_empty() && self.reconcile_reason.is_none()
    }

    pub(crate) fn accepts_user_input(&self) -> bool {
        self.inserts
            .iter()
            .any(|receipt| receipt.provenance == HostInputProvenance::User)
    }
}

/// Lane and harness notifications are durable input, never human intent or approval.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostInputProvenance {
    #[default]
    User,
    HarnessNotice {
        notification_id: String,
        destination_thread_id: String,
    },
    Reminder {
        notification_id: String,
        destination_thread_id: String,
    },
    /// A bodiless Discord new-message notice. External activity, never the owner's input.
    DiscordNotice {
        notification_id: String,
        destination_thread_id: String,
    },
    /// A bodiless GitHub new-item notice. External activity, never the owner's input.
    GithubNotice {
        notification_id: String,
        destination_thread_id: String,
    },
    /// A GitHub candidate the intake proposed, shown to the lead: outside activity the owner did
    /// not ask for. Never the owner's input, a request, an approval or an answer.
    GithubCandidate {
        candidate_id: String,
        destination_thread_id: String,
    },
    /// A lead's state word or instruction about a GitHub candidate, or a host fact about its
    /// route, shown to the intake. Never the owner's input, a request, an approval or an answer.
    GithubInbox {
        item_id: String,
        destination_thread_id: String,
    },
    /// A bodiless Discord candidate: outside activity the owner did not ask for, shown to the lead
    /// the owner chose. Never the owner's input, a request, an approval or an answer.
    DiscordCandidate {
        candidate_id: String,
        destination_thread_id: String,
    },
    /// What the lead agent recorded of a candidate the intake proposed (`accepted`, `declined` or
    /// `completed`), shown to that intake: the lead's work state, never the owner's input, a
    /// request, an approval or an answer, and not outside activity either.
    DiscordOutcome {
        candidate_id: String,
        outcome: String,
        destination_thread_id: String,
    },
    LaneNotification {
        notification_id: String,
        destination_thread_id: String,
    },
    /// The host's recovery notice of an interrupted cloud tool call, taken into the run
    /// history (ADR 0056 §10). Never the owner's input: the receipt only proves that the
    /// notice was adopted once.
    CloudRecoveryNotice { interruption_id: String },
}

/// A chat message a host accepted, kept so a resend under the same submission id can be
/// recognised after a restart.
///
/// `host_input_receipts` records the words of a message. This records its identity: the
/// fingerprint is a digest the host computes over every field of the message, so equal
/// fingerprints mean the same message and a different one never matches. The first record
/// for an id stays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostChatSubmission {
    pub submission_id: String,
    /// Digest of the whole message, computed by the host.
    pub fingerprint: String,
    /// The run the message went to.
    pub run_id: String,
    /// Who sent it, as the host serialised it.
    pub provenance_json: String,
    pub accepted_at_ns: i64,
}

impl HostChatSubmission {
    /// # Errors
    /// Rejects an empty id, fingerprint or run, and oversized fields.
    pub fn validate(&self) -> Result<(), StorageError> {
        let bad = |what: &str| StorageError::Serialization(format!("host chat submission: {what}"));
        if self.submission_id.is_empty() || self.run_id.is_empty() {
            return Err(bad("requires submission and run IDs"));
        }
        if self.fingerprint.is_empty() || self.fingerprint.len() > 256 {
            return Err(bad("fingerprint must be 1..=256 bytes"));
        }
        if self.provenance_json.len() > 4096 {
            return Err(bad("provenance is too large"));
        }
        Ok(())
    }
}

/// What storage knows about one submission id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostChatSubmissionState {
    Live(HostChatSubmission),
    /// The run it went to was deleted (its thread is tombstoned). Nothing about the
    /// message is returned; a physical reclaim removes the row altogether.
    Deleted(String),
}

/// Longest preview kept with a submission, in bytes.
pub const HOST_INPUT_PREVIEW_BYTES: usize = 1024;
/// Longest words kept for editing, in bytes.
pub const HOST_INPUT_EDIT_TEXT_BYTES: usize = 256 * 1024;
const HOST_INPUT_EDIT_ATTACHMENTS: u32 = 1024;

/// What a client needs to edit or restore a submission after it was accepted: a short
/// preview for lists and, when the message carried attachments, the words as typed.
///
/// Written once with the submission record. Without attachments the receipt's own text
/// is those words, so none is kept here. Attachment bytes, paths and ids are never kept:
/// only how many there were.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostChatSubmissionEdit {
    /// The first [`HOST_INPUT_PREVIEW_BYTES`] bytes of the masked words, cut at a character.
    pub preview: String,
    pub preview_truncated: bool,
    pub image_count: u32,
    pub attachment_count: u32,
    /// The words before attachment paths were added; `Some` exactly when there are
    /// attachments (possibly empty). A row without edit data cannot be edited.
    pub original_text: Option<String>,
}

impl HostChatSubmissionEdit {
    /// Builds the edit data of a message: `text` as typed and its attachment counts. The
    /// preview is the *masked* words cut at a character: the whole text is masked first, so a
    /// secret that crosses the cut is not left half in the preview.
    /// `None` when the words are too large to keep for editing.
    pub fn new(text: &str, image_count: u32, attachment_count: u32) -> Option<Self> {
        if text.len() > HOST_INPUT_EDIT_TEXT_BYTES {
            return None;
        }
        let masked = secret_guard::SecretRedactor::from_env().redact(text).text;
        let mut end = masked.len().min(HOST_INPUT_PREVIEW_BYTES);
        while !masked.is_char_boundary(end) {
            end -= 1;
        }
        Some(Self {
            preview: masked[..end].to_owned(),
            preview_truncated: end < masked.len(),
            image_count,
            attachment_count,
            original_text: (attachment_count > 0).then(|| text.to_owned()),
        })
    }

    /// # Errors
    /// Rejects oversized or inconsistent edit data and secret-bearing text.
    pub fn validate(&self) -> Result<(), StorageError> {
        let bad = |what: &str| {
            StorageError::Serialization(format!("host chat submission edit data: {what}"))
        };
        if self.preview.len() > HOST_INPUT_PREVIEW_BYTES {
            return Err(bad("preview is too large"));
        }
        if self.image_count > self.attachment_count
            || self.attachment_count > HOST_INPUT_EDIT_ATTACHMENTS
        {
            return Err(bad("inconsistent attachment counts"));
        }
        if self.original_text.is_some() != (self.attachment_count > 0) {
            return Err(bad("words are kept exactly when there are attachments"));
        }
        if let Some(original) = &self.original_text
            && original.len() > HOST_INPUT_EDIT_TEXT_BYTES
        {
            return Err(bad("words are too large"));
        }
        let guard = crate::entity::SecretGuard::from_env();
        guard.check_text("host_chat_submission", "preview", &self.preview)?;
        if let Some(original) = &self.original_text {
            guard.check_text("host_chat_submission", "original_text", original)?;
        }
        Ok(())
    }
}

/// The list-sized part of a submission's edit data, for one id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInputPreview {
    pub submission_id: String,
    pub preview: String,
    pub preview_truncated: bool,
    pub image_count: u32,
    pub attachment_count: u32,
}

/// One submission's words for editing, read by id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInputDraft {
    pub run_id: String,
    pub status: HostInputStatus,
    /// `None` when the words exceed [`HOST_INPUT_EDIT_TEXT_BYTES`]; they are not read then.
    pub text: Option<String>,
    pub text_bytes: u64,
    pub image_count: u32,
    pub attachment_count: u32,
}
