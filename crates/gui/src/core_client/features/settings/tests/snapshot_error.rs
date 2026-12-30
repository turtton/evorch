//! A failed read of the settings snapshot: what it shows and when it is read again.
use super::*;
use crate::core_client::features::FeatureRequest;

const WHY: &str = "the core cannot answer this query";
const RETRY: &str = "Retry reading settings";

fn refused() -> FeatureReply {
    FeatureReply::Query(Err(FeatureError::new(WHY)))
}

/// The tags of the snapshot reads asked for since the last call, after several more frames.
fn reads(screen: &mut Harness<'static, Screen>) -> Vec<u64> {
    screen.run_steps(10);
    asked(screen)
        .into_iter()
        .filter(|action| {
            matches!(
                action.request,
                FeatureRequest::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {}))
            )
        })
        .map(|action| action.tag)
        .collect()
}

fn changed_elsewhere(screen: &mut Harness<'static, Screen>) {
    screen
        .state_mut()
        .feature
        .event(&UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged {
            revision: revision('b'),
            applied_revision: Some(revision('b')),
        }));
}

// Given: the Config file tab whose read of the snapshot fails, twice
// Then: the error is shown instead of the loading line and nothing is asked on the following
//       frames; each Retry asks once, and the answered one loads the tab
#[test]
fn a_failed_first_read_is_shown_and_read_again_only_on_retry() {
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    let first = reads(&mut screen);
    assert_eq!(first.len(), 1);
    answer(&mut screen, first[0], refused());
    screen.get_by_label(WHY);
    assert!(screen.query_by_label("Loading settings…").is_none());
    assert!(reads(&mut screen).is_empty());

    screen.get_by_label(RETRY).click();
    let second = reads(&mut screen);
    assert_eq!(second.len(), 1);
    answer(&mut screen, second[0], refused());
    assert!(reads(&mut screen).is_empty());

    screen.get_by_label(RETRY).click();
    let third = reads(&mut screen);
    assert_eq!(third.len(), 1);
    answer(&mut screen, third[0], snapshot('a', 'a'));
    assert!(screen.query_by_label(WHY).is_none());
    assert!(screen.query_by_label(RETRY).is_none());
    screen.get_by_role(Role::MultilineTextInput);
    assert!(reads(&mut screen).is_empty());
}

// Given: Model Settings over a held snapshot, whose read after a change elsewhere fails
// Then: the modal shows the error and nothing is asked on the following frames; the next change
//       asks once, and its answer takes the error away
#[test]
fn a_failed_reread_is_shown_in_the_modal_until_the_next_change_is_read() {
    let mut screen = loaded('a');
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature")
        .open_modal(SettingsTab::Providers);
    assert!(reads(&mut screen).is_empty());

    changed_elsewhere(&mut screen);
    let failed = reads(&mut screen);
    assert_eq!(failed.len(), 1);
    answer(&mut screen, failed[0], refused());
    screen.get_by_label(WHY);
    screen.get_by_label(RETRY);
    assert!(reads(&mut screen).is_empty());

    changed_elsewhere(&mut screen);
    let next = reads(&mut screen);
    assert_eq!(next.len(), 1);
    answer(&mut screen, next[0], snapshot('b', 'b'));
    assert!(screen.query_by_label(WHY).is_none());
    assert!(screen.query_by_label(RETRY).is_none());
}
