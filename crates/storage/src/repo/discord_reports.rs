//! What the intake's history shows of a word a lead recorded: read from the receipt the intake run
//! got for it and the ledger that issued it, never from a message of the owner.
//!
//! A receipt of that kind carries no text. It is read as a report only while the ledger still says
//! what it says: the candidate is the intake's, the word was taken by this very run, and the lead's
//! conversation is still there to be named. Anything else is no row of the history, so a receipt
//! that was edited, copied or left behind by a deleted conversation shows nothing.
use rusqlite::{Connection, OptionalExtension, params};

use crate::StorageError;
use crate::discord_candidate::DiscordCandidateOutcome;
use crate::host_input::DiscordReport;

/// The longest part of a conversation's title read, in characters (at most 1024 bytes).
const TITLE_CHARS: usize = 256;

/// The report the delivered outcome receipt `prompt` stands for, `None` when it stands for none.
pub(crate) fn for_delivery_receipt(
    conn: &Connection,
    prompt: &str,
) -> Result<Option<DiscordReport>, StorageError> {
    let row: Option<(String, String, String, String, Option<String>)> = conn
        .query_row(
            "SELECT c.candidate_id, c.intake_thread, o.outcome, c.lead_thread, substr(t.title, 1, ?2)
             FROM host_input_receipts h
             JOIN discord_candidates c
               ON c.candidate_id = json_extract(h.provenance_json,'$.candidate_id')
              AND c.intake_thread = json_extract(h.provenance_json,'$.destination_thread_id')
              AND c.intake_run_id = h.run_id
             JOIN discord_candidate_outcomes o
               ON o.candidate_id = c.candidate_id
              AND o.outcome = json_extract(h.provenance_json,'$.outcome')
              AND o.delivered_run_id = h.run_id
             JOIN threads t ON t.thread_id = c.lead_thread
             WHERE h.prompt_id = ?1 AND h.status = 'delivered'
               AND json_extract(h.provenance_json,'$.kind') = 'discord_outcome'
               AND h.run_id NOT IN (SELECT run_id FROM run_tombstones)
               AND h.root_run_id NOT IN (SELECT run_id FROM run_tombstones)
               AND c.lead_thread NOT IN (SELECT thread_id FROM thread_tombstones)",
            params![prompt, TITLE_CHARS as i64],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    Ok(row.and_then(
        |(candidate_id, intake_thread, outcome, lead_thread, lead_title)| {
            Some(DiscordReport {
                candidate_id,
                intake_thread,
                outcome: DiscordCandidateOutcome::parse(&outcome)?,
                lead_thread,
                lead_title: lead_title.filter(|title| !title.trim().is_empty()),
            })
        },
    ))
}
