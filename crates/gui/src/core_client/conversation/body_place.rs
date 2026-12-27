//! Where a thread view draws the words of a message sent from here: in one place, decided as
//! the frame is drawn from what the frame draws. Its committed row comes first, then the preview
//! of its line in the queue, then its bubble.
use workbench_protocol::ids::ThreadId;
use workbench_protocol::views::InputReceiptState;

use super::{ConversationIo, queue};
use crate::core_client::transcript;
use crate::core_client::web_shell::outbox::Place;

pub(super) fn place(io: &ConversationIo<'_>, thread: &ThreadId, submission: &str) -> Place {
    // The rows are the ones the transcript draws: of the held cut while there is one.
    let rows = io.held_transcript.unwrap_or(io.cache);
    if transcript::shows_submission(rows, thread, submission) {
        return Place::Row;
    }
    // The queue is drawn from the live cut.
    match io.cache.receipts.get(submission) {
        Some(receipt) if &receipt.thread == thread => {
            if receipt.state == InputReceiptState::Withdrawn {
                Place::Gone
            } else if queue::is_queued(receipt, thread) && receipt.preview.is_some() {
                Place::Queue
            } else {
                Place::Bubble
            }
        }
        _ => Place::Bubble,
    }
}
