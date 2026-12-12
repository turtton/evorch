//! The draft of a conversation's composer in a browser tab (plan v3 §2.3).
//!
//! The key is `evorch:draft:<thread>`, plain text, shared with the page at `/`. It is written when
//! the person edits the composer of this tab, and when a message is restored into it. It is not
//! written when the screen empties the composer by itself (a message that was sent, the core's
//! answer to it): sending removes the key, in the sending gate, only if it holds the words sent.
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use workbench_protocol::ids::{ProjectId, ThreadId};

/// Where the drafts are kept.
pub trait DraftStore {
    fn get(&self, thread: &ThreadId) -> Option<String>;
    /// The person's words in the thread's composer; empty words remove the key.
    fn put(&self, thread: &ThreadId, text: &str);
    /// The thread id of the unsent new conversation `project` has open. Its draft is kept under
    /// that id, so a page opened again must find the same id to find the draft.
    fn new_conversation(&self, project: &ProjectId) -> Option<ThreadId>;
    /// Keeps `thread` as the unsent new conversation of `project`.
    fn keep_new_conversation(&self, project: &ProjectId, thread: &ThreadId);
    /// The unsent new conversation `thread` is gone: the core has the thread now.
    fn forget_new_conversation(&self, thread: &str);
    /// The project whose unsent new conversation `thread` is.
    fn new_conversation_project(&self, thread: &ThreadId) -> Option<ProjectId>;
}

thread_local! {
    static STORE: RefCell<Option<Rc<dyn DraftStore>>> = const { RefCell::new(None) };
}

/// Makes `store` where the drafts of this tab are kept.
pub fn install(store: Rc<dyn DraftStore>) {
    STORE.with(|slot| *slot.borrow_mut() = Some(store));
}

pub fn uninstall() {
    STORE.with(|slot| *slot.borrow_mut() = None);
}

fn store() -> Option<Rc<dyn DraftStore>> {
    STORE.with(|slot| slot.borrow().clone())
}

/// The person edited the composer of `thread`, or restored a message into it.
pub fn edited(thread: &ThreadId, text: &str) {
    if let Some(store) = store() {
        store.put(thread, text);
    }
}

/// The thread id kept for the unsent new conversation of `project`, if a page kept one.
pub fn new_conversation(project: &ProjectId) -> Option<ThreadId> {
    store()?.new_conversation(project)
}

pub fn keep_new_conversation(project: &ProjectId, thread: &ThreadId) {
    if let Some(store) = store() {
        store.keep_new_conversation(project, thread);
    }
}

pub fn forget_new_conversation(thread: &str) {
    if let Some(store) = store() {
        store.forget_new_conversation(thread);
    }
}

pub fn new_conversation_project(thread: &ThreadId) -> Option<ProjectId> {
    store()?.new_conversation_project(thread)
}

const LOADED: &str = "core-client-web-drafts-loaded";

/// The draft kept for `thread`, once per tab and thread: the first time the composer of the
/// thread is drawn with no words of its own. Later the composer is the tab's, and the key is only
/// written.
pub fn take_saved(ctx: &egui::Context, thread: &ThreadId, current: &str) -> Option<String> {
    let store = store()?;
    let first = ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<BTreeSet<String>>(egui::Id::unique(LOADED))
            .insert(thread.to_string())
    });
    if !first || !current.is_empty() {
        return None;
    }
    store.get(thread).filter(|saved| !saved.is_empty())
}

/// A store in memory, for the tests.
#[cfg(test)]
#[derive(Clone, Default)]
pub struct MemoryDrafts {
    kept: Rc<RefCell<std::collections::BTreeMap<String, String>>>,
    new_conversations: Rc<RefCell<std::collections::BTreeMap<String, String>>>,
}

#[cfg(test)]
impl MemoryDrafts {
    pub fn installed() -> Self {
        let store = Self::default();
        install(Rc::new(store.clone()));
        store
    }

    /// Makes this store the browser's again, for a window opened later on the same storage.
    pub fn install_again(&self) {
        install(Rc::new(self.clone()));
    }

    /// Another tab of the same browser: the drafts are shared (`localStorage`), what belongs to a
    /// tab (`sessionStorage`) is not.
    pub fn other_tab(&self) -> Self {
        Self {
            kept: self.kept.clone(),
            new_conversations: Rc::default(),
        }
    }

    pub fn set(&self, thread: &str, text: &str) {
        self.kept
            .borrow_mut()
            .insert(thread.to_owned(), text.to_owned());
    }

    pub fn text(&self, thread: &str) -> Option<String> {
        self.kept.borrow().get(thread).cloned()
    }
}

#[cfg(test)]
impl DraftStore for MemoryDrafts {
    fn get(&self, thread: &ThreadId) -> Option<String> {
        self.text(thread.as_str())
    }

    fn put(&self, thread: &ThreadId, text: &str) {
        if text.is_empty() {
            self.kept.borrow_mut().remove(thread.as_str());
        } else {
            self.set(thread.as_str(), text);
        }
    }

    fn new_conversation(&self, project: &ProjectId) -> Option<ThreadId> {
        let kept = self
            .new_conversations
            .borrow()
            .get(project.as_str())
            .cloned();
        kept.and_then(|thread| ThreadId::new(thread).ok())
    }

    fn keep_new_conversation(&self, project: &ProjectId, thread: &ThreadId) {
        self.new_conversations
            .borrow_mut()
            .insert(project.to_string(), thread.to_string());
    }

    fn forget_new_conversation(&self, thread: &str) {
        self.new_conversations
            .borrow_mut()
            .retain(|_, kept| kept != thread);
    }

    fn new_conversation_project(&self, thread: &ThreadId) -> Option<ProjectId> {
        let found = self
            .new_conversations
            .borrow()
            .iter()
            .find_map(|(project, kept)| (kept == thread.as_str()).then(|| project.clone()));
        found.and_then(|project| ProjectId::new(project).ok())
    }
}
