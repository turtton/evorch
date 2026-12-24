//! The picture of a `read` call in its card: which calls get one, and what the card draws while
//! the file is read, once it is, and when it cannot be.
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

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

fn write_picture(path: &std::path::Path) {
    write_picture_sized(path, 320, 200);
}

fn write_picture_sized(path: &std::path::Path, width: u32, height: u32) {
    image::RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([
            (x * 255 / (width - 1)) as u8,
            (y * 255 / (height - 1)) as u8,
            if (x / 40 + y / 25) % 2 == 0 { 220 } else { 80 },
        ])
    })
    .save(path)
    .unwrap();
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
    draw_card: Rc<Cell<bool>>,
    transcript: Rc<Cell<egui::Id>>,
    discard_once: Rc<Cell<bool>>,
}

impl Rig {
    /// `tool` drawn `above` points below the top of a small view.
    fn new(tool: ToolCallView, above: f32) -> Self {
        Self::with_size(tool, above, egui::vec2(400.0, 300.0))
    }

    fn with_size(tool: ToolCallView, above: f32, size: egui::Vec2) -> Self {
        let loads: Loads = Rc::default();
        let installed = loads.clone();
        let draw_card = Rc::new(Cell::new(true));
        let show_card = draw_card.clone();
        let transcript = Rc::new(Cell::new(egui::Id::unique("read-image-test-transcript")));
        let draw_transcript = transcript.clone();
        let discard_once = Rc::new(Cell::new(false));
        let draw_discard_once = discard_once.clone();
        let harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(size)
            .build_ui(move |ui| {
                if installed.borrow().is_none() {
                    *installed.borrow_mut() =
                        Some(Box::new(install_image_loader_for_tests(ui.ctx())));
                }
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(above);
                    if show_card.get() {
                        show(ui, &tool, draw_transcript.get());
                    }
                });
                show_enlarged(ui.ctx(), draw_transcript.get());
                if draw_discard_once.replace(false) {
                    ui.ctx().request_discard("test repeated transcript pass");
                }
            });
        Self {
            harness,
            loads,
            draw_card,
            transcript,
            discard_once,
        }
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

fn save_screenshot(rig: &mut Rig, name: &str) {
    let Some(dir) = std::env::var_os("EVORCH_READ_IMAGE_SCREENSHOTS") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    rig.harness.set_render_cursor(false);
    rig.harness
        .render()
        .unwrap()
        .save(dir.join(format!("{name}.png")))
        .unwrap();
}

// Given: a read of an image file in view
// When: the file is loaded
// Then: the picture is drawn once the loader says it is done, and no placeholder stays
#[test]
fn a_read_image_in_view_is_loaded_and_drawn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("picture.png");
    write_picture_sized(&path, 1024, 640);
    let mut rig = Rig::with_size(
        call("read", "succeeded", Some(&detail(&path, "image/png"))),
        0.0,
        egui::vec2(1280.0, 800.0),
    );
    rig.harness.step();
    assert_eq!(rig.loaded(), 1);
    rig.harness.run();
    assert!(rig.harness.query_by_label("Loading image…").is_none());
    assert!(image_shapes(&rig.harness) >= 1);
    save_screenshot(&mut rig, "read-image-preview");
}

// Given: a small read image whose preview is bounded by the card width
// When: the preview is clicked
// Then: the modal shows the same image larger, bounded by the window and keeping its aspect ratio
#[test]
fn enlarged_read_image_is_larger_than_a_small_preview() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("picture.png");
    write_picture(&path);
    let mut rig = Rig::with_size(
        call("read", "succeeded", Some(&detail(&path, "image/png"))),
        0.0,
        egui::vec2(1280.0, 800.0),
    );
    rig.harness.step();
    assert_eq!(rig.loaded(), 1);
    rig.harness.run();
    let preview = rig.harness.get_by_label("Read image preview").rect();
    save_screenshot(&mut rig, "read-image-preview-small");

    rig.harness.get_by_label("Read image preview").click();
    rig.harness.run();
    let enlarged = rig.harness.get_by_label("Enlarged read image").rect();
    assert!(
        enlarged.width() > preview.width(),
        "enlarged width {} should exceed preview width {}",
        enlarged.width(),
        preview.width()
    );
    assert!(
        enlarged.height() > preview.height(),
        "enlarged height {} should exceed preview height {}",
        enlarged.height(),
        preview.height()
    );
    save_screenshot(&mut rig, "read-image-enlarged-small");
}

// Given: a read image preview and an open enlarged modal
// When: each supported close path is used
// Then: the modal appears through a discarded egui pass and closes on button, backdrop, or Escape
#[test]
fn clicking_a_read_image_opens_a_modal_that_each_close_path_dismisses() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("picture.png");
    write_picture_sized(&path, 1024, 640);
    let mut rig = Rig::with_size(
        call("read", "succeeded", Some(&detail(&path, "image/png"))),
        0.0,
        egui::vec2(1280.0, 800.0),
    );
    rig.harness.step();
    assert_eq!(rig.loaded(), 1);
    rig.harness.run();

    rig.harness.get_by_label("Read image preview").click();
    rig.harness.run();
    assert!(rig.harness.query_by_label("Close enlarged image").is_some());
    rig.discard_once.set(true);
    rig.harness.step();
    assert!(
        rig.harness.output().platform_output.num_completed_passes > 1,
        "the discarded frame should complete more than one egui pass"
    );
    assert!(rig.harness.query_by_label("Close enlarged image").is_some());
    save_screenshot(&mut rig, "read-image-enlarged");

    rig.harness.get_by_label("Close enlarged image").click();
    rig.harness.run();
    assert!(rig.harness.query_by_label("Close enlarged image").is_none());

    rig.harness.get_by_label("Read image preview").click();
    rig.harness.run();
    assert!(rig.harness.query_by_label("Close enlarged image").is_some());
    let outside = egui::pos2(5.0, 5.0);
    rig.harness.event(egui::Event::PointerMoved(outside));
    for pressed in [true, false] {
        rig.harness.event(egui::Event::PointerButton {
            pos: outside,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    rig.harness.run();
    assert!(rig.harness.query_by_label("Close enlarged image").is_none());

    rig.harness.get_by_label("Read image preview").click();
    rig.harness.run();
    assert!(rig.harness.query_by_label("Close enlarged image").is_some());
    rig.harness.key_press(egui::Key::Escape);
    rig.harness.run();
    assert!(rig.harness.query_by_label("Close enlarged image").is_none());
}

// Given: a read image modal is open
// When: its card is omitted from the virtualized transcript rows
// Then: the modal remains available until explicitly closed
#[test]
fn enlarged_modal_stays_open_when_the_read_card_is_not_drawn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("picture.png");
    write_picture(&path);
    let mut rig = Rig::new(
        call("read", "succeeded", Some(&detail(&path, "image/png"))),
        0.0,
    );
    rig.harness.step();
    assert_eq!(rig.loaded(), 1);
    rig.harness.run();

    rig.harness.get_by_label("Read image preview").click();
    rig.harness.run();
    assert!(rig.harness.query_by_label("Close enlarged image").is_some());

    rig.draw_card.set(false);
    rig.harness.run();
    assert!(rig.harness.query_by_label("Read image preview").is_none());
    assert!(rig.harness.query_by_label("Close enlarged image").is_some());
}

// Given: a read image modal belongs to one transcript
// When: another transcript is rendered
// Then: the original image is not shown in that transcript
#[test]
fn enlarged_modal_is_not_shown_in_a_different_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("picture.png");
    write_picture(&path);
    let mut rig = Rig::new(
        call("read", "succeeded", Some(&detail(&path, "image/png"))),
        0.0,
    );
    rig.harness.step();
    assert_eq!(rig.loaded(), 1);
    rig.harness.run();

    rig.harness.get_by_label("Read image preview").click();
    rig.harness.run();
    assert!(rig.harness.query_by_label("Close enlarged image").is_some());

    rig.transcript.set(egui::Id::unique("another-transcript"));
    rig.harness.run();
    assert!(rig.harness.query_by_label("Close enlarged image").is_none());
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
