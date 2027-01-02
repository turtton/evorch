//! Positional provenance of raw history. Never compare message text.
use providers::{Message, Role};
use storage::thread_index::{
    BlockOrigin, BlockProvenance, CopySource, ExcludedReason, ForkBoundary, MessageProvenance,
    PROVENANCE_FORMAT_VERSION, ProvenanceEvidence, ProvenanceMap, ProvenanceStatus,
    ProvenanceUnknownReason, SnapshotBundle, SnapshotWrite,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConversationProvenance {
    status: ProvenanceStatus,
    pub(crate) shutdown_dispatch_joins: Vec<super::lifecycle::ShutdownDispatchJoin>,
    pub(crate) lifecycle_receipts: Vec<super::lifecycle::LifecycleReceipt>,
    messages: Vec<MessageProvenance>,
}

impl Default for ConversationProvenance {
    fn default() -> Self {
        Self {
            status: ProvenanceStatus::Verified {
                evidence: ProvenanceEvidence::CompletePositionMap,
            },
            messages: Vec::new(),
            lifecycle_receipts: Vec::new(),
            shutdown_dispatch_joins: Vec::new(),
        }
    }
}

impl ConversationProvenance {
    pub(super) fn with_lifecycle_receipts(
        mut self,
        receipts: Vec<super::lifecycle::LifecycleReceipt>,
        joins: Vec<super::lifecycle::ShutdownDispatchJoin>,
    ) -> Self {
        self.lifecycle_receipts = receipts;
        self.shutdown_dispatch_joins = joins;
        self
    }

    pub(crate) fn unknown() -> Self {
        Self::unknown_reason(ProvenanceUnknownReason::LegacyUnproven)
    }

    fn unknown_reason(reason: ProvenanceUnknownReason) -> Self {
        Self {
            status: ProvenanceStatus::Unknown { reason },
            messages: Vec::new(),
            lifecycle_receipts: Vec::new(),
            shutdown_dispatch_joins: Vec::new(),
        }
    }

    pub(crate) fn from_bundle(bundle: &SnapshotBundle) -> Self {
        // The shared extractor validates hash, revision and all positions even
        // when the snapshot has no indexable native text.
        if let Err(error) = storage::thread_index::extract_snapshot_bundle(
            bundle,
            &secret_guard::SecretRedactor::from_env(),
        ) {
            return Self::unknown_reason(match error {
                storage::thread_index::ExtractionError::ProvenanceUnknown(reason) => reason,
                _ => ProvenanceUnknownReason::IncompleteMap,
            });
        }
        let Some(sidecar) = &bundle.provenance else {
            return Self::unknown();
        };
        Self {
            status: sidecar.status.clone(),
            messages: sidecar.map.messages.clone(),
            lifecycle_receipts: Vec::new(),
            shutdown_dispatch_joins: Vec::new(),
        }
    }

    pub(crate) fn fork(&mut self, source: &SnapshotBundle, context_len: usize) {
        self.messages.truncate(context_len);
        for message in &mut self.messages {
            for block in &mut message.blocks {
                block.origin = BlockOrigin::ForkCopy {
                    source: CopySource::Message {
                        run_id: source.record.run_id.clone(),
                        snapshot_revision: source.snapshot_revision,
                        ordinal: message.ordinal,
                        block_index: block.block_index,
                    },
                    original_origin: Box::new(block.origin.clone()),
                    boundary: ForkBoundary {
                        run_id: source.record.run_id.clone(),
                        snapshot_revision: source.snapshot_revision,
                        context_len,
                    },
                };
            }
        }
    }

    pub(crate) fn continuity(
        &mut self,
        messages: &[Message],
        continuity: &crate::continuity::Continuity,
    ) {
        let mut mapped = self.map(messages, 0);
        if let Some(message) = mapped.messages.last_mut() {
            for block in &mut message.blocks {
                // The first block and source catalog are generated guidance,
                // not a native utterance nor a copy of frozen evidence text.
                block.excluded_reason = Some(ExcludedReason::GeneratedBoundary);
            }
            if let Some(note) = &continuity.inherited_note
                && let Some(block) = message.blocks.get_mut(1)
            {
                block.origin = BlockOrigin::ContinuityCopy {
                    source: CopySource::WorkingNote {
                        run_id: note.writer_run_id.clone(),
                        note_seq: note.revision,
                    },
                };
                block.excluded_reason = None;
            }
        }
        self.messages = mapped.messages;
        if let ProvenanceStatus::Verified { evidence } = &mut self.status {
            let mut record_ids = match evidence {
                ProvenanceEvidence::StructuredGenerationRecords { record_ids } => {
                    record_ids.clone()
                }
                ProvenanceEvidence::CompletePositionMap => Vec::new(),
            };
            record_ids.extend(
                continuity
                    .sources
                    .iter()
                    .map(|source| source.source.clone()),
            );
            if let Some(note) = &continuity.inherited_note {
                record_ids.push(format!(
                    "run_ledger:{}:{}",
                    note.writer_run_id, note.revision
                ));
            }
            *evidence = ProvenanceEvidence::StructuredGenerationRecords { record_ids };
        }
    }

    /// Persist identity at the append position, independent of the wire role/text.
    /// Fork copies retain this as original_origin; compaction keeps the raw map.
    pub(crate) fn harness_notice(&mut self, messages: &[Message], raw_index: usize, id: &str) {
        let mut mapped = self.map(messages, 0);
        if let Some(message) = mapped
            .messages
            .iter_mut()
            .find(|m| m.raw_index == raw_index)
        {
            for block in &mut message.blocks {
                block.origin = BlockOrigin::HarnessNotice {
                    notification_id: id.to_owned(),
                };
                block.excluded_reason = Some(ExcludedReason::GeneratedBoundary);
            }
        }
        self.messages = mapped.messages;
    }

    /// A Discord notice is external activity at the append position: it keeps that identity
    /// through restore, summaries and search, and never counts as human text.
    pub(crate) fn discord_notice(
        &mut self,
        messages: &[Message],
        raw_index: usize,
        ids: &[String],
    ) {
        let mut mapped = self.map(messages, 0);
        if let Some(message) = mapped
            .messages
            .iter_mut()
            .find(|m| m.raw_index == raw_index)
        {
            for block in &mut message.blocks {
                block.origin = BlockOrigin::DiscordNotice {
                    notification_ids: ids.to_vec(),
                };
                block.excluded_reason = Some(ExcludedReason::GeneratedBoundary);
            }
        }
        self.messages = mapped.messages;
    }

    /// A GitHub notice is external activity at the append position, like a Discord one.
    pub(crate) fn github_notice(&mut self, messages: &[Message], raw_index: usize, ids: &[String]) {
        let mut mapped = self.map(messages, 0);
        if let Some(message) = mapped
            .messages
            .iter_mut()
            .find(|m| m.raw_index == raw_index)
        {
            for block in &mut message.blocks {
                block.origin = BlockOrigin::GithubNotice {
                    notification_ids: ids.to_vec(),
                };
                block.excluded_reason = Some(ExcludedReason::GeneratedBoundary);
            }
        }
        self.messages = mapped.messages;
    }

    /// A lead's replies and route facts at the append position: never the owner's text.
    pub(crate) fn github_inbox(&mut self, messages: &[Message], raw_index: usize, ids: &[String]) {
        let mut mapped = self.map(messages, 0);
        if let Some(message) = mapped
            .messages
            .iter_mut()
            .find(|m| m.raw_index == raw_index)
        {
            for block in &mut message.blocks {
                block.origin = BlockOrigin::GithubInbox {
                    item_ids: ids.to_vec(),
                };
                block.excluded_reason = Some(ExcludedReason::GeneratedBoundary);
            }
        }
        self.messages = mapped.messages;
    }

    /// A GitHub candidate is outside activity at the append position, like a Discord one.
    pub(crate) fn github_candidate(&mut self, messages: &[Message], raw_index: usize, id: &str) {
        let mut mapped = self.map(messages, 0);
        if let Some(message) = mapped
            .messages
            .iter_mut()
            .find(|m| m.raw_index == raw_index)
        {
            for block in &mut message.blocks {
                block.origin = BlockOrigin::GithubCandidate {
                    candidate_id: id.to_owned(),
                };
                block.excluded_reason = Some(ExcludedReason::GeneratedBoundary);
            }
        }
        self.messages = mapped.messages;
    }

    /// A Discord candidate is outside activity at the append position: it keeps that identity
    /// through restore, summaries and search, and is never the owner's text or request.
    pub(crate) fn discord_candidate(&mut self, messages: &[Message], raw_index: usize, id: &str) {
        let mut mapped = self.map(messages, 0);
        if let Some(message) = mapped
            .messages
            .iter_mut()
            .find(|m| m.raw_index == raw_index)
        {
            for block in &mut message.blocks {
                block.origin = BlockOrigin::DiscordCandidate {
                    candidate_id: id.to_owned(),
                };
                block.excluded_reason = Some(ExcludedReason::GeneratedBoundary);
            }
        }
        self.messages = mapped.messages;
    }

    /// What the lead agent recorded of candidates is its work state at the append position: it
    /// keeps that identity through restore, summaries and search, and is neither the owner's text
    /// nor outside activity.
    pub(crate) fn discord_outcome(
        &mut self,
        messages: &[Message],
        raw_index: usize,
        candidate_ids: &[String],
    ) {
        let mut mapped = self.map(messages, 0);
        if let Some(message) = mapped
            .messages
            .iter_mut()
            .find(|m| m.raw_index == raw_index)
        {
            for block in &mut message.blocks {
                block.origin = BlockOrigin::DiscordOutcome {
                    candidate_ids: candidate_ids.to_vec(),
                };
                block.excluded_reason = Some(ExcludedReason::GeneratedBoundary);
            }
        }
        self.messages = mapped.messages;
    }

    /// Recovery notices of cloud tool calls the host appended: each keeps its own identity
    /// through restore, forks and summaries, and is never the user's text. `notices` pairs a
    /// raw message index with its notice ID; the history is mapped once for all of them.
    pub(crate) fn cloud_recovery_notices(
        &mut self,
        messages: &[Message],
        notices: &[(usize, String)],
    ) {
        let notices: std::collections::HashMap<usize, &str> = notices
            .iter()
            .map(|(raw_index, id)| (*raw_index, id.as_str()))
            .collect();
        let mut mapped = self.map(messages, 0);
        for message in &mut mapped.messages {
            if let Some(notice_id) = notices.get(&message.raw_index) {
                for block in &mut message.blocks {
                    block.origin = BlockOrigin::CloudRecoveryNotice {
                        notice_id: (*notice_id).to_owned(),
                    };
                    block.excluded_reason = Some(ExcludedReason::GeneratedBoundary);
                }
            }
        }
        self.messages = mapped.messages;
    }

    pub(crate) fn generated_since(&mut self, messages: &[Message], raw_start: usize) {
        let mut mapped = self.map(messages, 0);
        for message in mapped
            .messages
            .iter_mut()
            .filter(|message| message.raw_index >= raw_start)
        {
            for block in &mut message.blocks {
                block.excluded_reason = Some(ExcludedReason::GeneratedBoundary);
            }
        }
        self.messages = mapped.messages;
    }

    /// Whether the provenance of the history is proven (and not unknown).
    pub(crate) fn is_known(&self) -> bool {
        !matches!(self.status, ProvenanceStatus::Unknown { .. })
    }

    /// Whether the block at raw position `(raw_index, block_index)` is input the user gave: a
    /// native block (a fork copy of one) that no generated boundary excludes. `None` when the
    /// provenance of the history is not known, so nothing can be told. Positions are read as
    /// [`Self::map`] reads them.
    pub(crate) fn is_native_input(
        &self,
        messages: &[Message],
        raw_index: usize,
        block_index: usize,
    ) -> Option<bool> {
        if matches!(self.status, ProvenanceStatus::Unknown { .. }) {
            return None;
        }
        let ordinal = messages[..raw_index]
            .iter()
            .filter(|message| message.role != Role::System)
            .count();
        let Some(block) = self
            .messages
            .get(ordinal)
            .and_then(|message| message.blocks.get(block_index))
        else {
            return Some(true);
        };
        let mut origin = &block.origin;
        while let BlockOrigin::ForkCopy {
            original_origin, ..
        } = origin
        {
            origin = original_origin;
        }
        Some(matches!(origin, BlockOrigin::Native) && block.excluded_reason.is_none())
    }

    fn map(&self, messages: &[Message], checkpoint_count: usize) -> ProvenanceMap {
        let mapped = messages
            .iter()
            .enumerate()
            .filter(|(_, message)| message.role != Role::System)
            .enumerate()
            .map(|(ordinal, (raw_index, message))| MessageProvenance {
                raw_index,
                ordinal,
                blocks: (0..message.content.len())
                    .map(|block_index| {
                        self.messages
                            .get(ordinal)
                            .and_then(|message| message.blocks.get(block_index))
                            .cloned()
                            .unwrap_or(BlockProvenance {
                                block_index,
                                origin: BlockOrigin::Native,
                                excluded_reason: None,
                            })
                    })
                    .collect(),
            })
            .collect();
        ProvenanceMap {
            version: PROVENANCE_FORMAT_VERSION,
            raw_message_count: messages.len(),
            checkpoint_count,
            messages: mapped,
        }
    }

    /// `expected_snapshot_revision` is the revision the caller's `record` was
    /// read at (0 for a run ID with no snapshot). Storage rejects the write with
    /// `RevisionConflict` when another save has committed since.
    pub(crate) fn write(
        &self,
        record: storage::RunContextRecord,
        expected_snapshot_revision: u64,
    ) -> Result<SnapshotWrite, serde_json::Error> {
        let messages: Vec<Message> = serde_json::from_str(&record.messages_json)?;
        let checkpoints: Vec<serde_json::Value> = serde_json::from_str(&record.checkpoints_json)?;
        Ok(SnapshotWrite {
            map: self.map(&messages, checkpoints.len()),
            status: self.status.clone(),
            record,
            expected_snapshot_revision: Some(expected_snapshot_revision),
            binding: None,
        })
    }
}

#[cfg(test)]
mod tests;

/// A save failure for callers that report a string. A lost compare-and-swap
/// says so, instead of the debug form of the raw storage error or the
/// owner-generation wording of `StaleMutation`.
pub(crate) fn save_failure_reason(
    error: impl std::borrow::Borrow<storage::thread_index::SnapshotApiError>,
) -> String {
    use storage::thread_index::SnapshotApiError as E;
    match error.borrow() {
        E::RevisionConflict | E::Storage(storage::StorageError::StaleMutation) => {
            "the saved snapshot was replaced by a newer save after it was read".into()
        }
        E::Storage(error) => error.to_string(),
        rejected @ (E::InvalidSnapshot | E::InvalidProvenance(_) | E::CommitDeclined) => {
            rejected.to_string()
        }
    }
}
