//! What the history shows of a Discord notice's receipt: read from the receipt and the ledger that
//! issued it, never from a message of the owner.
//!
//! A receipt of these kinds carries no text. It is read as a row only while the ledger still says what
//! it says, so a receipt that was edited, copied or left behind by a deleted conversation or a retired
//! candidate shows nothing:
//!
//! * `discord_outcome` (the intake's history): the candidate is the intake's, the word was taken by
//!   this very run, and the lead's conversation is still there to be named.
//! * `discord_candidate` (the lead's history): the candidate is live, it is the one this receipt is
//!   for, the lead's run is the one that took it, and the ledger still holds where it was read.
use rusqlite::{Connection, OptionalExtension, params};

use crate::StorageError;
use crate::discord_candidate::{
    DISCORD_CANDIDATE_RECEIPT_PREFIX, DiscordCandidateAnnouncement, DiscordCandidateOutcome,
    DiscordCandidateSource, valid_candidate_id,
};
use crate::host_input::{DiscordCandidateShown, DiscordOutcomeReport, DiscordReport};

/// The longest part of a conversation's title read, in characters (at most 1024 bytes).
const TITLE_CHARS: usize = 256;

/// The row the delivered receipt `prompt` stands for, `None` when it stands for none.
pub(crate) fn for_delivery_receipt(
    conn: &Connection,
    prompt: &str,
) -> Result<Option<DiscordReport>, StorageError> {
    let kind: Option<String> = conn
        .query_row(
            "SELECT json_extract(provenance_json,'$.kind') FROM host_input_receipts WHERE prompt_id = ?1",
            [prompt],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    match kind.as_deref() {
        Some("discord_outcome") => outcome(conn, prompt).map(|r| r.map(DiscordReport::Outcome)),
        Some("discord_candidate") => {
            candidate(conn, prompt).map(|r| r.map(DiscordReport::Candidate))
        }
        _ => Ok(None),
    }
}

fn outcome(conn: &Connection, prompt: &str) -> Result<Option<DiscordOutcomeReport>, StorageError> {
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
            Some(DiscordOutcomeReport {
                candidate_id,
                intake_thread,
                outcome: DiscordCandidateOutcome::parse(&outcome)?,
                lead_thread,
                lead_title: lead_title.filter(|title| !title.trim().is_empty()),
            })
        },
    ))
}

/// A live candidate the lead's run took in this receipt. A retired candidate has no row: the ledger
/// forgets where it was read when it is retired (the author was blocked, the lead was changed), and
/// what it would say can no longer be confirmed.
fn candidate(
    conn: &Connection,
    prompt: &str,
) -> Result<Option<DiscordCandidateShown>, StorageError> {
    let shown: Option<DiscordCandidateShown> = conn
        .query_row(
            "SELECT c.candidate_id, c.intake_thread, c.intake_run_id, c.lead_thread,
                    s.call_id, s.result_ordinal, s.result_block, s.element, s.match_ref
             FROM host_input_receipts h
             JOIN discord_candidates c
               ON c.candidate_id = json_extract(h.provenance_json,'$.candidate_id')
              AND c.lead_thread = json_extract(h.provenance_json,'$.destination_thread_id')
              AND c.state != 'retired'
             JOIN discord_candidate_receipts r
               ON r.candidate_id = c.candidate_id
              AND r.lead_thread = c.lead_thread
              AND r.lead_run_id = h.run_id
             JOIN discord_candidate_sources s ON s.candidate_id = c.candidate_id
             WHERE h.prompt_id = ?1 AND h.status = 'delivered'
               AND h.prompt_id = ?2 || c.candidate_id
               AND json_extract(h.provenance_json,'$.kind') = 'discord_candidate'
               AND h.run_id NOT IN (SELECT run_id FROM run_tombstones)
               AND h.root_run_id NOT IN (SELECT run_id FROM run_tombstones)
               AND c.lead_thread NOT IN (SELECT thread_id FROM thread_tombstones)
               AND c.intake_thread NOT IN (SELECT thread_id FROM thread_tombstones)",
            params![prompt, DISCORD_CANDIDATE_RECEIPT_PREFIX],
            |r| {
                Ok(DiscordCandidateShown {
                    announcement: DiscordCandidateAnnouncement {
                        candidate_id: r.get(0)?,
                        intake_thread: r.get(1)?,
                        intake_run_id: r.get(2)?,
                        source: DiscordCandidateSource {
                            call_id: r.get(4)?,
                            result_ordinal: r.get(5)?,
                            result_block: r.get(6)?,
                            element: r.get(7)?,
                            match_ref: r.get(8)?,
                        },
                    },
                    lead_thread: r.get(3)?,
                })
            },
        )
        .optional()?;
    Ok(shown.filter(|shown| valid_candidate_id(&shown.announcement.candidate_id)))
}
