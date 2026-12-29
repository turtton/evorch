//! Selectors and drafts of the question groups.

use workbench_protocol::ids::QuestionGroupId;

use super::QuestionsState;

// Given: two groups whose context was asked for
// When: the read of one could not be queued
// Then: only that group is to be asked again
#[test]
fn an_unsent_context_read_is_forgotten_for_its_group_only() {
    let mut state = QuestionsState::default();
    for group in ["qgroup-a", "qgroup-b"] {
        state.requested.insert(group.to_owned(), (1, 0));
    }
    let [a, b] = ["qgroup-a", "qgroup-b"].map(|group| QuestionGroupId::new(group).unwrap());
    state.context_not_sent(&a);
    assert!(!state.context_requested(&a));
    assert!(state.context_requested(&b));
}
