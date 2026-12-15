//! What only a browser tab has, for the Web's shell: the address bar and `localStorage`. The
//! page that starts the shell reads [`hash`] when it opens and on every `hashchange`
//! (`WebShell::apply_hash`), and writes what `CoreClientScreen::take_web_hash` gives with
//! [`push_hash`], so each screen is an entry of the history.

pub mod dom;
pub mod viewport;

/// The address bar's hash (`#/t/thr-1`), or nothing when the page has no window.
pub fn hash() -> String {
    web_sys::window()
        .and_then(|window| window.location().hash().ok())
        .unwrap_or_default()
}

/// Puts `hash` in the address bar as a new entry of the history.
pub fn push_hash(hash: &str) {
    let Some(window) = web_sys::window() else {
        return;
    };
    if let Ok(history) = window.history() {
        let _ = history.push_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(hash));
    }
}

/// Reload this page without changing its route.
pub(super) fn reload() {
    if let Some(window) = web_sys::window()
        && let Err(error) = window.location().reload()
    {
        tracing::warn!(?error, "could not reload the web UI");
    }
}

/// Whether the pointer of the device is a finger (`(pointer: coarse)`).
pub fn coarse_pointer() -> bool {
    web_sys::window()
        .and_then(|window| window.match_media("(pointer: coarse)").ok().flatten())
        .is_some_and(|query| query.matches())
}

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

/// What `localStorage` holds under `key`; nothing when it holds none or cannot be read (a
/// private window can refuse it).
pub fn storage_get(key: &str) -> Option<String> {
    storage()?.get_item(key).ok().flatten()
}

/// Writes `value` under `key`; the reason when the browser refuses (the quota, a private window).
pub fn storage_set(key: &str, value: &str) -> Result<(), String> {
    storage()
        .ok_or_else(|| "localStorage is not available".to_owned())?
        .set_item(key, value)
        .map_err(|error| format!("{error:?}"))
}
