//! The page's entry point (plan v3 C3): the smallest screen that starts the connection of the tab
//! and shows what it knows. It exists so that the page the build produces can be started and
//! observed against the Web adapter; the screens (C4) and the input (C5) replace it.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use wasm_bindgen::{JsCast, prelude::wasm_bindgen};
use workbench_protocol::commands::Command;

use super::browser::{WebConnection, start};
use crate::core_client::{Shared, connection::Action};

/// The `<canvas>` of the page the build produces (`crates/gui/web/index.html`).
const CANVAS_ID: &str = "evorch-canvas";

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
    shared: Arc<Mutex<Shared>>,
    /// Kept so that the connection lives as long as the page does.
    _connection: WebConnection,
}

impl eframe::App for Entry {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let shared = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ui.heading("evorch");
        ui.label(&shared.status);
        ui.label(if shared.connected {
            "Connected"
        } else {
            "Not connected"
        });
        ui.label(format!("{} threads", shared.cache.threads.len()));
    }
}

/// Start the page: the connection of the tab, and an egui screen on the canvas of the page.
pub async fn run() -> Result<(), String> {
    let canvas = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id(CANVAS_ID))
        .and_then(|element| element.dyn_into::<web_sys::HtmlCanvasElement>().ok())
        .ok_or_else(|| format!("the page has no canvas #{CANVAS_ID}"))?;
    eframe::WebRunner::new()
        .start(
            canvas,
            eframe::WebOptions::default(),
            Box::new(|creation| {
                let connection = start(creation.egui_ctx.clone());
                ACTIONS.with(|actions| *actions.borrow_mut() = Some(connection.actions.clone()));
                SHARED.with(|shared| *shared.borrow_mut() = Some(Arc::clone(&connection.shared)));
                Ok(Box::new(Entry {
                    shared: Arc::clone(&connection.shared),
                    _connection: connection,
                }))
            }),
        )
        .await
        .map_err(|error| format!("{error:?}"))
}
