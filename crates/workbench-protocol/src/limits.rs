//! Static bounds every peer enforces regardless of the negotiated
//! [`WireLimits`](crate::handshake::WireLimits).
//!
//! The text limits are chosen so the largest valid command still fits the
//! default frame once JSON escaping (at most 2x, because control characters
//! other than `\t`, `\n` and `\r` are rejected) is applied. A test pins that.

/// Maximum complete approval input size, independent of chunk size.
pub const MAX_APPROVAL_INPUT_BYTES: usize = 1024 * 1024;

/// Longest identifier, in bytes.
pub const MAX_ID_BYTES: usize = 128;
/// Longest lesson id ([`MemoryId`](crate::ids::MemoryId)), in bytes; every other id keeps
/// [`MAX_ID_BYTES`].
///
/// A lesson id is `{repository slug}:{task id}:{slot}` or `…:op{slot}`: the slug and the
/// task id plus at most 5 bytes. The longest task id is a goal learning's
/// `goal-learning:{goal id, 128}:{epoch, 20 digits}` (163 bytes), so an id is at most the
/// slug plus 168 bytes. The slug is not limited where it is made; 255 bytes covers a
/// directory name. A lesson with a longer id is left out of the memory list and counted.
pub const MAX_MEMORY_ID_BYTES: usize = 512;
const _: () = assert!(MAX_MEMORY_ID_BYTES >= 168 + 255);
/// Longest short name (profile, model, skill, role label, tool name), in bytes.
pub const MAX_NAME_BYTES: usize = 256;
/// Longest single-line title or summary, in bytes.
pub const MAX_TITLE_BYTES: usize = 1024;
/// Longest question title, in bytes. This is what the core stores for a question, so a
/// stored title reaches a client whole instead of being cut at [`MAX_TITLE_BYTES`].
pub const MAX_QUESTION_TITLE_BYTES: usize = 4096;
/// Longest question heading, in bytes.
pub const MAX_QUESTION_HEADING_BYTES: usize = 128;
/// Longest question body, in bytes.
pub const MAX_QUESTION_BODY_BYTES: usize = 4096;
/// Longest answer to one question, in bytes. Lane delivery pages are 16 KiB and a forwarded
/// answer is presented as raw text, so 12 KiB still fits one page with its frame. The core's
/// own bound (`storage::MAX_USER_ANSWER_BYTES`) must stay equal to this.
pub const MAX_QUESTION_ANSWER_BYTES: usize = 12 * 1024;
/// Most questions one `ask_user` call creates.
pub const MAX_QUESTION_GROUP_SIZE: usize = 5;
/// Longest note a lead leaves when it routes a group to the user, in bytes.
pub const MAX_LEAD_NOTE_BYTES: usize = 2048;
/// Most reports one question group context lists.
pub const MAX_QUESTION_CONTEXT_REPORTS: usize = 12;
/// Longest chat message or answer, in bytes.
pub const MAX_TEXT_BYTES: usize = 256 * 1024;
/// Longest goal objective, in bytes.
pub const MAX_OBJECTIVE_BYTES: usize = 128 * 1024;
/// Longest inline message in a committed-history page; longer ones use a `BodyRef`.
pub const MAX_INLINE_MESSAGE_BYTES: usize = 16 * 1024;
/// Most skill names on one chat submission.
pub const MAX_SKILLS: usize = 32;
/// Most image references on one chat submission.
pub const MAX_IMAGES: usize = 16;
/// Most packet/issue references on one goal.
pub const MAX_REFERENCES: usize = 32;
/// Longest packet/issue reference value, in bytes.
pub const MAX_REFERENCE_BYTES: usize = 512;
/// Most constraints on one goal.
pub const MAX_CONSTRAINTS: usize = 32;
/// Longest single constraint, in bytes.
pub const MAX_CONSTRAINT_BYTES: usize = 2048;
/// Most options on one question.
pub const MAX_OPTIONS: usize = 32;
/// Longest single question option, in bytes.
pub const MAX_OPTION_BYTES: usize = 1024;
/// Longest media type, in bytes.
pub const MAX_MIME_BYTES: usize = 127;
/// Most items a client may request, and a server may return, in one page.
pub const MAX_PAGE_SIZE: u32 = 200;
/// Page size used when a client has no preference.
pub const DEFAULT_PAGE_SIZE: u32 = 50;
/// Smallest body chunk a client may request; large enough for any UTF-8 scalar
/// so a reader always makes progress.
pub const MIN_BODY_CHUNK_BYTES: u32 = 4;
/// Largest frame any peer accepts, whatever the other side advertises.
pub const HARD_MAX_FRAME_BYTES: u32 = 16 * 1024 * 1024;
/// Default and largest advertised body chunk.
pub const DEFAULT_BODY_CHUNK_BYTES: u32 = 64 * 1024;
/// Default maximum frame.
pub const DEFAULT_FRAME_BYTES: u32 = 1024 * 1024;
