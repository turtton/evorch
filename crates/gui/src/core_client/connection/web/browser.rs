//! The page behind [`HttpTransport`] and [`KvStore`]: `fetch`, `EventSource` and `localStorage`,
//! and the page's own wake-ups. Nothing here decides anything; it is the browser's end of the
//! traits and is compiled and linted for `wasm32`, and run with the browser tests (C3).

use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use wasm_bindgen::{JsCast, JsValue, prelude::Closure};
use wasm_bindgen_futures::JsFuture;
use workbench_protocol::ids::ThreadId;

use super::{
    Gate, HttpReply, HttpTransport, KvStore, MemoryStore, NetworkError, SseItem, Wake, WebCore,
    gate::DRAFT_PREFIX, serve, transport::EventSource,
};
use crate::core_client::{Shared, connection::Action};

fn describe(error: &JsValue) -> NetworkError {
    NetworkError(
        error
            .as_string()
            .or_else(|| {
                js_sys::Reflect::get(error, &JsValue::from_str("message"))
                    .ok()
                    .and_then(|message| message.as_string())
            })
            .unwrap_or_else(|| "the request failed".to_owned()),
    )
}

/// `fetch` and `EventSource` of this page, against the origin that served it.
#[derive(Clone, Copy, Default)]
pub struct BrowserTransport;

fn start_fetch(url: &str, post: Option<&[u8]>) -> Result<js_sys::Promise, NetworkError> {
    let window = web_sys::window().ok_or_else(|| NetworkError("there is no window".into()))?;
    let init = web_sys::RequestInit::new();
    init.set_credentials(web_sys::RequestCredentials::SameOrigin);
    init.set_cache(web_sys::RequestCache::NoStore);
    if let Some(body) = post {
        let headers = web_sys::Headers::new().map_err(|error| describe(&error))?;
        headers
            .set("content-type", "application/json")
            .map_err(|error| describe(&error))?;
        init.set_method("POST");
        init.set_headers(&headers);
        init.set_body(&js_sys::Uint8Array::from(body));
    }
    Ok(window.fetch_with_str_and_init(url, &init))
}

async fn read_reply(
    started: Result<js_sys::Promise, NetworkError>,
) -> Result<HttpReply, NetworkError> {
    let response = JsFuture::from(started?)
        .await
        .map_err(|error| describe(&error))?;
    let response: web_sys::Response = response
        .dyn_into()
        .map_err(|_| NetworkError("the answer was not a response".into()))?;
    let status = response.status();
    let buffer = response.array_buffer().map_err(|error| describe(&error))?;
    let buffer = JsFuture::from(buffer)
        .await
        .map_err(|error| describe(&error))?;
    Ok(HttpReply {
        status,
        body: js_sys::Uint8Array::new(&buffer).to_vec(),
    })
}

impl HttpTransport for BrowserTransport {
    type Events = BrowserEvents;

    fn post(
        &self,
        body: Vec<u8>,
    ) -> impl std::future::Future<Output = Result<HttpReply, NetworkError>> {
        // `fetch` is called here, not when the future is first polled: the request is on its way
        // even if the future is dropped.
        let started = start_fetch("/api/v1/request", Some(&body));
        read_reply(started)
    }

    fn health(&self) -> impl std::future::Future<Output = Result<HttpReply, NetworkError>> {
        read_reply(start_fetch("/api/v1/health", None))
    }

    fn open_events(&self, scope: &str) -> BrowserEvents {
        BrowserEvents::open(scope)
    }
}

/// An `EventSource` whose messages are queued for [`EventSource::next`].
pub struct BrowserEvents {
    source: Option<web_sys::EventSource>,
    messages: mpsc::UnboundedReceiver<SseItem>,
    _listeners: Vec<Closure<dyn FnMut(JsValue)>>,
}

impl BrowserEvents {
    fn open(scope: &str) -> Self {
        let (tx, messages) = mpsc::unbounded_channel();
        let url = format!(
            "/api/v1/events?scope={}",
            String::from(js_sys::encode_uri_component(scope))
        );
        let Ok(source) = web_sys::EventSource::new(&url) else {
            let _ = tx.send(SseItem::Failed);
            return Self {
                source: None,
                messages,
                _listeners: Vec::new(),
            };
        };
        let mut listeners = Vec::new();
        for name in ["subscription_started", "ui_event"] {
            let tx = tx.clone();
            let listener = Closure::<dyn FnMut(JsValue)>::new(move |event: JsValue| {
                let data = event
                    .dyn_ref::<web_sys::MessageEvent>()
                    .and_then(|message| message.data().as_string());
                let _ = tx.send(match data {
                    Some(data) => SseItem::Message {
                        name: name.to_owned(),
                        data,
                    },
                    None => SseItem::Failed,
                });
            });
            let _ =
                source.add_event_listener_with_callback(name, listener.as_ref().unchecked_ref());
            listeners.push(listener);
        }
        // The browser would reconnect after an error on its own, with `Last-Event-ID`: the
        // source is closed at once, and the loop opens another when it decides to.
        let failing = source.clone();
        let failed = Closure::<dyn FnMut(JsValue)>::new(move |_: JsValue| {
            failing.close();
            let _ = tx.send(SseItem::Failed);
        });
        let _ = source.add_event_listener_with_callback("error", failed.as_ref().unchecked_ref());
        listeners.push(failed);
        Self {
            source: Some(source),
            messages,
            _listeners: listeners,
        }
    }
}

impl EventSource for BrowserEvents {
    async fn next(&mut self) -> SseItem {
        self.messages.recv().await.unwrap_or(SseItem::Failed)
    }

    fn close(&mut self) {
        if let Some(source) = &self.source {
            source.close();
        }
    }
}

impl Drop for BrowserEvents {
    fn drop(&mut self) {
        self.close();
    }
}

/// `localStorage`, or the page's memory when the browser gives none.
#[derive(Clone)]
pub enum PageStore {
    Local(web_sys::Storage),
    Memory(MemoryStore),
}

impl PageStore {
    pub fn open() -> Self {
        web_sys::window()
            .and_then(|window| window.local_storage().ok().flatten())
            .map_or_else(|| Self::Memory(MemoryStore::default()), Self::Local)
    }
}

impl KvStore for PageStore {
    fn get(&self, key: &str) -> Option<String> {
        match self {
            Self::Local(storage) => storage.get_item(key).ok().flatten(),
            Self::Memory(memory) => memory.get(key),
        }
    }

    fn set(&self, key: &str, value: &str) -> bool {
        match self {
            Self::Local(storage) => storage.set_item(key, value).is_ok(),
            Self::Memory(memory) => memory.set(key, value),
        }
    }

    fn remove(&self, key: &str) {
        match self {
            Self::Local(storage) => {
                let _ = storage.remove_item(key);
            }
            Self::Memory(memory) => memory.remove(key),
        }
    }

    fn keys(&self, prefix: &str) -> Vec<String> {
        match self {
            Self::Local(storage) => (0..storage.length().unwrap_or(0))
                .filter_map(|index| storage.key(index).ok().flatten())
                .filter(|key| key.starts_with(prefix))
                .collect(),
            Self::Memory(memory) => memory.keys(prefix),
        }
    }
}

/// The connection of this page, as the screen of the browser takes it.
pub struct WebConnection {
    pub shared: Arc<Mutex<Shared>>,
    pub actions: mpsc::Sender<Action>,
    pub core: WebCore<BrowserTransport, PageStore>,
}

/// Start the connection loop of this page and the listeners that feed it.
pub fn start(ctx: egui::Context) -> WebConnection {
    let core = WebCore::new(BrowserTransport, Gate::new(PageStore::open()));
    let shared = Arc::new(Mutex::new(Shared::default()));
    let (actions, action_rx) = mpsc::channel(64);
    let (wake, wake_rx) = mpsc::unbounded_channel();
    listen(&wake, core.gate().clone());
    wasm_bindgen_futures::spawn_local(serve(core.clone(), action_rx, wake_rx, shared.clone(), ctx));
    WebConnection {
        shared,
        actions,
        core,
    }
}

/// The page tells the loop it became visible or online, and the gate that another document wrote
/// a draft. Each listener lives as long as the page does.
fn listen(wake: &mpsc::UnboundedSender<Wake>, gate: Gate<PageStore>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    if let Some(document) = window.document() {
        let wake = wake.clone();
        let visible = document.clone();
        let listener = Closure::<dyn FnMut(JsValue)>::new(move |_: JsValue| {
            if visible.visibility_state() == web_sys::VisibilityState::Visible {
                let _ = wake.send(Wake::Visible);
            }
        });
        let _ = document.add_event_listener_with_callback(
            "visibilitychange",
            listener.as_ref().unchecked_ref(),
        );
        listener.forget();
    }
    let online = wake.clone();
    let listener = Closure::<dyn FnMut(JsValue)>::new(move |_: JsValue| {
        let _ = online.send(Wake::Online);
    });
    let _ = window.add_event_listener_with_callback("online", listener.as_ref().unchecked_ref());
    listener.forget();
    let listener = Closure::<dyn FnMut(JsValue)>::new(move |event: JsValue| {
        let key = event
            .dyn_ref::<web_sys::StorageEvent>()
            .and_then(web_sys::StorageEvent::key);
        if let Some(thread) = key
            .as_deref()
            .and_then(|key| key.strip_prefix(DRAFT_PREFIX))
            .and_then(|thread| ThreadId::new(thread).ok())
        {
            gate.draft_written_elsewhere(&thread);
        }
    });
    let _ = window.add_event_listener_with_callback("storage", listener.as_ref().unchecked_ref());
    listener.forget();
}
