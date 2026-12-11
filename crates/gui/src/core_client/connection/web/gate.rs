//! The sending gate: what the tab keeps of what it sent, and of what the person typed (plan v3
//! §2.2 and §2.3).
//!
//! **A request is fixed before it is sent.** The gate chooses the request id, builds the whole
//! request envelope (the session the page chose, the id and the command), serializes it, and
//! keeps those bytes. The POST carries exactly them, and so does an explicit resend: nothing is
//! rebuilt, and no new id is ever used for a command whose outcome is not known. What the tab
//! keeps is in memory for every command (a question's answer, an approval, a message with
//! attachments, everything else), and lasts as long as the page does. A message without
//! attachments is also written to storage before the POST, under `evorch:pending:<submission
//! id>`, so that a page opened later can ask the core what became of it with the session it was
//! sent in. Nothing else survives the page.
//!
//! **A draft is cleared only when it is known to be the one that was sent.** The draft key
//! (`evorch:draft:<thread>`, plain text, shared with the page at `/`) is written only when the
//! person edits the composer of this tab or restores a message into it. When a message goes out
//! the key is removed only if all of these hold: the message was written to storage (so its text
//! is not lost with the key), this tab wrote the key's current value itself, no other document
//! has written the key since, and the value is the text that is sent. Equal text alone proves
//! nothing: another tab can type the same words again. What the core answers never touches the
//! key.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use workbench_client::ClientError;
use workbench_protocol::{
    commands::Command,
    envelope::{RequestBody, RequestEnvelope},
    handshake::{ProtocolVersion, ServerHello},
    ids::{CoreIdentity, RequestId, SessionId, ThreadId},
    namespaces::ConversationCommand,
};

use super::store::KvStore;

pub const PENDING_PREFIX: &str = "evorch:pending:";
pub const DRAFT_PREFIX: &str = "evorch:draft:";

const STORED_VERSION: u32 = 1;

/// What the tab holds of a request it has sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    /// The session the request was sent in. The core keys its receipt by it.
    pub session_id: SessionId,
    pub request_id: RequestId,
    pub protocol_version: ProtocolVersion,
    /// The core the request was sent to.
    pub core: CoreIdentity,
    /// The request envelope, exactly as it was posted.
    pub envelope: String,
    /// The thread of a message, for the command kinds a person sees in a conversation.
    pub thread: Option<ThreadId>,
    /// Whether the record is in storage, and so outlives the page.
    pub persisted: bool,
}

/// What is written to `evorch:pending:<submission id>`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    v: u32,
    protocol_version: ProtocolVersion,
    core: CoreIdentity,
    thread: ThreadId,
    /// The envelope as text: the bytes that were posted are the bytes that are kept.
    envelope: String,
}

#[derive(Default)]
struct State {
    sent: HashMap<RequestId, Sent>,
    /// The text this tab last wrote to a thread's draft key, until another document wrote it.
    owned: HashMap<String, String>,
}

/// A record found in storage that this page did not make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovered {
    pub request_id: RequestId,
    pub thread: ThreadId,
}

/// A request ready to be posted.
pub(super) struct Prepared {
    pub request_id: RequestId,
    pub bytes: Vec<u8>,
}

#[derive(Clone)]
pub struct Gate<S: KvStore> {
    session_id: SessionId,
    store: S,
    state: Arc<Mutex<State>>,
}

impl<S: KvStore> Gate<S> {
    /// A gate for a page that has just been opened: it has a session of its own.
    pub fn new(store: S) -> Self {
        let session_id = SessionId::new(format!("s-{}", uuid::Uuid::new_v4()))
            .expect("a prefixed uuid is a session id");
        Self::with_session(store, session_id)
    }

    pub fn with_session(store: S, session_id: SessionId) -> Self {
        Self {
            session_id,
            store,
            state: Arc::default(),
        }
    }

    /// The session every request of this page is sent in.
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn new_request_id() -> RequestId {
        RequestId::new(format!("req-{}", uuid::Uuid::new_v4()))
            .expect("a prefixed uuid is a request id")
    }

    /// Fix a command before it is sent: choose its id, serialize the whole envelope, keep it
    /// (and write it to storage when it may outlive the page), and release the draft it came
    /// from when that is known to be safe.
    pub(super) fn prepare(
        &self,
        command: &Command,
        hello: &ServerHello,
    ) -> Result<Prepared, ClientError> {
        let body = RequestBody::Command(command.clone());
        if let Some(capability) = body.required_capability()
            && !hello.has(capability)
        {
            return Err(ClientError::UnsupportedCapability(capability));
        }
        body.validate(&hello.limits)?;
        let request_id = Self::new_request_id();
        let envelope = RequestEnvelope {
            request_id: request_id.clone(),
            session_id: self.session_id.clone(),
            body,
        };
        let text = serde_json::to_string(&envelope).map_err(|_| unserializable())?;
        let message = outlasting_message(command);
        let mut sent = Sent {
            session_id: self.session_id.clone(),
            request_id: request_id.clone(),
            protocol_version: hello.protocol_version,
            core: hello.core.clone(),
            envelope: text.clone(),
            thread: message.as_ref().map(|(_, thread, _)| thread.clone()),
            persisted: false,
        };
        if let Some((submission, thread, _)) = &message {
            let stored = Stored {
                v: STORED_VERSION,
                protocol_version: hello.protocol_version,
                core: hello.core.clone(),
                thread: thread.clone(),
                envelope: text.clone(),
            };
            sent.persisted = serde_json::to_string(&stored)
                .is_ok_and(|json| self.store.set(&pending_key(submission), &json));
        }
        let persisted = sent.persisted;
        self.state().sent.insert(request_id.clone(), sent);
        if persisted && let Some((_, thread, text)) = &message {
            self.release_draft(thread, text);
        }
        Ok(Prepared {
            request_id,
            bytes: text.into_bytes(),
        })
    }

    /// What the tab holds of a request, by its id.
    pub fn lookup(&self, request_id: &RequestId) -> Option<Sent> {
        self.state().sent.get(request_id).cloned()
    }

    /// The session a request was sent in; the page's own session for one the tab does not hold.
    pub fn session_of(&self, request_id: &RequestId) -> SessionId {
        self.lookup(request_id)
            .map_or_else(|| self.session_id.clone(), |sent| sent.session_id)
    }

    /// The core refused the request for good. A message that outlasts the page stays, as one
    /// that was not sent (the person restores or dismisses it); anything else is dropped.
    pub fn refused(&self, request_id: &RequestId) {
        let held = self.lookup(request_id);
        if held.is_some_and(|sent| !sent.persisted) {
            self.forget(request_id);
        }
    }

    /// The core took the request in (or the person dismissed it): drop what is held, in storage
    /// too. The draft key is not touched.
    pub fn forget(&self, request_id: &RequestId) {
        let Some(sent) = self.state().sent.remove(request_id) else {
            return;
        };
        if sent.persisted
            && let Some(submission) = submission_of(&sent.envelope)
        {
            self.store.remove(&pending_key(&submission));
        }
    }

    /// The messages in storage that earlier pages left, added to what this tab holds. A record
    /// that cannot be read is dropped from the list and left in storage.
    pub fn recover(&self) -> Vec<Recovered> {
        let mut found = Vec::new();
        for key in self.store.keys(PENDING_PREFIX) {
            let Some(stored) = self
                .store
                .get(&key)
                .and_then(|json| serde_json::from_str::<Stored>(&json).ok())
                .filter(|stored| stored.v == STORED_VERSION)
            else {
                tracing::warn!(key, "a pending message in storage could not be read");
                continue;
            };
            let Ok(envelope) = serde_json::from_str::<RequestEnvelope>(&stored.envelope) else {
                tracing::warn!(key, "a pending message in storage is not a request");
                continue;
            };
            let sent = Sent {
                session_id: envelope.session_id,
                request_id: envelope.request_id.clone(),
                protocol_version: stored.protocol_version,
                core: stored.core,
                envelope: stored.envelope,
                thread: Some(stored.thread.clone()),
                persisted: true,
            };
            found.push(Recovered {
                request_id: envelope.request_id.clone(),
                thread: stored.thread,
            });
            self.state().sent.insert(envelope.request_id, sent);
        }
        found
    }

    // ---- drafts --------------------------------------------------------------------------

    /// The text of a thread's draft key.
    pub fn draft(&self, thread: &ThreadId) -> Option<String> {
        self.store.get(&draft_key(thread))
    }

    /// The person edited this tab's composer, or restored a message into it: the key takes the
    /// text and this tab is its writer.
    pub fn edit_draft(&self, thread: &ThreadId, text: &str) {
        let key = draft_key(thread);
        if text.is_empty() {
            self.store.remove(&key);
            self.state().owned.remove(thread.as_str());
        } else if self.store.set(&key, text) {
            self.state()
                .owned
                .insert(thread.as_str().to_owned(), text.to_owned());
        } else {
            self.state().owned.remove(thread.as_str());
        }
    }

    /// Another document wrote the thread's draft key (a `storage` event): this tab is no longer
    /// its writer.
    pub fn draft_written_elsewhere(&self, thread: &ThreadId) {
        self.state().owned.remove(thread.as_str());
    }

    fn release_draft(&self, thread: &ThreadId, sent_text: &str) {
        let key = draft_key(thread);
        let mine = self
            .state()
            .owned
            .get(thread.as_str())
            .is_some_and(|written| written == sent_text);
        if mine && self.store.get(&key).as_deref() == Some(sent_text) {
            self.store.remove(&key);
            self.state().owned.remove(thread.as_str());
        }
    }
}

pub fn draft_key(thread: &ThreadId) -> String {
    format!("{DRAFT_PREFIX}{thread}")
}

fn pending_key(submission: &str) -> String {
    format!("{PENDING_PREFIX}{submission}")
}

/// The message of a `SendChat` that has no attachments: its submission, thread and text. Only
/// such a message outlasts the page.
fn outlasting_message(command: &Command) -> Option<(String, ThreadId, String)> {
    match command {
        Command::Conversation(ConversationCommand::SendChat(chat))
            if chat.attachments.is_empty() =>
        {
            Some((
                chat.submission_id.to_string(),
                chat.thread.clone(),
                chat.text.clone(),
            ))
        }
        _ => None,
    }
}

fn submission_of(envelope: &str) -> Option<String> {
    let envelope = serde_json::from_str::<RequestEnvelope>(envelope).ok()?;
    let RequestBody::Command(command) = &envelope.body else {
        return None;
    };
    outlasting_message(command).map(|(submission, ..)| submission)
}

/// A request that cannot be written as JSON is not sent. The serializer's own text says nothing
/// the person can act on.
pub(super) fn unserializable() -> ClientError {
    ClientError::Transport(workbench_client::TransportError::ProtocolViolation(
        "the request could not be serialized".into(),
    ))
}
