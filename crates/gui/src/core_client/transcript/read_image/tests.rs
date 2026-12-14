//! The picture of a `read` call in its card: which calls get one, and what the card draws while
//! the file is read, once it is, and when it cannot be.
use std::{cell::RefCell, rc::Rc};

use egui_kittest::{Harness, kittest::Queryable};
use workbench_protocol::views::ToolCallView;

use super::*;
use crate::panes::file_viewer::install_image_loader_for_tests;

fn call(name: &str, status: &str, detail: Option<&str>) -> ToolCallView {
    let mut call = serde_json::json!({
        "tool_name": name, "call_id": "c1", "status": status,
    });
    if let Some(detail) = detail {
        call["detail"] = serde_json::json!({"type": "inline", "payload": {"text": detail}});
    }
    serde_json::from_value(call).unwrap()
}

/// The details as the history shows them to the client: a `key: value` line per entry (the keys
/// in the order the projection of the real `read` result gives, see the end-to-end test).
fn detail(path: &std::path::Path, media_type: &str) -> String {
    format!(
        "bytes: 70\nheight: 3\nmedia_type: {media_type}\npath: {}\nwidth: 4",
        path.display()
    )
}

// Given: calls of every kind
// Then: only a successful read that names an absolute image file has a picture; a relative path
//       (the client knows no working folder), another tool, a failure, a text file and details
//       that are not there or not readable have none
#[test]
fn only_a_successful_read_of_an_absolute_image_path_has_a_picture() {
    let absolute = std::path::Path::new(if cfg!(windows) {
        "C:\\a\\b.png"
    } else {
        "/a/b.png"
    });
    let shown = call("read", "succeeded", Some(&detail(absolute, "image/png")));
    assert_eq!(image_path(&shown).as_deref(), Some(absolute));
    for (kind, tool) in [
        (
            "relative",
            call(
                "read",
                "succeeded",
                Some(&detail("b.png".as_ref(), "image/png")),
            ),
        ),
        (
            "other tool",
            call("write", "succeeded", Some(&detail(absolute, "image/png"))),
        ),
        (
            "failed",
            call("read", "failed", Some(&detail(absolute, "image/png"))),
        ),
        (
            "text",
            call("read", "succeeded", Some(&detail(absolute, "text/plain"))),
        ),
        ("no details", call("read", "succeeded", None)),
        (
            "bad details",
            call("read", "succeeded", Some("no such line")),
        ),
        (
            "json details",
            call(
                "read",
                "succeeded",
                Some(r#"{"path":"/a/b.png","media_type":"image/png"}"#),
            ),
        ),
    ] {
        assert_eq!(image_path(&tool), None, "{kind}");
    }
}

/// The waiter the loader installed by the first frame gives.
type Loads = Rc<RefCell<Option<Box<dyn Fn() -> usize>>>>;

struct Rig {
    harness: Harness<'static, ()>,
    loads: Loads,
}

impl Rig {
    /// `tool` drawn `above` points below the top of a small view.
    fn new(tool: ToolCallView, above: f32) -> Self {
        let loads: Loads = Rc::default();
        let installed = loads.clone();
        let harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(400.0, 300.0))
            .build_ui(move |ui| {
                if installed.borrow().is_none() {
                    *installed.borrow_mut() =
                        Some(Box::new(install_image_loader_for_tests(ui.ctx())));
                }
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(above);
                    show(ui, &tool);
                });
            });
        Self { harness, loads }
    }

    /// Blocks on the loader's completion signal; how many loads it had started.
    fn loaded(&self) -> usize {
        (self.loads.borrow().as_ref().expect("a frame was drawn"))()
    }
}

fn image_shapes(harness: &Harness<'_, ()>) -> usize {
    harness
        .output()
        .shapes
        .iter()
        .filter(|shape| {
            matches!(&shape.shape, egui::epaint::Shape::Rect(rect)
                if rect.brush.as_ref().is_some_and(|brush| matches!(
                    brush.fill_texture_id, egui::TextureId::Managed(id) if id > 0)))
        })
        .count()
}

// Given: a read of an image file in view
// When: the file is loaded
// Then: the picture is drawn once the loader says it is done, and no placeholder stays
#[test]
fn a_read_image_in_view_is_loaded_and_drawn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("picture.png");
    image::RgbImage::new(4, 3).save(&path).unwrap();
    let mut rig = Rig::new(
        call("read", "succeeded", Some(&detail(&path, "image/png"))),
        0.0,
    );
    rig.harness.step();
    assert_eq!(rig.loaded(), 1);
    rig.harness.run();
    assert!(rig.harness.query_by_label("Loading image…").is_none());
    assert!(image_shapes(&rig.harness) >= 1);
}

// Given: a read whose card is far below the view
// Then: the file is not read at all
#[test]
fn a_card_that_was_never_in_view_reads_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("picture.png");
    image::RgbImage::new(4, 3).save(&path).unwrap();
    let mut rig = Rig::new(
        call("read", "succeeded", Some(&detail(&path, "image/png"))),
        5000.0,
    );
    rig.harness.run();
    assert_eq!(rig.loaded(), 0);
    assert_eq!(image_shapes(&rig.harness), 0);
}

// Given: files that cannot be shown (not an image, missing, over the pixel limit)
// Then: nothing is drawn for them, not even a placeholder or an error: the card keeps its text
#[test]
fn a_file_that_cannot_be_shown_leaves_the_card_as_text() {
    let dir = tempfile::tempdir().unwrap();
    let garbage = dir.path().join("garbage.png");
    std::fs::write(&garbage, b"not a png").unwrap();
    let huge = dir.path().join("huge.png");
    image::GrayImage::new(8000, 3000).save(&huge).unwrap();
    for path in [garbage, dir.path().join("missing.png"), huge] {
        let mut rig = Rig::new(
            call("read", "succeeded", Some(&detail(&path, "image/png"))),
            0.0,
        );
        rig.harness.step();
        assert_eq!(rig.loaded(), 1, "{path:?}");
        rig.harness.run();
        assert!(
            rig.harness.query_by_label("Loading image…").is_none(),
            "{path:?}"
        );
        assert_eq!(image_shapes(&rig.harness), 0, "{path:?}");
    }
}
