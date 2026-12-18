//! The lead thread's stored user input, as evidence for a managed lane's automatic review
//! (ADR 0033, amendment of 2026-12-17).
//!
//! The evidence is read from storage through the same lineage read that rebuilds a review
//! context, never from in-memory review state and never from input receipts. Only the
//! user's own stored words are sent; the question of an answer travels beside it as
//! context for reading the answer.
use std::collections::{BTreeSet, HashMap};

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::UserQuestionContext;
use super::lane_brief::LaneBriefEvidence;
use crate::run_store::{RunStore, request_from_evidence, review_lineage_evidence};

/// The newest entries sent as one contiguous range.
const WINDOW_ENTRIES: usize = 16;
/// Entry and question text of that range, in UTF-8 bytes. The JSON around it is not counted.
const WINDOW_BYTES: usize = 32 * 1024;
/// Older answers sent because their question was cited.
const CITED_ENTRIES: usize = 8;
const CITED_BYTES: usize = 64 * 1024;
/// Evidence kinds that are the user's own words in the lead thread.
const USER_KINDS: [&str; 3] = ["host_chat", "initial_prompt", "user_answer"];

#[derive(Debug, Clone)]
pub(super) struct LeadEntry {
    evidence_id: String,
    text: String,
    in_reply_to: Option<UserQuestionContext>,
}

impl LeadEntry {
    fn bytes(&self) -> usize {
        self.text.len() + self.in_reply_to.as_ref().map_or(0, |q| q.title.len())
    }
}

/// One read of the lead root's stored user evidence, oldest first.
#[derive(Debug, Clone)]
pub(super) struct LeadRead {
    thread_id: String,
    thread_root_run_id: String,
    root_run_id: String,
    entries: Vec<LeadEntry>,
}

/// What the review knows of the lead of the lane it runs in.
pub(super) enum Lead {
    /// The run is not in a lane of the ledger.
    NotApplicable,
    /// The lane is in the ledger but its lead's evidence could not be read.
    Unavailable,
    Read(LeadRead),
}

#[derive(Debug, Clone, Serialize)]
struct LeadInput {
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    in_reply_to: Option<UserQuestionContext>,
    /// An answer whose question the call, the brief or the delegation named.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    cited: bool,
    #[serde(skip)]
    evidence_id: String,
}

#[derive(Debug, Clone, Serialize)]
struct EarlierAnswer {
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    in_reply_to: Option<UserQuestionContext>,
    /// Stored entries after this answer and before the sent range that appear nowhere.
    later_not_shown: usize,
    #[serde(skip)]
    evidence_id: String,
}

/// The `lead_thread` item of a review payload.
#[derive(Debug, Clone, Serialize)]
pub(super) struct LeadThreadEvidence {
    thread_id: String,
    user_inputs: Vec<LeadInput>,
    earlier_cited_answers: Vec<EarlierAnswer>,
    /// Stored entries before the sent range that appear in neither list.
    not_shown_older: usize,
    /// Of those, the cited answers left out by the limits.
    not_shown_cited: usize,
}

impl LeadThreadEvidence {
    pub(super) fn record(&self) -> super::manifest::LeadThreadRecord {
        super::manifest::LeadThreadRecord {
            thread_id: self.thread_id.clone(),
            evidence_ids: self
                .user_inputs
                .iter()
                .map(|input| input.evidence_id.clone())
                .collect(),
            cited_evidence_ids: self
                .user_inputs
                .iter()
                .filter(|input| input.cited)
                .map(|input| input.evidence_id.clone())
                .collect(),
            earlier_cited_evidence_ids: self
                .earlier_cited_answers
                .iter()
                .map(|answer| answer.evidence_id.clone())
                .collect(),
            not_shown_older: self.not_shown_older,
            not_shown_cited: self.not_shown_cited,
        }
    }
}

impl LeadRead {
    /// Identity of this read for the review's evidence stamp: the lead thread, its root and
    /// every evidence ID in order. Computed from storage, so a restore leaves it unchanged.
    pub(super) fn stamp(&self) -> u64 {
        let mut hasher = Sha256::new();
        let mut part = |text: &str| {
            hasher.update((text.len() as u64).to_be_bytes());
            hasher.update(text.as_bytes());
        };
        part(&self.thread_id);
        part(&self.thread_root_run_id);
        part(&self.root_run_id);
        for entry in &self.entries {
            part(&entry.evidence_id);
        }
        let digest = hasher.finalize();
        let mut head = [0; 8];
        head.copy_from_slice(&digest[..8]);
        u64::from_be_bytes(head)
    }

    /// The payload item. `citing` is every text whose question IDs may cite an older answer.
    pub(super) fn evidence(&self, citing: &[&str]) -> LeadThreadEvidence {
        let entries = &self.entries;
        let mut start = entries.len();
        let mut bytes = 0;
        while start > 0 && entries.len() - start < WINDOW_ENTRIES {
            let size = entries[start - 1].bytes();
            if bytes + size > WINDOW_BYTES {
                break;
            }
            bytes += size;
            start -= 1;
        }

        // Match while scanning: only IDs of stored answers are kept, so what is kept never
        // exceeds the number of answers however long the scanned text is.
        let mut table: HashMap<&str, Vec<usize>> = HashMap::new();
        for (position, entry) in entries.iter().enumerate() {
            if let Some(question) = &entry.in_reply_to {
                table
                    .entry(question.id.as_str())
                    .or_default()
                    .push(position);
            }
        }
        let mut cited = BTreeSet::new();
        if !table.is_empty() {
            for text in citing {
                scan_citations(text, &table, &mut cited);
            }
        }

        // Newest first, so the limits keep the answers closest to the sent range.
        let mut earlier = Vec::new();
        let mut earlier_bytes = 0;
        let outside = cited.range(..start).count();
        for &position in cited.range(..start).rev() {
            let size = entries[position].bytes();
            if earlier.len() == CITED_ENTRIES || earlier_bytes + size > CITED_BYTES {
                break;
            }
            earlier_bytes += size;
            earlier.push(position);
        }
        earlier.sort_unstable();

        let earlier_cited_answers = earlier
            .iter()
            .enumerate()
            .map(|(index, &position)| {
                let entry = &entries[position];
                let sent_after = earlier.len() - index - 1;
                EarlierAnswer {
                    text: entry.text.clone(),
                    in_reply_to: entry.in_reply_to.clone(),
                    later_not_shown: start - position - 1 - sent_after,
                    evidence_id: entry.evidence_id.clone(),
                }
            })
            .collect();
        let user_inputs = entries[start..]
            .iter()
            .enumerate()
            .map(|(index, entry)| LeadInput {
                text: entry.text.clone(),
                in_reply_to: entry.in_reply_to.clone(),
                cited: cited.contains(&(start + index)),
                evidence_id: entry.evidence_id.clone(),
            })
            .collect();
        LeadThreadEvidence {
            thread_id: self.thread_id.clone(),
            user_inputs,
            earlier_cited_answers,
            not_shown_older: start - earlier.len(),
            not_shown_cited: outside - earlier.len(),
        }
    }
}

/// Record the stored answers whose question ID appears in `text`. An ID matching nothing
/// stored (invented, from another thread, an agent's answer, a delegated child's question)
/// is ignored and nothing is kept for it.
fn scan_citations(text: &str, table: &HashMap<&str, Vec<usize>>, hits: &mut BTreeSet<usize>) {
    const PREFIX: &str = "question-";
    let bytes = text.as_bytes();
    for (at, _) in text.match_indices(PREFIX) {
        let rest = &bytes[at + PREFIX.len()..];
        let nonce = rest
            .iter()
            .take(65)
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        if nonce == 0 || nonce > 64 || rest.get(nonce) != Some(&b'-') {
            continue;
        }
        let digits = rest[nonce + 1..]
            .iter()
            .take(6)
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits == 0 || digits > 5 {
            continue;
        }
        let end = at + PREFIX.len() + nonce + 1 + digits;
        if let Some(positions) = table.get(&text[at..end]) {
            hits.extend(positions);
        }
    }
}

/// Read the stored user evidence of the lead of `lane`.
pub(super) fn read(store: &RunStore, lane: &LaneBriefEvidence) -> Result<LeadRead, String> {
    let thread_id = lane
        .lead_thread_id()
        .ok_or("the lane has no current lead")?;
    let root = store
        .thread(thread_id)
        .map_err(|error| format!("lead thread cannot be read: {error}"))?
        .and_then(|thread| thread.root_run_id)
        .ok_or("the lead thread has no root run")?;
    let evidence = review_lineage_evidence(store, &root)
        .map_err(|error| format!("lead evidence cannot be read: {error}"))?;
    let entries = evidence
        .rows
        .into_iter()
        .filter(|row| USER_KINDS.contains(&row.kind.as_str()))
        .map(request_from_evidence)
        .map(|request| LeadEntry {
            evidence_id: request.evidence.id.unwrap_or_default(),
            text: request.text,
            in_reply_to: request.in_reply_to,
        })
        .collect();
    Ok(LeadRead {
        thread_id: thread_id.to_owned(),
        thread_root_run_id: root,
        root_run_id: evidence.root_run_id,
        entries,
    })
}

impl crate::AgentRuntime {
    /// The lead of the lane `brief` belongs to, or why it is unavailable. A failure is not
    /// fatal for the review: it proceeds without lead evidence.
    pub(super) fn review_lead(&self, brief: Option<&LaneBriefEvidence>) -> Lead {
        let Some(brief) = brief else {
            return Lead::NotApplicable;
        };
        let Some(store) = self.shared.run_store.get() else {
            return Lead::Unavailable;
        };
        match read(store, brief) {
            Ok(read) => Lead::Read(read),
            Err(reason) => {
                tracing::warn!(%reason, "lane review proceeds without lead evidence");
                Lead::Unavailable
            }
        }
    }

    /// The same read as [`Self::review_lead`], for the stamp only.
    pub(super) fn lead_stamp(&self, brief: &LaneBriefEvidence) -> Option<u64> {
        read(self.shared.run_store.get()?, brief)
            .ok()
            .map(|read| read.stamp())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: usize, text: &str, question: Option<&str>) -> LeadEntry {
        LeadEntry {
            evidence_id: format!("ev-{id}"),
            text: text.into(),
            in_reply_to: question.map(|id| UserQuestionContext {
                id: id.into(),
                title: format!("title of {id}"),
            }),
        }
    }

    fn read_of(entries: Vec<LeadEntry>) -> LeadRead {
        LeadRead {
            thread_id: "lead".into(),
            thread_root_run_id: "run-root".into(),
            root_run_id: "run-root".into(),
            entries,
        }
    }

    #[test]
    fn counts_follow_the_definition_for_the_plan_example() {
        // 30 entries; the window is entries 15..=30 (1-based) and answers 3 and 10 are cited.
        let entries = (1..=30)
            .map(|n| match n {
                3 => entry(n, "answer 3", Some("question-a-1")),
                10 => entry(n, "answer 10", Some("question-a-2")),
                _ => entry(n, &format!("input {n}"), None),
            })
            .collect();
        let read = read_of(entries);
        let evidence = read.evidence(&["see question-a-1 and question-a-2, not question-b-9"]);
        assert_eq!(evidence.user_inputs.len(), 16);
        assert_eq!(evidence.user_inputs[0].evidence_id, "ev-15");
        assert_eq!(evidence.not_shown_older, 12);
        assert_eq!(evidence.not_shown_cited, 0);
        let later: Vec<_> = evidence
            .earlier_cited_answers
            .iter()
            .map(|answer| answer.later_not_shown)
            .collect();
        assert_eq!(later, [10, 4]);
    }

    #[test]
    fn scanning_keeps_only_stored_answers() {
        let table: HashMap<&str, Vec<usize>> =
            HashMap::from([("question-abc-1", vec![4]), ("question-abc-12", vec![7])]);
        let mut hits = BTreeSet::new();
        let long =
            "question-".repeat(10_000) + "question-abc-12 question-abc-123456 question-abc-1";
        scan_citations(&long, &table, &mut hits);
        assert_eq!(hits, BTreeSet::from([4, 7]));
        let mut none = BTreeSet::new();
        scan_citations(
            "question-abc-123456 question--1 question-abc- question-zz-1",
            &table,
            &mut none,
        );
        assert!(none.is_empty());
    }
}
