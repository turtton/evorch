//! The page's entry point (plan v3 C5): the connection of the tab, and the screen of the Web
//! shell (`CoreClientScreen::with_web_shell`) on the canvas of the page.
//!
//! What a browser tab adds to the screen is wired here and nowhere else: the address bar (the hash
//! when the page opens and on `hashchange`, a new entry for each screen the person goes to), the
//! pointer of the device, the layout and the selection kept in `localStorage`, the appearance
//! (the preset kept in `localStorage`, chosen from the theme picker), the page's text elements
//! and the visual viewport, and the drafts and the messages in flight kept under the keys of the
//! page at `/`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use wasm_bindgen::{JsCast, closure::Closure, prelude::wasm_bindgen};
use workbench_protocol::commands::Command;

use super::browser::{WebConnection, start};
use crate::core_client::web_shell::{self, WebShell, route::Route, theme_store};
use crate::core_client::{CoreClientScreen, Shared, connection::Action, persistence};
use crate::theme::style::ThemePreset;

/// The `<canvas>` of the page the build produces (`crates/gui/web/index.html`), and the stage
/// around it that follows the visual viewport.
const CANVAS_ID: &str = "evorch-canvas";
const STAGE_ID: &str = "stage";
thread_local! {
    /// The way into the connection of this page, for [`send_text`].
    static ACTIONS: RefCell<Option<mpsc::Sender<Action>>> = const { RefCell::new(None) };
    /// What the connection knows, for [`is_connected`].
    static SHARED: RefCell<Option<Arc<Mutex<Shared>>>> = const { RefCell::new(None) };
}

/// Whether the connection of this page has installed a session, so that an action is no longer
/// refused as made on a screen that is not the new one. A stopgap, like [`send_text`].
#[wasm_bindgen]
pub fn is_connected() -> bool {
    SHARED.with(|shared| {
        shared.borrow().as_ref().is_some_and(|shared| {
            shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .connected
        })
    })
}

/// Send `text` to `thread` of project `project` as a message, the way the composer will (C5): a
/// stopgap that lets the page be driven from outside until the screen has an input. Returns
/// whether the action was queued.
#[wasm_bindgen]
pub fn send_text(project: &str, thread: &str, text: &str) -> bool {
    let chat = serde_json::json!({
        "project": project,
        "thread": thread,
        "submission_id": format!("sub-{}", uuid::Uuid::new_v4()),
        "text": text,
        "attachments": [],
    });
    let Ok(chat) = serde_json::from_value(chat) else {
        return false;
    };
    let command =
        Command::Conversation(workbench_protocol::namespaces::ConversationCommand::SendChat(chat));
    ACTIONS.with(|actions| {
        actions.borrow().as_ref().is_some_and(|actions| {
            actions
                .try_send(Action::Command {
                    command,
                    draft: None,
                })
                .is_ok()
        })
    })
}

struct Entry {
    screen: Rc<RefCell<CoreClientScreen>>,
    /// Kept so that the connection lives as long as the page does.
    _connection: WebConnection,
}

impl eframe::App for Entry {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.screen.borrow_mut().raw_input_hook(raw_input);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let mut screen = self.screen.borrow_mut();
        screen.ui(ui);
        // eframe opens URLs with only a target argument, even for a new tab.
        // Consume these after the shell has applied its link/read-only filters:
        // never replace the workbench, or let the other tab access its opener.
        let links = ui.ctx().output_mut(|output| {
            output
                .commands
                .extract_if(.., |command| {
                    matches!(command, egui::OutputCommand::OpenUrl(_))
                })
                .collect::<Vec<_>>()
        });
        if let Some(window) = web_sys::window() {
            for command in links {
                if let egui::OutputCommand::OpenUrl(open) = command
                    && crate::panes::web_link::is_web_url(&open.url)
                {
                    let _ = window.open_with_url_and_target_and_features(
                        &open.url,
                        "_blank",
                        "noopener,noreferrer",
                    );
                }
            }
        }
        // Each screen the person went to is an entry of the history.
        if let Some(hash) = screen.take_web_hash() {
            web_shell::browser::push_hash(&hash);
        }
    }
}

fn element<T: JsCast>(id: &str) -> Result<T, String> {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id(id))
        .and_then(|element| element.dyn_into::<T>().ok())
        .ok_or_else(|| format!("the page has no element #{id} of the kind the UI needs"))
}

/// Runs `handler` when `name` is fired at `target`, for as long as the page lives.
fn on(target: &web_sys::EventTarget, name: &str, handler: impl FnMut() + 'static) {
    let listener = Closure::<dyn FnMut()>::new(handler);
    let _ = target.add_event_listener_with_callback(name, listener.as_ref().unchecked_ref());
    listener.forget();
}

/// The listeners of the address bar and of the page's life: a hash the person (or the back
/// button) changed is followed, and the layout is saved when the page goes away.
fn watch_page(screen: &Rc<RefCell<CoreClientScreen>>, ctx: &egui::Context) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let (followed, repaint) = (screen.clone(), ctx.clone());
    on(window.as_ref(), "hashchange", move || {
        if let Some(web) = followed.borrow_mut().web_shell_mut() {
            web.apply_hash(&web_shell::browser::hash());
        }
        repaint.request_repaint();
    });
    let saved = screen.clone();
    on(window.as_ref(), "pagehide", move || {
        saved.borrow().save_state();
    });
    if let Some(document) = window.document() {
        let saved = screen.clone();
        let hidden = document.clone();
        on(document.as_ref(), "visibilitychange", move || {
            if hidden.visibility_state() == web_sys::VisibilityState::Hidden {
                saved.borrow().save_state();
            }
        });
    }
}

/// Creates the canvas's WebGL context with `antialias: false`, before eframe asks for it.
///
/// eframe 0.38 calls `getContext("webgl2")` (then `"webgl"`) without attributes, so the browser
/// gives the canvas a 4x multisampled back buffer. egui already feathers the edges of its shapes,
/// so the samples add no visible quality but make every frame costlier to render and to read back
/// (Chromium emulation of a phone-sized canvas at a device pixel ratio of 2.6 showed about 10 ms
/// per frame; that is an observation there, not a guarantee of any browser). A canvas
/// keeps the context it was first given and returns it for the same kind later, so eframe picks up
/// this one: WebGL2 where the browser has it, otherwise WebGL1, as eframe's own order would.
fn create_context_without_msaa(canvas: &web_sys::HtmlCanvasElement) {
    let attributes = js_sys::Object::new();
    if js_sys::Reflect::set(&attributes, &"antialias".into(), &false.into()).is_err() {
        return;
    }
    for kind in ["webgl2", "webgl"] {
        if matches!(
            canvas.get_context_with_context_options(kind, &attributes),
            Ok(Some(_))
        ) {
            return;
        }
    }
}

/// Start the page: the connection of the tab, and the Web shell on the canvas of the page.
pub async fn run() -> Result<(), String> {
    let canvas: web_sys::HtmlCanvasElement = element(CANVAS_ID)?;
    let stage: web_sys::HtmlElement = element(STAGE_ID)?;
    web_shell::browser::viewport::install(&stage);
    create_context_without_msaa(&canvas);
    eframe::WebRunner::new()
        .start(
            canvas,
            eframe::WebOptions::default(),
            Box::new(move |creation| {
                let ctx = creation.egui_ctx.clone();
                let preset = theme_store::browser_saved().unwrap_or(ThemePreset::Graphite);
                crate::theme::style::install_preset(&ctx, preset);
                web_shell::browser::dom::BrowserDom::install(&ctx, stage);
                let connection = start(ctx.clone());
                ACTIONS.with(|actions| *actions.borrow_mut() = Some(connection.actions.clone()));
                SHARED.with(|shared| *shared.borrow_mut() = Some(Arc::clone(&connection.shared)));
                let web = WebShell::default()
                    .with_route(Route::parse(&web_shell::browser::hash()))
                    .with_coarse_pointer(web_shell::browser::coarse_pointer());
                let screen = CoreClientScreen::new(
                    Arc::clone(&connection.shared),
                    connection.actions.clone(),
                    None,
                    None,
                )
                .with_web_shell(web)
                .with_web_theme(preset, theme_store::browser_save())
                .with_state_store(persistence::ClientStateStore::browser());
                let screen = Rc::new(RefCell::new(screen));
                watch_page(&screen, &ctx);
                Ok(Box::new(Entry {
                    screen,
                    _connection: connection,
                }))
            }),
        )
        .await
        .map_err(|error| format!("{error:?}"))
}
