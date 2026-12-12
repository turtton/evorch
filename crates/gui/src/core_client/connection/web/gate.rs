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
//! **A send removes the draft it came from, as the page at `/` does.** The draft key
//! (`evorch:draft:<thread>`, plain text, shared with the page at `/`) is written when the person
//! edits the composer of this tab or restores a message into it. When a message goes out (after
//! its record was tried, before the POST) the key is removed if it holds the text sent, whether or
//! not the record could be stored and whether or not the message has attachments; if it holds
//! other words it stays. Another tab that stored the same words loses them too: the key says
//! nothing of who wrote it (a lead decision, accepted until the old page is gone). What the core
//! answers never touches the key, and neither does the screen emptying its composer by itself.
//!
//! **The first message of a new conversation (`CreateExecution`) is the one exception.** Nothing
//! shows it while it is under way (the new conversation's screen has no bubble), so its key is not
//! removed at the send: it goes when the core took the message in (an answer or a receipt that says
//! so; [`Gate::applied`]) and only if it still holds the words sent. A refusal, a lost answer and
//! Dismiss never remove it. A page reloaded between the POST and the core's answer can therefore
//! find the words of a message the core did take in as a draft again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use workbench_client::ClientError;
use workbench_protocol::{
    commands::Command,
    envelope::{RequestBody, RequestEnvelope},
    handshake::{ProtocolVersion, ServerHello},
    ids::{CoreIdentity, ProjectId, RequestId, SessionId, ThreadId},
    namespaces::ConversationCommand,
};

use super::store::KvStore;

pub const PENDING_PREFIX: &str = "evorch:pending:";
pub const DRAFT_PREFIX: &str = "evorch:draft:";
/// `evorch:new-conversation:<project>` (in the tab's own storage, `sessionStorage`) holds the thread id
/// of the unsent new conversation the project has open in this tab, so that the page opened again in
/// the tab finds its draft (kept in the shared storage under that id). Another tab's New makes
/// its own id.
pub const NEW_CONVERSATION_PREFIX: &str = "evorch:new-conversation:";

fn new_conversation_key(project: &ProjectId) -> String {
    format!("{NEW_CONVERSATION_PREFIX}{project}")
}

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
    /// The submission of the chat message the request carries: what a bubble of the screen is bound
    /// to from the moment it is made, before the request has an id the screen knows.
    pub submission: Option<String>,
    /// Whether the record is in storage, and so outlives the page.
    pub persisted: bool,
    /// The core refused the request for good (its answer or its receipt said so): it was not
    /// sent, and is never posted again.
    pub refused: bool,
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
    /// The core refused the request for good. The text stays, to be restored or dismissed; the
    /// request is never posted again.
    refused: bool,
}

#[derive(Default)]
struct State {
    sent: HashMap<RequestId, Sent>,
}

/// A record found in storage that this page did not make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovered {
    pub request_id: RequestId,
    pub thread: ThreadId,
    /// The core refused it for good: it was not sent.
    pub refused: bool,
    /// It was made by a page that spoke another protocol version: it is never sent again.
    pub foreign: bool,
    /// The words of the message.
    pub text: String,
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
    /// What belongs to this tab alone (`sessionStorage`): the page opened again in the same tab
    /// finds it, another tab does not. The same store as `store` unless a page gives another.
    tab: S,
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
            tab: store.clone(),
            store,
            state: Arc::default(),
        }
    }

    /// Keeps what belongs to this tab alone in `tab` (`sessionStorage` in a page).
    #[must_use]
    pub fn with_tab_store(mut self, tab: S) -> Self {
        self.tab = tab;
        self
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
            submission: chat_submission(command),
            persisted: false,
            refused: false,
        };
        if let Some((submission, thread, _)) = &message {
            let stored = Stored {
                v: STORED_VERSION,
                protocol_version: hello.protocol_version,
                core: hello.core.clone(),
                thread: thread.clone(),
                envelope: text.clone(),
                refused: false,
            };
            sent.persisted = serde_json::to_string(&stored)
                .is_ok_and(|json| self.store.set(&pending_key(submission), &json));
        }
        self.state().sent.insert(request_id.clone(), sent);
        // As the page at `/` does at a send: the key goes when it holds the words sent. Whether the
        // record could be stored does not matter (the words stay in the tab's sending bubble).
        // The first message of a new conversation (`CreateExecution`) is not released here: no
        // bubble shows it and nothing else keeps its words, so the key stays until the core took
        // the message in ([`Self::applied`]).
        if let Command::Conversation(ConversationCommand::SendChat(chat)) = command {
            self.release_draft(&chat.thread, &chat.text);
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

    /// The core refused the request for good. A message that outlasts the page stays, marked as
    /// not sent (the person restores or dismisses it, and it is never posted again, whatever a
    /// receipt says later: the core's receipts do not outlast a restart); anything else is
    /// dropped.
    pub fn refused(&self, request_id: &RequestId) {
        let held = {
            let mut state = self.state();
            let Some(sent) = state.sent.get_mut(request_id) else {
                return;
            };
            if sent.persisted {
                sent.refused = true;
            }
            sent.clone()
        };
        if !held.persisted {
            self.forget(request_id);
            return;
        }
        let Some(submission) = submission_of(&held.envelope) else {
            return;
        };
        let (Some(thread), key) = (held.thread.clone(), pending_key(&submission)) else {
            return;
        };
        let stored = Stored {
            v: STORED_VERSION,
            protocol_version: held.protocol_version,
            core: held.core,
            thread,
            envelope: held.envelope,
            refused: true,
        };
        // A record that cannot be marked is removed, and its text with it (the draft key went at
        // the send): a later page must not find a request it could post.
        if !serde_json::to_string(&stored).is_ok_and(|json| self.store.set(&key, &json)) {
            self.store.remove(&key);
        }
    }

    /// The core took the request in: what [`Self::forget`] does, and for the first message of a new
    /// conversation the draft key goes too, when it still holds the words sent (it holds other
    /// words when the person typed again meanwhile). Only an answer of the core that took the
    /// message in comes here; a refusal, a lost answer and Dismiss never remove the key.
    pub fn applied(&self, request_id: &RequestId) {
        if let Some(sent) = self.lookup(request_id)
            && let Some((thread, text)) = first_message_in(&sent.envelope)
        {
            self.release_draft(&thread, &text);
        }
        self.forget(request_id);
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
        self.recover_all().found
    }

    /// [`Self::recover`], and how many records could not be read at all (so that the page can say
    /// so: a record that is not shown is not lost silently). A record made by a page of another
    /// protocol version is read as far as its words, which are shown to copy; it is never sent.
    pub fn recover_all(&self) -> Recovery {
        let mut found = Vec::new();
        let mut unreadable = 0;
        for key in self.store.keys(PENDING_PREFIX) {
            let Some(stored) = self
                .store
                .get(&key)
                .and_then(|json| serde_json::from_str::<Stored>(&json).ok())
                .filter(|stored| stored.v == STORED_VERSION)
            else {
                tracing::warn!(key, "a pending message in storage could not be read");
                unreadable += 1;
                continue;
            };
            let Some((request_id, session_id)) = identity_in(&stored.envelope) else {
                tracing::warn!(key, "a pending message in storage is not a request");
                unreadable += 1;
                continue;
            };
            let foreign = stored.protocol_version != ProtocolVersion::CURRENT
                || serde_json::from_str::<RequestEnvelope>(&stored.envelope).is_err();
            let text = text_in(&stored.envelope).unwrap_or_default();
            let sent = Sent {
                session_id,
                request_id: request_id.clone(),
                protocol_version: stored.protocol_version,
                core: stored.core,
                submission: submission_in(&stored.envelope),
                envelope: stored.envelope,
                thread: Some(stored.thread.clone()),
                persisted: true,
                refused: stored.refused,
            };
            found.push(Recovered {
                request_id: request_id.clone(),
                thread: stored.thread,
                refused: stored.refused,
                foreign,
                text,
            });
            self.state().sent.insert(request_id, sent);
        }
        Recovery { found, unreadable }
    }

    /// The words of the message a request carried, as this tab holds it.
    pub fn message_text(&self, request_id: &RequestId) -> Option<String> {
        text_in(&self.lookup(request_id)?.envelope)
    }

    /// Drops the record of the one message whose submission this is, in this tab and in storage:
    /// the bubble of a message knows its submission from the moment it is made, also when the core
    /// refused the message before the bubble knew a request, or has not answered yet. Records of
    /// other messages, whatever their words, are left alone.
    pub fn forget_submission(&self, submission: &str) {
        let held: Vec<RequestId> = self
            .state()
            .sent
            .values()
            .filter(|sent| sent.submission.as_deref() == Some(submission))
            .map(|sent| sent.request_id.clone())
            .collect();
        for request_id in held {
            self.forget(&request_id);
        }
        self.store.remove(&pending_key(submission));
    }

    // ---- drafts --------------------------------------------------------------------------

    /// The text of a thread's draft key.
    pub fn draft(&self, thread: &ThreadId) -> Option<String> {
        self.store.get(&draft_key(thread))
    }

    fn release_draft(&self, thread: &ThreadId, sent_text: &str) {
        let key = draft_key(thread);
        if self.store.get(&key).as_deref() == Some(sent_text) {
            self.store.remove(&key);
        }
    }

    /// The person edited this tab's composer, or restored a message into it: the key takes the
    /// text (an empty composer removes it).
    pub fn edit_draft(&self, thread: &ThreadId, text: &str) {
        let key = draft_key(thread);
        if text.is_empty() {
            self.store.remove(&key);
        } else {
            let _ = self.store.set(&key, text);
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

/// The submission of a chat message (a send, or the first message of a new conversation), whatever
/// it carries.
fn chat_submission(command: &Command) -> Option<String> {
    match command {
        Command::Conversation(
            ConversationCommand::SendChat(chat) | ConversationCommand::CreateExecution(chat),
        ) => Some(chat.submission_id.to_string()),
        _ => None,
    }
}

/// The thread and words of the first message of a new conversation (`CreateExecution`) an
/// envelope holds, when this page can read it.
fn first_message_in(envelope: &str) -> Option<(ThreadId, String)> {
    let envelope = serde_json::from_str::<RequestEnvelope>(envelope).ok()?;
    let RequestBody::Command(Command::Conversation(ConversationCommand::CreateExecution(chat))) =
        envelope.body
    else {
        return None;
    };
    Some((chat.thread, chat.text))
}

/// [`chat_submission`] of the request an envelope holds, when this page can read it.
fn submission_in(envelope: &str) -> Option<String> {
    let envelope = serde_json::from_str::<RequestEnvelope>(envelope).ok()?;
    let RequestBody::Command(command) = &envelope.body else {
        return None;
    };
    chat_submission(command)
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

/// What [`Gate::recover_all`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovery {
    pub found: Vec<Recovered>,
    /// Records that could not be read at all.
    pub unreadable: usize,
}

/// The request id and the session of an envelope, whatever protocol version wrote it.
fn identity_in(envelope: &str) -> Option<(RequestId, SessionId)> {
    let value = serde_json::from_str::<serde_json::Value>(envelope).ok()?;
    let request = RequestId::new(value.get("request_id")?.as_str()?).ok()?;
    let session = SessionId::new(value.get("session_id")?.as_str()?).ok()?;
    Some((request, session))
}

/// The words of the message an envelope carries: found by name under the request's payload, so
/// that an envelope of another protocol version can still be shown.
fn text_in(envelope: &str) -> Option<String> {
    fn find(value: &serde_json::Value) -> Option<String> {
        match value {
            serde_json::Value::Object(map) => map
                .get("text")
                .and_then(|text| text.as_str().map(str::to_owned))
                .or_else(|| map.values().find_map(find)),
            serde_json::Value::Array(items) => items.iter().find_map(find),
            _ => None,
        }
    }
    let value = serde_json::from_str::<serde_json::Value>(envelope).ok()?;
    find(value.get("payload")?)
}

impl<S: KvStore> crate::core_client::web_shell::outbox::Records for Gate<S> {
    fn forget(&self, request: &RequestId) {
        Gate::forget(self, request);
    }

    fn forget_submission(&self, submission: &str) {
        Gate::forget_submission(self, submission);
    }
}

impl<S: KvStore> crate::core_client::web_shell::drafts::DraftStore for Gate<S> {
    fn get(&self, thread: &ThreadId) -> Option<String> {
        self.draft(thread)
    }

    fn put(&self, thread: &ThreadId, text: &str) {
        self.edit_draft(thread, text);
    }

    fn new_conversation(&self, project: &ProjectId) -> Option<ThreadId> {
        let kept = self.tab.get(&new_conversation_key(project))?;
        ThreadId::new(kept).ok()
    }

    fn keep_new_conversation(&self, project: &ProjectId, thread: &ThreadId) {
        let _ = self
            .tab
            .set(&new_conversation_key(project), thread.as_str());
    }

    fn forget_new_conversation(&self, thread: &str) {
        for key in self.tab.keys(NEW_CONVERSATION_PREFIX) {
            if self.tab.get(&key).as_deref() == Some(thread) {
                self.tab.remove(&key);
            }
        }
    }

    fn new_conversation_project(&self, thread: &ThreadId) -> Option<ProjectId> {
        self.tab
            .keys(NEW_CONVERSATION_PREFIX)
            .into_iter()
            .find(|key| self.tab.get(key).as_deref() == Some(thread.as_str()))
            .and_then(|key| ProjectId::new(key.strip_prefix(NEW_CONVERSATION_PREFIX)?).ok())
    }
}
