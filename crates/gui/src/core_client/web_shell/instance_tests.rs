//! An edit sheet's outcome belongs to the dialog that opened it, and to the screen it was opened
//! on: going back and opening another conversation's dialog never carries the first one's text.
use super::*;

const KEY: &str = "pull-request-link-url";

/// One frame of a Web window of one column, with the field drawn when `field` is given.
fn frame(ctx: &egui::Context, web: &mut WebShell, field: Option<&mut String>) {
    frame_in(ctx, web, Layout::Compact, field);
}

fn frame_in(
    ctx: &egui::Context,
    web: &mut WebShell,
    layout: Layout,
    mut field: Option<&mut String>,
) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(390.0, 800.0),
        )),
        ..egui::RawInput::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        let ctx = ui.ctx().clone();
        web.begin_frame(&ctx, layout);
        if let Some(text) = field.as_deref_mut() {
            edit_through_sheet(ui, KEY, "Link pull request", "https://", text);
        }
        web.show_sheet(&ctx);
        dom::end_frame(&ctx);
    });
    output.textures_delta.clear();
}

fn instance(ctx: &egui::Context) -> u64 {
    with_mailbox(ctx, |mailbox| mailbox.instances[KEY].0)
}

fn done(ctx: &egui::Context, web: &WebShell, instance: u64, text: &str) {
    with_mailbox(ctx, |mailbox| {
        mailbox.closed.push(Closed {
            key: KEY.to_owned(),
            instance,
            generation: web.generation,
            outcome: sheet::Outcome::Done(text.to_owned()),
        });
    });
}

// Given: conversation A's Link dialog with its URL sheet open
// When: the person goes back (the sheet is dropped), and Done would have closed it, and the Link
//       dialog of conversation B is drawn
// Then: A's URL is not in B's dialog, and the sheet is gone
#[test]
fn a_url_typed_for_one_dialog_does_not_reach_the_next_one() {
    dom::uninstall();
    let ctx = egui::Context::default();
    let mut web = WebShell::default();
    let mut a = String::new();
    frame(&ctx, &mut web, Some(&mut a));
    let first = instance(&ctx);
    ask_edit_for(&ctx, KEY, first, "Link pull request", &a);
    frame(&ctx, &mut web, Some(&mut a));
    assert!(web.sheet.is_open(), "the tap opened the sheet");

    web.apply_hash("#/inbox");
    assert!(!web.sheet.is_open(), "leaving the screen drops the sheet");
    done(&ctx, &web, first, "https://github.com/a/a/pull/1");
    // A closed sheet of the screen that was left (a Done that raced the back button).
    with_mailbox(&ctx, |mailbox| mailbox.closed[0].generation = 0);

    let mut b = String::new();
    frame(&ctx, &mut web, None);
    frame(&ctx, &mut web, Some(&mut b));
    assert_ne!(
        instance(&ctx),
        first,
        "the dialog drawn again is a new instance"
    );
    frame(&ctx, &mut web, Some(&mut b));
    assert_eq!(b, "", "A's URL must not be written into B's dialog");
}

// Given: a sheet closed with Done for one instance of the field
// When: another instance of the same key is drawn on the same screen
// Then: only the instance that opened the sheet takes the text
#[test]
fn only_the_instance_that_opened_the_sheet_takes_its_text() {
    dom::uninstall();
    let ctx = egui::Context::default();
    let mut web = WebShell::default();
    let mut text = String::new();
    frame(&ctx, &mut web, Some(&mut text));
    let first = instance(&ctx);
    // The dialog closes (nothing is drawn), another one opens.
    frame(&ctx, &mut web, None);
    frame(&ctx, &mut web, None);
    done(&ctx, &web, first, "https://github.com/a/a/pull/1");
    let mut other = String::new();
    frame(&ctx, &mut web, Some(&mut other));
    assert_ne!(instance(&ctx), first);
    assert_eq!(other, "");

    // The instance that is still drawn takes it.
    let mut same = String::new();
    frame(&ctx, &mut web, Some(&mut same));
    let current = instance(&ctx);
    done(&ctx, &web, current, "https://github.com/b/b/pull/2");
    frame(&ctx, &mut web, Some(&mut same));
    assert_eq!(same, "https://github.com/b/b/pull/2");
}

// Given: a sheet opened over the field in one column
// When: the window grows to the dock's width, and the sheet then closes with Done
// Then: the text goes into the field it was opened for, which the dock now draws in place
#[test]
fn a_sheet_opened_in_one_column_gives_its_text_to_the_dock_after_a_resize() {
    dom::uninstall();
    let dom = dom::fake::FakeDom::installed();
    let ctx = egui::Context::default();
    let mut web = WebShell::default();
    let mut text = String::new();
    frame(&ctx, &mut web, Some(&mut text));
    let opened_for = instance(&ctx);
    ask_edit_for(&ctx, KEY, opened_for, "Link pull request", &text);
    frame(&ctx, &mut web, Some(&mut text));
    assert!(web.sheet.is_open());

    frame_in(&ctx, &mut web, Layout::Dock, Some(&mut text));
    assert_eq!(
        instance(&ctx),
        opened_for,
        "the same field, drawn the other way"
    );
    done(&ctx, &web, opened_for, "https://github.com/a/a/pull/1");
    frame_in(&ctx, &mut web, Layout::Dock, Some(&mut text));
    assert_eq!(text, "https://github.com/a/a/pull/1");
    assert_eq!(dom.value(KEY), "https://github.com/a/a/pull/1");
    drop(dom);
    dom::uninstall();
}

// Given: a sheet open on a screen
// When: the screen changes by a link, and by the back button
// Then: the sheet is dropped each time, and the generation moves on
#[test]
fn leaving_a_screen_by_a_link_or_back_drops_the_sheet() {
    for leave in [
        (|web: &mut WebShell| web.go(Route::Decisions)) as fn(&mut WebShell),
        |web| web.apply_hash("#/inbox"),
    ] {
        let mut web = WebShell::default();
        web.request_edit(KEY, "Link pull request", "x");
        assert!(web.sheet.is_open());
        let before = web.generation;
        leave(&mut web);
        assert!(!web.sheet.is_open());
        assert_eq!(web.generation, before + 1);
        assert_eq!(web.take_edit(), None);
    }
}
