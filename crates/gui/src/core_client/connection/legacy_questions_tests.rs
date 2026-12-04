//! The unreadable pending questions of the old format are read to the last page: a conversation
//! past any bound is still listed, and a page that fails leaves no list that looks complete.
use super::collect_legacy_questions;
use crate::core_client::cache::LegacyQuestions;
use workbench_protocol::{
    ids::{PageCursor, ThreadId},
    views::{LegacyPendingQuestionsEntry, Page},
    wire::Revision,
};

const PAGE: usize = 10;

fn entry(n: usize) -> LegacyPendingQuestionsEntry {
    LegacyPendingQuestionsEntry {
        thread: Some(ThreadId::new(format!("thread-{n}")).unwrap()),
        lane: false,
        count: 1,
    }
}

/// The page that starts after `cursor` in a listing of `total` conversations.
fn page(cursor: Option<PageCursor>, total: usize) -> Page<LegacyPendingQuestionsEntry> {
    let start = cursor.map_or(0, |c| c.as_str().parse::<usize>().unwrap());
    let end = (start + PAGE).min(total);
    Page {
        items: (start + 1..=end).map(entry).collect(),
        next_cursor: (end < total).then(|| PageCursor::new(end.to_string()).unwrap()),
        snapshot_revision: Revision(1),
    }
}

// Given: 70 conversations with old pending questions, served ten to a page
// When: the client reads them
// Then: all 70 are kept, the 70th included, and seven pages were read
#[tokio::test]
async fn every_page_is_read_so_the_seventieth_conversation_is_listed() {
    let mut reads = 0;
    let read = collect_legacy_questions(|cursor| {
        reads += 1;
        let page = page(cursor, 70);
        async move { Ok(page) }
    })
    .await;
    assert_eq!(reads, 7);
    let LegacyQuestions::Loaded(entries) = read else {
        panic!("{read:?}");
    };
    assert_eq!(entries.len(), 70);
    assert_eq!(entries[69].thread.as_ref().unwrap().as_str(), "thread-70");
}

// Given: the fourth page of the listing cannot be read
// When: the client reads them
// Then: the read is Failed, not a Loaded list of the first 30
#[tokio::test]
async fn a_page_that_fails_fails_the_whole_read() {
    let mut reads = 0;
    let read = collect_legacy_questions(|cursor| {
        reads += 1;
        let result = if reads == 4 {
            Err("connection lost".to_owned())
        } else {
            Ok(page(cursor, 70))
        };
        async move { result }
    })
    .await;
    assert_eq!(reads, 4);
    assert_eq!(read, LegacyQuestions::Failed("connection lost".into()));
}
