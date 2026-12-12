//! Keeps the canvas where the person can see it (plan v3 B1): on every change of the visual
//! viewport (`resize`, `scroll`) and when a field takes the focus or is typed in (`focusin`,
//! `input`), the stage is given the box [`stage_box`] says. It is set through the CSSOM, never as
//! a style attribute.
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::HtmlElement;

use crate::core_client::web_shell::viewport::{Viewport, stage_box};

fn read(window: &web_sys::Window) -> Option<Viewport> {
    let layout_width = window.inner_width().ok()?.as_f64()?;
    let layout_height = window.inner_height().ok()?.as_f64()?;
    Some(match window.visual_viewport() {
        Some(visual) => Viewport {
            layout_width,
            layout_height,
            width: visual.width(),
            height: visual.height(),
            offset_left: visual.offset_left(),
            offset_top: visual.offset_top(),
            scale: visual.scale(),
        },
        None => Viewport {
            layout_width,
            layout_height,
            width: layout_width,
            height: layout_height,
            offset_left: 0.0,
            offset_top: 0.0,
            scale: 1.0,
        },
    })
}

fn apply(stage: &HtmlElement) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(viewport) = read(&window) else {
        return;
    };
    let bounds = stage_box(viewport);
    let style = stage.style();
    for (name, value) in [
        ("left", bounds.left),
        ("top", bounds.top),
        ("width", bounds.width),
        ("height", bounds.height),
    ] {
        let _ = style.set_property(name, &format!("{value}px"));
    }
}

/// Starts following the visual viewport with `stage`. The listeners live as long as the page.
pub fn install(stage: &HtmlElement) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let target_stage = stage.clone();
    let on_change = Closure::<dyn FnMut()>::new(move || apply(&target_stage));
    let callback = on_change.as_ref().unchecked_ref::<js_sys::Function>();
    if let Some(visual) = window.visual_viewport() {
        let _ = visual.add_event_listener_with_callback("resize", callback);
        let _ = visual.add_event_listener_with_callback("scroll", callback);
    }
    let _ = window.add_event_listener_with_callback("resize", callback);
    let _ = window.add_event_listener_with_callback("focusin", callback);
    if let Some(document) = window.document() {
        let _ = document.add_event_listener_with_callback("input", callback);
    }
    on_change.forget();
    apply(stage);
}
