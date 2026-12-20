//! Text-only invocations in a dedicated database, separate from a resident
//! workbench. No SQLite transaction stays open while a model is running.
use crate::{
    Database, DbWriterLease, StorageConfig, StorageError,
    entity::{MessageRecord, MessageRole, SessionRecord, SessionStatus},
    repo::{message, session},
};
use std::{
    path::Path,
    time::{Duration, SystemTime},
};

/// Snapshot used as the precondition for appending the next pair.
pub struct History {
    db: Database,
    _lease: DbWriterLease,
    _maintenance: std::fs::File,
    session: String,
    messages: Vec<MessageRecord>,
}

impl History {
    pub fn open(directory: &Path, session: String, resume: bool) -> Result<Self, StorageError> {
        let path = directory.join("windows-history.sqlite3");
        let lease = DbWriterLease::shared(&path)?;
        let maintenance = crate::maintenance::offline::writer_lease(&path)?;
        let db = Database::open(&StorageConfig {
            db_path: path.clone(),
            ..Default::default()
        })?;
        lease.bind_identity(&path)?;
        let messages = message::list_by_session(&db.conn, &session)?;
        if resume == messages.is_empty() {
            return Err(StorageError::OutOfRange(if resume {
                "unknown thread for this project, model and role"
            } else {
                "thread already exists"
            }));
        }
        if !messages.chunks(2).all(|pair| {
            matches!(
                pair,
                [
                    MessageRecord {
                        role: MessageRole::User,
                        ..
                    },
                    MessageRecord {
                        role: MessageRole::Assistant,
                        ..
                    }
                ]
            )
        }) {
            return Err(StorageError::OutOfRange("incomplete thread history"));
        }
        Ok(Self {
            db,
            _lease: lease,
            _maintenance: maintenance,
            session,
            messages,
        })
    }

    pub fn messages(&self) -> &[MessageRecord] {
        &self.messages
    }

    /// Both messages pass the storage secret guard. A rejected answer or a
    /// concurrent append rolls the entire turn back, including a new session.
    pub fn append(mut self, prompt: String, answer: String) -> Result<(), StorageError> {
        let tx = self
            .db
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let id = self.session;
        if message::list_by_session(&tx, &id)? != self.messages {
            return Err(StorageError::OutOfRange("thread changed during this run"));
        }
        let now = SystemTime::now();
        if self.messages.is_empty() {
            session::create(
                &tx,
                &SessionRecord {
                    id: id.clone(),
                    parent_id: None,
                    status: SessionStatus::Completed,
                    failure_reason: None,
                    delegated_to: None,
                    total_event_bytes: 0,
                    created_at: now,
                    updated_at: now,
                },
            )?;
        }
        // System clocks can move backwards or return the same tick twice.
        let start = self.messages.last().map_or(now, |last| {
            now.max(last.created_at + Duration::from_micros(1))
        });
        for (index, (role, content)) in [
            (MessageRole::User, prompt),
            (MessageRole::Assistant, answer),
        ]
        .into_iter()
        .enumerate()
        {
            let at = start + Duration::from_micros(index as u64);
            message::create(
                &tx,
                &MessageRecord {
                    id: format!("{id}:{}", self.messages.len() + index),
                    session_id: id.clone(),
                    role,
                    content,
                    reasoning: None,
                    created_at: at,
                    updated_at: at,
                },
            )?;
            if index == 1 {
                tx.execute(
                    "UPDATE sessions SET updated_at_ns = ?1 WHERE id = ?2",
                    rusqlite::params![crate::system_time_to_ns(at)?, id],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}
