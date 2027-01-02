//! Conversation namespace, shared by Desktop, Web and CLI: creating, sending
//! to and reading a conversation, its attachments and its input receipts.
//!
//! No client paths are accepted for attachments. A project root is only a
//! lookup in host declarations, not a trust declaration or a request to add
//! project settings.
use crate::{
    commands::{
        AttachmentRef, ContinueChat, ForkSeed, SendChat, SubmitGoal, ThreadTarget, WithdrawFollowUp,
    },
    handshake::{Capability, WireLimits},
    ids::{AttachmentId, OperationId, ProjectId, ReminderId, RunId, SubmissionId, ThreadId},
    queries::{ReadCommittedHistory, ThreadQuery},
    validation::{ValidationError, check_line, check_text},
    views::{CommittedMessage, InputReceipt, MessageRole, Page},
    wire::{Revision, UnixMillis},
};
use serde::{Deserialize, Serialize};

pub mod compaction;
pub mod composing;
pub mod input_draft;
pub mod reminders;
pub use compaction::{CompactionLiveState, CompactionLiveView, CompactionPath};
pub use composing::{
    ComposingPreview, MAX_ARGUMENTS_TAIL_BYTES, MAX_PREPARING_TOOLS, PreparingTool,
    ReasoningPreview,
};
pub use input_draft::{GetInputDraft, InputDraft, MAX_INPUT_DRAFT_BYTES};
pub use reminders::*;

/// Largest attachment that is not a video. Uploads travel in chunks of
/// [`ATTACHMENT_CHUNK_BYTES`], whose base64 stays below the default 1 MiB frame.
pub const ATTACHMENT_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Largest video attachment.
pub const VIDEO_ATTACHMENT_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Unsent uploads above [`ATTACHMENT_FILE_BYTES`] that one thread may hold.
pub const THREAD_PENDING_LARGE_VIDEOS: usize = 2;
pub const ATTACHMENT_CHUNK_BYTES: usize = 256 * 1024;
pub const MAX_ATTACHMENT_CHUNK_BASE64_BYTES: usize = (256 * 1024_usize).div_ceil(3) * 4;
pub const MAX_PROJECT_ROOT_BYTES: usize = 4096;
/// Identity used by the host-owned setup workspace, never a user project.
pub const SETUP_PROJECT_ID: &str = "evorch-support";

/// What an attachment is, which decides its size limit. Only the extension of the
/// display filename counts: neither the media type hint nor the bytes are looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    File,
    Video,
}

impl AttachmentKind {
    #[must_use]
    pub fn of(filename: &str) -> Self {
        match video_media_type(filename) {
            Some(_) => Self::Video,
            None => Self::File,
        }
    }

    #[must_use]
    pub const fn max_file_bytes(self) -> u64 {
        match self {
            Self::File => ATTACHMENT_FILE_BYTES,
            Self::Video => VIDEO_ATTACHMENT_FILE_BYTES,
        }
    }

    /// Why a declaration above [`Self::max_file_bytes`] is refused.
    #[must_use]
    pub const fn oversize_reason(self) -> &'static str {
        match self {
            Self::File => {
                "attachment exceeds 8 MiB; only videos (mp4, m4v, mov, webm, mkv) may be up to 50 MiB"
            }
            Self::Video => "video attachment exceeds 50 MiB",
        }
    }
}

/// The media type of a video filename, `None` for anything else. The extensions are
/// the containers the core's video reader opens.
#[must_use]
pub fn video_media_type(filename: &str) -> Option<&'static str> {
    let (_, extension) = filename.rsplit_once('.')?;
    [
        ("mp4", "video/mp4"),
        ("m4v", "video/mp4"),
        ("mov", "video/quicktime"),
        ("webm", "video/webm"),
        ("mkv", "video/x-matroska"),
    ]
    .into_iter()
    .find(|(known, _)| extension.eq_ignore_ascii_case(known))
    .map(|(_, media_type)| media_type)
}

/// A large upload counts against [`THREAD_PENDING_LARGE_VIDEOS`] instead of the
/// thread's pending byte limit. Only a video may be this large.
#[must_use]
pub const fn is_large(byte_length: u64) -> bool {
    byte_length > ATTACHMENT_FILE_BYTES
}

/// Wire names of the namespace's commands.
pub const COMMAND_OPERATIONS: &[&str] = &[
    "resolve_project",
    "start_setup",
    "create_execution",
    "branch_thread",
    "create_goal",
    "begin_attachment",
    "append_attachment",
    "finish_attachment",
    "discard_attachment",
    "send_chat",
    "continue_chat",
    "compact_chat",
    "deliver_follow_ups_next_turn",
    "withdraw_follow_up",
    "schedule_reminder",
    "cancel_reminder",
];
/// Wire names of the namespace's queries.
pub const QUERY_OPERATIONS: &[&str] = &[
    "get_input_receipts",
    "get_setup_review",
    "get_setup_availability",
    "get_input_draft",
    "read_committed_history",
    "list_reminders",
    "get_reminder_template",
    "preview_reminder_schedule",
];
/// Wire names of the namespace's events.
pub const EVENT_TYPES: &[&str] = &[
    "input_receipt_changed",
    "message_committed",
    "composing_changed",
    "compaction_changed",
    "setup_review_ready",
    "reminder_changed",
    "history_invalidated",
];
/// Tagged choices inside a command's payload that classification names (none).
pub const NESTED_COMMANDS: &[super::NestedOperation] = &[];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ConversationCommand {
    StartSetup(StartSetup),
    ResolveProject {
        root: String,
    },
    /// Client-generated ids make the first human input correlatable by receipt.
    CreateExecution(SendChat),
    /// Reserve a destination at an existing turn without submitting any input.
    BranchThread {
        project: ProjectId,
        thread: ThreadId,
        fork_seed: ForkSeed,
    },
    /// Start the goal entry point without a synthetic chat prompt.
    CreateGoal(SubmitGoal),
    BeginAttachment {
        project: ProjectId,
        thread: ThreadId,
        client_upload_id: String,
        filename: String,
        media_type_hint: String,
        byte_length: u64,
    },
    AppendAttachment {
        upload_id: AttachmentId,
        offset: u64,
        data_base64: String,
    },
    FinishAttachment {
        upload_id: AttachmentId,
    },
    DiscardAttachment {
        attachment_id: AttachmentId,
    },
    /// Send a user message to a thread.
    SendChat(SendChat),
    /// Ask the core to continue a thread. Automatic continuations are the
    /// core's own decision and cannot be requested by a client.
    ContinueChat(ContinueChat),
    CompactChat(ThreadTarget),
    DeliverFollowUpsNextTurn(ThreadTarget),
    /// Take back a queued follow-up that the agent has not adopted yet.
    WithdrawFollowUp(WithdrawFollowUp),
    ScheduleReminder(ScheduleReminder),
    CancelReminder(CancelReminder),
}

impl ConversationCommand {
    /// The capability a core must offer before this command may be sent.
    pub fn required_capability(&self) -> Capability {
        match self {
            Self::StartSetup(_) => Capability::SetupAssistant,
            Self::ResolveProject { .. }
            | Self::CreateExecution(_)
            | Self::BranchThread { .. }
            | Self::CreateGoal(_)
            | Self::BeginAttachment { .. }
            | Self::AppendAttachment { .. }
            | Self::FinishAttachment { .. }
            | Self::DiscardAttachment { .. } => Capability::Conversation,
            Self::SendChat(_) | Self::WithdrawFollowUp(_) => Capability::InputReceipts,
            Self::ContinueChat(_)
            | Self::CompactChat(_)
            | Self::DeliverFollowUpsNextTurn(_)
            | Self::ScheduleReminder(_)
            | Self::CancelReminder(_) => Capability::Commands,
        }
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::StartSetup(start) => {
                check_line("provider", &start.provider, 128, false)?;
                check_line("model", &start.model, 128, false)
            }
            Self::ResolveProject { root } => {
                check_line("root", root, MAX_PROJECT_ROOT_BYTES, false)
            }
            Self::CreateExecution(chat) | Self::SendChat(chat) => chat.validate(),
            Self::CreateGoal(goal) => goal.validate(),
            Self::BranchThread { fork_seed, .. } => fork_seed.validate(),
            Self::ContinueChat(chat) => {
                if chat.model_preference.is_some() {
                    Err(ValidationError::OutOfRange {
                        field: "model_preference",
                        reason: "ContinueChat cannot change selection; use SetThreadModelChoice",
                    })
                } else {
                    Ok(())
                }
            }
            Self::BeginAttachment {
                client_upload_id,
                filename,
                media_type_hint,
                byte_length,
                ..
            } => {
                check_line("client_upload_id", client_upload_id, 128, false)?;
                check_line("filename", filename, 255, false)?;
                check_line(
                    "media_type_hint",
                    media_type_hint,
                    crate::limits::MAX_MIME_BYTES,
                    true,
                )?;
                let kind = AttachmentKind::of(filename);
                if *byte_length > kind.max_file_bytes() {
                    return Err(ValidationError::OutOfRange {
                        field: "byte_length",
                        reason: kind.oversize_reason(),
                    });
                }
                Ok(())
            }
            Self::AppendAttachment { data_base64, .. } => check_text(
                "data_base64",
                data_base64,
                MAX_ATTACHMENT_CHUNK_BASE64_BYTES,
                true,
            ),
            Self::FinishAttachment { .. } => Ok(()),
            Self::ScheduleReminder(reminder) => reminder.validate(),
            Self::DiscardAttachment { .. }
            | Self::CompactChat(_)
            | Self::DeliverFollowUpsNextTurn(_)
            | Self::WithdrawFollowUp(_)
            | Self::CancelReminder(_) => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentLimits {
    /// The limit that applies to the upload just begun.
    pub file_bytes: u64,
    pub chunk_bytes: u64,
    pub thread_pending_count: u32,
    pub thread_pending_bytes: u64,
    pub store_pending_count: u32,
    pub store_pending_bytes: u64,
    pub thread_sent_bytes: u64,
}

/// What a conversation command answers with, beyond the common receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ConversationResult {
    SetupStarted {
        project: ProjectId,
        thread: ThreadId,
    },
    ProjectResolved {
        project: ProjectId,
    },
    AttachmentBegun {
        upload_id: AttachmentId,
        limits: AttachmentLimits,
    },
    AttachmentAppended {
        next_offset: u64,
    },
    AttachmentFinished(AttachmentRef),
    AttachmentDiscarded,
    ReminderScheduled {
        /// The management id: the reminder's own, or the series' for a recurring one.
        id: ReminderId,
        state: ReminderState,
        revision: Revision,
        now: UnixMillis,
        /// The first scheduled time.
        due_at: UnixMillis,
        /// The normalized rule, resolved zone and its origin, and the end, for a series.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repeat: Option<ReminderRepeatView>,
    },
    ReminderCancelled {
        id: ReminderId,
        state: ReminderState,
        revision: Revision,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ConversationQuery {
    GetSetupReview(ThreadQuery),
    GetSetupAvailability {},
    GetInputReceipts(ThreadQuery),
    /// The words of one input a person can edit or restore, read on demand.
    GetInputDraft(GetInputDraft),
    ReadCommittedHistory(ReadCommittedHistory),
    ListReminders(ListReminders),
    GetReminderTemplate(GetReminderTemplate),
    PreviewReminderSchedule(PreviewReminderSchedule),
}

impl ConversationQuery {
    pub fn required_capability(&self) -> Capability {
        match self {
            Self::GetSetupReview(_) | Self::GetSetupAvailability {} => Capability::SetupAssistant,
            Self::GetInputReceipts(_) | Self::GetInputDraft(_) => Capability::InputReceipts,
            Self::ReadCommittedHistory(_) => Capability::CommittedBodies,
            Self::ListReminders(_)
            | Self::GetReminderTemplate(_)
            | Self::PreviewReminderSchedule(_) => Capability::Queries,
        }
    }

    pub fn validate(&self, _limits: &WireLimits) -> Result<(), ValidationError> {
        match self {
            Self::GetSetupReview(_) | Self::GetSetupAvailability {} => Ok(()),
            Self::GetInputReceipts(q) => q.page.validate(),
            Self::GetInputDraft(_) | Self::GetReminderTemplate(_) => Ok(()),
            Self::ReadCommittedHistory(q) => q.page.validate(),
            Self::ListReminders(q) => q.page.validate(),
            Self::PreviewReminderSchedule(q) => q.validate(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ConversationReply {
    SetupReview { review: Option<SetupReview> },
    SetupAvailability { started_without_providers: bool },
    InputReceipts(Page<InputReceipt>),
    InputDraft(InputDraft),
    CommittedHistory(Page<CommittedMessage>),
    Reminders(ReminderPage),
    ReminderTemplate(ReminderTemplate),
    ReminderSchedulePreview(ReminderSchedulePreview),
}

impl ConversationReply {
    pub fn validate(&self, _limits: &WireLimits) -> Result<(), ValidationError> {
        match self {
            Self::SetupReview { review } => review.as_ref().map_or(Ok(()), SetupReview::validate),
            Self::SetupAvailability { .. } => Ok(()),
            Self::InputReceipts(page) => page.validate_with(InputReceipt::validate),
            Self::InputDraft(draft) => draft.validate(),
            Self::CommittedHistory(page) => page.validate_with(CommittedMessage::validate),
            Self::Reminders(page) => page.reminders.validate_with(ReminderView::validate),
            Self::ReminderTemplate(template) => template.validate(),
            Self::ReminderSchedulePreview(preview) => preview.validate(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
// A committed row is the common event and carries a compaction row's facts inline; boxing it
// would change every consumer for no wire difference.
#[allow(clippy::large_enum_variant)]
pub enum ConversationEvent {
    SetupReviewReady {
        review: SetupReview,
    },
    InputReceiptChanged {
        receipt: InputReceipt,
    },
    MessageCommitted {
        message: CommittedMessage,
    },
    ReminderChanged {
        thread: ThreadId,
        id: ReminderId,
        revision: Revision,
    },
    /// A delivery changed the order of a thread's committed history: the indices of rows the
    /// client already holds no longer name the same messages. The client reads this thread's
    /// history again and replaces what it holds. It is not a resynchronization: the
    /// subscription, its epoch and every other thread continue, and the rows committed in the
    /// same pass follow this event with their new indices.
    HistoryInvalidated {
        thread: ThreadId,
    },
    /// Replace everything the run shows while its model call is generated: the
    /// reply's text, its reasoning and the tool calls being prepared. It is a
    /// display-only, in-memory value: never stored, and not a committed message.
    /// `None` clears all of it; `Some` replaces all of it (it is not a delta), and
    /// `text: Some("")` is an empty reply that exists, not a clear.
    ///
    /// Some events clear one part of the same run's preview without a separate
    /// `None` event from the host, so a client and the host agree on what is shown:
    ///
    /// | event | removes | keeps |
    /// |---|---|---|
    /// | `MessageCommitted`, role `assistant` | `text` | `reasoning`, every tool |
    /// | `MessageCommitted`, role `reasoning` | `reasoning` | `text`, every tool |
    /// | `ExecutionEvent::ToolStarted`, or `MessageCommitted` with role `tool` | the tool whose `call_id` equals the event's call id | everything else; nothing changes if none matches |
    ///
    /// Calls are never matched by name or position. A preview left with no part
    /// does not exist, exactly as if it had been cleared. The host applies the same
    /// rule to what it believes is shown when it publishes the event.
    ComposingChanged {
        thread: ThreadId,
        run: RunId,
        preview: Option<ComposingPreview>,
    },
    /// Where one compaction operation of a run stands. Display-only and in memory: never
    /// stored. A `Running` preview replaces the previous one as a whole (it is not a delta).
    /// The row of a successful compaction is a `MessageCommitted` with role `compaction`; it
    /// is the record of the operation it names and takes the live card over. A card that ended
    /// without such a row (`DidNotComplete`, or a `Completed` whose row has not come) is not a
    /// history: a client drops it at the next committed `assistant` row of the same run or at
    /// the next compaction operation of the run, not at a `user` row, another run's row or a
    /// row it already held.
    CompactionChanged(CompactionLiveView),
}

impl ConversationEvent {
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::SetupReviewReady { review } => review.validate(),
            Self::InputReceiptChanged { receipt } => receipt.validate(),
            Self::MessageCommitted { message } if message.role == MessageRole::Reminder => {
                Err(ValidationError::Inconsistent {
                    field: "message",
                    reason: "scheduled reminder rows are read from history",
                })
            }
            Self::MessageCommitted { message } => message.validate(),
            Self::ReminderChanged { .. } | Self::HistoryInvalidated { .. } => Ok(()),
            Self::ComposingChanged { preview, .. } => {
                preview.as_ref().map_or(Ok(()), ComposingPreview::validate)
            }
            Self::CompactionChanged(compaction) => compaction.validate(),
        }
    }
}

use super::settings::SettingsRevision;

/// Identity and model selection only; all execution authority is host-owned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartSetup {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_ref: Option<crate::ids::OperationId>,
    pub thread: ThreadId,
    pub submission_id: SubmissionId,
    pub expected_revision: SettingsRevision,
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupReview {
    pub thread: ThreadId,
    pub prepare_id: OperationId,
    pub provider: String,
    pub revision: SettingsRevision,
}

impl SetupReview {
    fn validate(&self) -> Result<(), ValidationError> {
        check_line("provider", &self.provider, 128, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIDEOS: [&str; 6] = ["a.mp4", "A.MOV", "x.tar.webm", "v.m4v", ".mp4", "clip.mkv"];
    const OTHERS: [&str; 5] = ["a.mp4.txt", "mp4", "a.", "a.avi", "a.pdf"];

    #[test]
    fn only_the_extension_makes_an_attachment_a_video() {
        for name in VIDEOS {
            assert_eq!(AttachmentKind::of(name), AttachmentKind::Video, "{name}");
        }
        for name in OTHERS {
            assert_eq!(AttachmentKind::of(name), AttachmentKind::File, "{name}");
        }
        assert_eq!(video_media_type("A.MOV"), Some("video/quicktime"));
        assert_eq!(video_media_type("v.m4v"), Some("video/mp4"));
        assert_eq!(video_media_type("clip.mkv"), Some("video/x-matroska"));
        assert!(!is_large(ATTACHMENT_FILE_BYTES));
        assert!(is_large(ATTACHMENT_FILE_BYTES + 1));
    }

    #[test]
    fn a_begin_declaration_is_bounded_by_its_kind() {
        let validate = |filename: &str, byte_length| {
            ConversationCommand::BeginAttachment {
                project: ProjectId::new("project").unwrap(),
                thread: ThreadId::new("thread").unwrap(),
                client_upload_id: "draft".into(),
                filename: filename.into(),
                media_type_hint: "video/mp4".into(),
                byte_length,
            }
            .validate()
        };
        let refused = |reason| {
            Err(ValidationError::OutOfRange {
                field: "byte_length",
                reason,
            })
        };
        assert_eq!(validate("clip.mp4", VIDEO_ATTACHMENT_FILE_BYTES), Ok(()));
        assert_eq!(
            validate("clip.mp4", VIDEO_ATTACHMENT_FILE_BYTES + 1),
            refused("video attachment exceeds 50 MiB")
        );
        // The media type hint does not raise the limit.
        assert_eq!(validate("clip.txt", ATTACHMENT_FILE_BYTES), Ok(()));
        assert_eq!(
            validate("clip.txt", ATTACHMENT_FILE_BYTES + 1),
            refused(
                "attachment exceeds 8 MiB; only videos (mp4, m4v, mov, webm, mkv) may be up to 50 MiB"
            )
        );
    }
}
