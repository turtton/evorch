//! The Config file text box drawn headless: colours never change the text, completions open
//! and close by the rules of the spec, and accepting one is a plain edit that the save, the
//! discard and the re-read treat like any other.
use crate::core_client::features::execution::tests::{Screen, answer, asked, come_back, screen};
use crate::core_client::features::settings::tests::{
    command_reply, completed, loaded, revision, settings_command, snapshot, snapshot_with,
    type_into_document, view,
};
use crate::core_client::features::settings::{
    STALE_REREAD, STALE_TEXT, SettingsCommand, SettingsFeature,
};
use crate::core_client::features::{FeatureAction, FeatureRequest};
use egui::accesskit::Role;
use egui_kittest::{Harness, kittest::Queryable};
use workbench_protocol::{
    commands::Command,
    errors::ErrorCode,
    events::UiEvent,
    ids::OperationId,
    namespaces::settings::{MAX_DOCUMENT_BYTES, SettingsEvent, SettingsOperationKind},
    operation::OperationState,
};

const START: &str = "version = 3\n";

fn feature<'a>(screen: &'a mut Harness<'static, Screen>) -> &'a mut SettingsFeature {
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature")
}

fn draft(screen: &mut Harness<'static, Screen>) -> String {
    feature(screen)
        .draft
        .as_ref()
        .expect("a draft")
        .text
        .clone()
}

fn shown(screen: &mut Harness<'static, Screen>) -> Option<Vec<String>> {
    feature(screen)
        .editor
        .completion_labels()
        .map(|labels| labels.into_iter().map(str::to_owned).collect())
}

fn parses(screen: &mut Harness<'static, Screen>) -> usize {
    feature(screen).editor.parses()
}

fn press(screen: &mut Harness<'static, Screen>, key: egui::Key) {
    screen.key_press(key);
    screen.run_steps(4);
}

fn press_with(screen: &mut Harness<'static, Screen>, modifiers: egui::Modifiers, key: egui::Key) {
    screen.key_press_modifiers(modifiers, key);
    screen.run_steps(4);
}

fn type_more(screen: &mut Harness<'static, Screen>, text: &str) {
    screen.get_by_role(Role::MultilineTextInput).type_text(text);
    screen.run_steps(4);
}

fn dirty(screen: &mut Harness<'static, Screen>) -> bool {
    feature(screen)
        .draft
        .as_ref()
        .is_some_and(super::super::Draft::dirty)
}

#[test]
fn typing_a_table_prefix_opens_the_list_and_enter_completes_it() {
    let mut screen = loaded('a');
    assert_eq!(draft(&mut screen), START);
    type_into_document(&mut screen, "[diag");
    assert_eq!(shown(&mut screen), Some(vec!["diagnostics".to_owned()]));
    screen.get_by_label("diagnostics");

    press(&mut screen, egui::Key::Enter);
    assert_eq!(draft(&mut screen), "version = 3\n[diagnostics");
    assert_eq!(shown(&mut screen), None);
    assert!(screen.get_by_role(Role::MultilineTextInput).is_focused());
    // The cursor is after the completed word: the next character goes there.
    type_more(&mut screen, "]\n");
    assert_eq!(draft(&mut screen), "version = 3\n[diagnostics]\n");
    assert!(
        asked(&mut screen).is_empty(),
        "completing asks the core for nothing"
    );
}

#[test]
fn a_key_in_a_table_and_a_value_complete_in_place() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "[diagnostics]\npers");
    press(&mut screen, egui::Key::Tab);
    assert_eq!(
        draft(&mut screen),
        "version = 3\n[diagnostics]\npersistence"
    );
    type_more(&mut screen, " = ");
    assert_eq!(
        shown(&mut screen),
        None,
        "an empty word does not open by itself"
    );
    press_with(&mut screen, egui::Modifiers::CTRL, egui::Key::Space);
    assert_eq!(
        shown(&mut screen),
        Some(vec![
            "\"off\"".into(),
            "\"warnings\"".into(),
            "\"all\"".into()
        ])
    );
    press(&mut screen, egui::Key::ArrowDown);
    press(&mut screen, egui::Key::Enter);
    assert_eq!(
        draft(&mut screen),
        "version = 3\n[diagnostics]\npersistence = \"warnings\""
    );
}

#[test]
fn nothing_is_taken_while_no_list_is_shown() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "");
    for _ in 0..3 {
        press(&mut screen, egui::Key::Enter);
    }
    for _ in 0..2 {
        press(&mut screen, egui::Key::Tab);
    }
    assert_eq!(draft(&mut screen), "version = 3\n\n\n\n\t\t");
    assert_eq!(shown(&mut screen), None);
}

#[test]
fn tab_cycles_many_candidates_and_enter_takes_the_chosen_one() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "[diagnostics]\nlog_");
    assert_eq!(
        shown(&mut screen),
        Some(vec!["log_dir".into(), "log_level".into()])
    );
    let before = draft(&mut screen);
    press(&mut screen, egui::Key::Tab);
    assert_eq!(draft(&mut screen), before, "Tab moves the highlight only");
    press_with(&mut screen, egui::Modifiers::SHIFT, egui::Key::Tab);
    press(&mut screen, egui::Key::Tab);
    press(&mut screen, egui::Key::Enter);
    assert_eq!(draft(&mut screen), "version = 3\n[diagnostics]\nlog_level");
}

#[test]
fn enter_breaks_the_line_when_accepting_would_change_nothing() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "[diagnostics]\npersistence");
    assert_eq!(
        shown(&mut screen),
        None,
        "a finished word is not offered unprompted"
    );
    press_with(&mut screen, egui::Modifiers::CTRL, egui::Key::Space);
    assert_eq!(shown(&mut screen), Some(vec!["persistence".into()]));
    press(&mut screen, egui::Key::Enter);
    assert_eq!(
        draft(&mut screen),
        "version = 3\n[diagnostics]\npersistence\n"
    );
    assert_eq!(shown(&mut screen), None);
}

#[test]
fn escape_closes_keeps_the_focus_and_stays_closed_until_typing_or_ctrl_space() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "[diagnostics]\nlog_");
    assert!(shown(&mut screen).is_some());
    press(&mut screen, egui::Key::Escape);
    assert_eq!(shown(&mut screen), None);
    assert!(screen.get_by_role(Role::MultilineTextInput).is_focused());
    screen.run_steps(3);
    assert_eq!(shown(&mut screen), None);
    press(&mut screen, egui::Key::ArrowLeft);
    press(&mut screen, egui::Key::ArrowRight);
    assert_eq!(
        shown(&mut screen),
        None,
        "moving the cursor does not open it"
    );
    type_more(&mut screen, "l");
    assert_eq!(shown(&mut screen), Some(vec!["log_level".into()]));
    press(&mut screen, egui::Key::Escape);
    press_with(&mut screen, egui::Modifiers::CTRL, egui::Key::Space);
    assert_eq!(shown(&mut screen), Some(vec!["log_level".into()]));
    // With no list, Escape is the box's again: it lets go of the focus.
    press(&mut screen, egui::Key::Escape);
    press(&mut screen, egui::Key::Escape);
    assert!(!screen.get_by_role(Role::MultilineTextInput).is_focused());
}

#[test]
fn moving_the_cursor_or_loading_a_document_does_not_open_the_list() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "");
    assert_eq!(shown(&mut screen), None);
    type_more(&mut screen, "[diag");
    press(&mut screen, egui::Key::Home);
    assert_eq!(shown(&mut screen), None, "the cursor left the word");
    press(&mut screen, egui::Key::End);
    assert_eq!(shown(&mut screen), None, "coming back does not reopen it");
}

#[test]
fn clicking_a_candidate_completes_it_and_keeps_the_focus() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "[diagnostics]\nlog_");
    screen.get_by_label("log_level").click();
    screen.run_steps(6);
    assert_eq!(draft(&mut screen), "version = 3\n[diagnostics]\nlog_level");
    assert_eq!(shown(&mut screen), None);
    assert!(screen.get_by_role(Role::MultilineTextInput).is_focused());
}

#[test]
fn opening_and_closing_the_list_does_not_make_the_draft_dirty() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "");
    press_with(&mut screen, egui::Modifiers::CTRL, egui::Key::Space);
    assert!(shown(&mut screen).is_some());
    assert!(!dirty(&mut screen));
    press(&mut screen, egui::Key::Escape);
    assert!(!dirty(&mut screen));
    assert_eq!(draft(&mut screen), START);
}

#[test]
fn composing_or_selecting_shows_and_takes_nothing() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "[diagnostics]\nlog_");
    assert!(shown(&mut screen).is_some());
    press_with(&mut screen, egui::Modifiers::COMMAND, egui::Key::A);
    assert_eq!(shown(&mut screen), None, "a selection closes it");
    press(&mut screen, egui::Key::ArrowRight);

    let mut screen = loaded('a');
    type_into_document(&mut screen, "[diagnostics]\nlog_");
    screen.event(egui::Event::Ime(egui::ImeEvent::Preedit {
        text: "x".into(),
        active_range_chars: None,
    }));
    screen.run_steps(4);
    assert_eq!(shown(&mut screen), None, "no list while composing");
    press(&mut screen, egui::Key::Enter);
    assert!(
        !draft(&mut screen).contains("log_level"),
        "Enter while composing must not accept"
    );
}

#[test]
fn a_save_after_completing_sends_the_whole_text_once_with_its_revision() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "# 名前\n[diag");
    press(&mut screen, egui::Key::Tab);
    let expected = "version = 3\n# 名前\n[diagnostics";
    assert_eq!(draft(&mut screen), expected);
    screen.get_by_label("Save file").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let SettingsCommand::SaveDocument(save) = settings_command(&sent[0]) else {
        panic!("a document save was expected");
    };
    assert_eq!(save.text, expected);
    assert_eq!(save.expected_revision, super::super::tests::revision('a'));
}

/// The reads of the file among `asked`: the tag of each and its operation.
fn rereads(asked: &[FeatureAction]) -> Vec<(u64, OperationId)> {
    asked
        .iter()
        .filter_map(|action| match &action.request {
            FeatureRequest::Command(Command::Settings(SettingsCommand::RefreshSettings(read))) => {
                Some((action.tag, read.operation_id.clone()))
            }
            _ => None,
        })
        .collect()
}

/// The core read the file for `read` and holds the snapshot `saved` with `document`. Returns how
/// many more reads of the file were asked for when it ended.
fn file_read(
    screen: &mut Harness<'static, Screen>,
    (tag, id): (u64, OperationId),
    saved: char,
    document: &str,
) -> usize {
    let refresh = |state| view(&id, SettingsOperationKind::Refresh, state);
    answer(screen, tag, command_reply(refresh(OperationState::Pending)));
    assert!(screen.query_by_label("Working…").is_none());
    screen
        .state_mut()
        .feature
        .event(&completed(refresh(OperationState::Ready)));
    screen
        .state_mut()
        .feature
        .event(&UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged {
            revision: revision(saved),
            applied_revision: Some(revision(saved)),
        }));
    let sent = asked(screen);
    let more = rereads(&sent).len();
    assert_eq!(sent.len(), more + 1, "one read of the snapshot: {sent:?}");
    let snapshot = sent
        .iter()
        .find(|action| matches!(action.request, FeatureRequest::Query(_)))
        .expect("the snapshot is read");
    answer(
        screen,
        snapshot.tag,
        snapshot_with(saved, Some(saved), None, document),
    );
    more
}

// Given: the tab drawn for the first time, and then left and come back to twice while the core
//        reads the file
// Then: the file is read again once for each look, one read at a time, without a word; there is
//       no button for it, and a text that was not edited follows the file
#[test]
fn looking_at_the_tab_has_the_file_read_again_and_an_unedited_text_follows_it() {
    let mut screen = screen(Box::<SettingsFeature>::default(), None);
    let first = asked(&mut screen);
    let read = rereads(&first);
    assert_eq!(read.len(), 1, "the core holds the file as it last read it");
    let tag = first
        .iter()
        .find(|action| matches!(action.request, FeatureRequest::Query(_)))
        .expect("the snapshot is read")
        .tag;
    answer(&mut screen, tag, snapshot('a', 'a'));
    assert!(screen.query_by_label("Re-read file").is_none());
    assert_eq!(draft(&mut screen), START);
    file_read(
        &mut screen,
        read[0].clone(),
        'b',
        "version = 3\n# elsewhere\n",
    );
    assert_eq!(draft(&mut screen), "version = 3\n# elsewhere\n");
    assert!(asked(&mut screen).is_empty());

    come_back(&mut screen);
    let read = rereads(&asked(&mut screen));
    assert_eq!(read.len(), 1);
    screen.state_mut().visible = false;
    screen.run_steps(2);
    screen.state_mut().visible = true;
    screen.run_steps(2);
    assert!(rereads(&asked(&mut screen)).is_empty(), "one at a time");
    let more = file_read(&mut screen, read[0].clone(), 'c', START);
    assert_eq!(more, 1, "the second look");
}

// Given: unsaved edits / When: the file turns out to have changed when the person comes back
// Then: the edits stay, the tab says that they cannot be saved over the new file, and discarding
//       them loads it
#[test]
fn unsaved_edits_are_kept_when_the_file_changed() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "# mine\n");
    let edited = draft(&mut screen);
    come_back(&mut screen);
    let read = rereads(&asked(&mut screen));
    assert_eq!(read.len(), 1);
    let theirs = "version = 3\n# theirs\n";
    file_read(&mut screen, read[0].clone(), 'b', theirs);
    assert_eq!(draft(&mut screen), edited);
    screen.get_by_label(STALE_TEXT);

    screen.get_by_label("Discard changes").click();
    let sent = asked(&mut screen);
    answer(
        &mut screen,
        sent[0].tag,
        snapshot_with('b', Some('b'), None, theirs),
    );
    assert_eq!(draft(&mut screen), theirs);
}

// Given: a save of the text that the core refuses as made against an older file
// Then: the file is read again once without a press, nothing is saved again and the edits stay
#[test]
fn a_stale_save_has_the_file_read_again() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "# mine\n");
    let edited = draft(&mut screen);
    screen.get_by_label("Save file").click();
    let sent = asked(&mut screen);
    let SettingsCommand::SaveDocument(save) = settings_command(&sent[0]).clone() else {
        panic!("a document save was expected");
    };
    screen.state_mut().feature.event(&completed(view(
        &save.operation_id,
        SettingsOperationKind::SaveDocument,
        OperationState::Failed {
            code: ErrorCode::StaleRevision,
        },
    )));
    let sent = asked(&mut screen);
    assert_eq!(rereads(&sent).len(), 1);
    assert!(!sent.iter().any(|action| matches!(
        &action.request,
        FeatureRequest::Command(Command::Settings(SettingsCommand::SaveDocument(_)))
    )));
    screen.get_by_label(STALE_REREAD);
    assert_eq!(draft(&mut screen), edited);
}

#[test]
fn discarding_drops_the_list_and_never_applies_it() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "[diagnostics]\nlog_");
    assert!(shown(&mut screen).is_some());
    screen.get_by_label("Discard changes").click();
    screen.run_steps(4);
    assert_eq!(shown(&mut screen), None);
    let _ = asked(&mut screen);
    assert!(!draft_text_contains(&mut screen, "log_"));
}

fn draft_text_contains(screen: &mut Harness<'static, Screen>, needle: &str) -> bool {
    feature(screen)
        .draft
        .as_ref()
        .is_some_and(|draft| draft.text.contains(needle))
}

#[test]
fn a_text_the_core_would_refuse_is_a_plain_box_that_is_never_parsed() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "");
    let before = parses(&mut screen);
    let long = format!("# {}\n", "x".repeat(MAX_DOCUMENT_BYTES));
    feature(&mut screen).draft.as_mut().unwrap().text = long.clone();
    screen.run_steps(4);
    type_more(&mut screen, "[diag");
    assert_eq!(parses(&mut screen), before, "no parse while over the limit");
    assert_eq!(shown(&mut screen), None);
    let typed = draft(&mut screen);
    assert_eq!(
        typed.len(),
        long.len() + "[diag".len(),
        "the box stays editable"
    );
    assert!(typed.contains("[diag"));
    feature(&mut screen).draft.as_mut().unwrap().text = "[diag".into();
    screen.run_steps(4);
    assert_eq!(
        parses(&mut screen),
        before + 1,
        "back under the limit it is parsed"
    );
}

#[test]
fn an_unchanged_draft_is_parsed_once_and_a_hidden_tab_not_at_all() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "");
    let start = parses(&mut screen);
    screen.run_steps(10);
    assert_eq!(parses(&mut screen), start, "redraws do not parse");
    type_more(&mut screen, "[diag");
    assert_eq!(parses(&mut screen), start + 1, "one parse for one change");
    press(&mut screen, egui::Key::ArrowLeft);
    press(&mut screen, egui::Key::ArrowRight);
    screen.run_steps(5);
    assert_eq!(
        parses(&mut screen),
        start + 1,
        "moving the cursor does not parse"
    );

    screen.state_mut().visible = false;
    feature(&mut screen).draft.as_mut().unwrap().text.push('x');
    screen.run_steps(5);
    assert_eq!(
        parses(&mut screen),
        start + 1,
        "nothing is parsed while hidden"
    );
}

#[test]
fn an_accepted_candidate_can_be_undone_like_any_edit() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "[diag");
    screen.run_steps(8);
    press(&mut screen, egui::Key::Tab);
    assert_eq!(draft(&mut screen), "version = 3\n[diagnostics");
    screen.run_steps(8);
    press_with(&mut screen, egui::Modifiers::COMMAND, egui::Key::Z);
    let undone = draft(&mut screen);
    assert_ne!(
        undone, "version = 3\n[diagnostics",
        "undo reverts the completion"
    );
    assert!(undone.starts_with("version = 3\n"), "{undone:?}");
    assert!(screen.get_by_role(Role::MultilineTextInput).is_focused());
}

#[test]
fn a_selection_closes_the_list_even_with_the_pointer_on_it_and_enter_is_not_taken() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "[diagnostics]\nlog_");
    assert!(shown(&mut screen).is_some());
    screen.get_by_label("log_dir").hover();
    screen.run_steps(2);
    assert!(shown(&mut screen).is_some(), "hovering alone keeps it");
    press_with(&mut screen, egui::Modifiers::COMMAND, egui::Key::A);
    assert_eq!(shown(&mut screen), None);
    assert!(screen.query_by_label("log_dir").is_none());
    press(&mut screen, egui::Key::Enter);
    assert_eq!(draft(&mut screen), "\n", "Enter replaces the selection");
    assert!(!draft_text_contains(&mut screen, "log_dir"));
}

#[test]
fn a_paste_over_the_limit_closes_the_list_without_parsing_the_whole_text() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "");
    let filler =
        "# xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n";
    // The cursor stays where it was (the start of the second line), under all the filler.
    let near = format!(
        "version = 3\n\n{}",
        filler.repeat((MAX_DOCUMENT_BYTES - 300) / filler.len())
    );
    feature(&mut screen).draft.as_mut().unwrap().text = near;
    screen.run_steps(2);
    type_more(&mut screen, "[diag");
    assert!(shown(&mut screen).is_some(), "under the limit it completes");
    let before = parses(&mut screen);
    screen.event(egui::Event::Paste("y".repeat(400)));
    screen.run_steps(4);
    assert!(draft(&mut screen).len() > MAX_DOCUMENT_BYTES);
    assert_eq!(shown(&mut screen), None);
    assert_eq!(
        parses(&mut screen),
        before,
        "the frame that crosses the limit parses nothing"
    );
}

// Given: a short document in a tall tab, drawn as the dock does
// When: it is drawn, then the tab is resized again and again
// Then: the text box takes the height the tab has left above the hints and the hints stay in
//       view; no frame of the resizing shrinks it to the least height of a list
#[test]
fn a_short_document_fills_the_tab_and_keeps_its_height_while_it_is_resized() {
    let mut screen = loaded('a');
    screen.state_mut().in_pane = true;
    screen.run_steps(6);
    crate::core_client::features::execution::tests::capture(&mut screen, "config-file");
    let editor = screen.get_by_role(Role::MultilineTextInput).rect();
    let hint = screen
        .get_by_label_contains("Providers, Routing and Agent Roles")
        .rect();
    assert!(editor.height() > 600.0 * 0.5, "the text box is {editor:?}");
    assert!(
        hint.bottom() <= 600.0 && hint.top() >= editor.bottom() - 1.0,
        "the hints follow the text box in view: {editor:?} {hint:?}"
    );
    for width in [700.0, 500.0, 300.0, 240.0, 500.0, 800.0] {
        screen.set_size(egui::vec2(width, 600.0));
        screen.step();
        let editor = screen.get_by_role(Role::MultilineTextInput).rect();
        assert!(
            editor.height() > 600.0 * 0.4,
            "the text box fell to {} at {width} wide",
            editor.height()
        );
    }
}
