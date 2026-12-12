//! The draft of a conversation's composer in a browser tab (plan v3 §2.3).
//!
//! The key is `evorch:draft:<thread>`, plain text, shared with the page at `/`. It is written when
//! the person edits the composer of this tab, and when a message is restored into it. It is not
//! written when the screen empties the composer by itself (a message that was sent, the core's
//! answer to it): sending removes the key, in the sending gate, only if it holds the words sent.
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use workbench_protocol::ids::ThreadId;

/// Where the drafts are kept.
pub trait DraftStore {
    fn get(&self, thread: &ThreadId) -> Option<String>;
    /// The person's words in the thread's composer; empty words remove the key.
    fn put(&self, thread: &ThreadId, text: &str);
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
}

#[cfg(test)]
impl MemoryDrafts {
    pub fn installed() -> Self {
        let store = Self::default();
        install(Rc::new(store.clone()));
        store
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
}
