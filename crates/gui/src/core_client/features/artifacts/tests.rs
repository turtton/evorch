//! The artifact feature against the shared actor's contract, without a core:
//! a rig renders the feature the way the connection does, answers its queries
//! and plays the data plane (claim, publish, cancel, notices) through the real
//! `DataInbox`, so what is checked is the feature's behaviour, not a copy of it.
//! Nothing waits on a clock: replies and data are delivered by the test, and a
//! decode is waited for on its own thread.
use super::*;
use crate::core_client::CoreClientScreen;
use crate::core_client::card_snapshots::CardView;
use crate::core_client::{
    cache::Cache,
    features::{
        FeatureFrame, FeatureRequest, FeatureView, Selection,
        data::{Blob, DataInbox, DataKey, DataRequest},
        execution::tests::tool_committed,
    },
};
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use std::{collections::HashMap, io::Cursor};
use workbench_protocol::{
    errors::{ErrorCode, RetryAdvice},
    namespaces::browser::data::BlobSource,
};

fn project(name: &str) -> ProjectId {
    ProjectId::new(name).unwrap()
}

fn thread(name: &str) -> ThreadId {
    ThreadId::new(name).unwrap()
}

fn reference(thread_name: &str, n: u8) -> ArtifactRef {
    ArtifactRef {
        project: project("p"),
        thread: thread(thread_name),
        artifact_id: format!("artifact-{}", format!("{n:02x}").repeat(16)),
        digest: format!("{n:02x}").repeat(32),
    }
}

fn digest(n: u8) -> [u8; 32] {
    [n; 32]
}

fn meta(reference: &ArtifactRef, title: &str, media: &str, len: u64) -> ArtifactMetadata {
    ArtifactMetadata {
        reference: reference.clone(),
        title: title.to_owned(),
        media_type: media.to_owned(),
        byte_len: len,
    }
}

fn ok(reply: ArtifactsReply) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Artifacts(reply)))
}

fn err(error: FeatureError) -> FeatureReply {
    FeatureReply::Query(Err(error))
}

fn list(artifacts: Vec<ArtifactMetadata>, next: Option<&str>) -> FeatureReply {
    ok(ArtifactsReply::List {
        artifacts,
        next: next.map(str::to_owned),
    })
}

fn content(reference: &ArtifactRef, offset: u64, text: &str, eof: bool) -> FeatureReply {
    ok(ArtifactsReply::Content {
        artifact: reference.clone(),
        offset,
        text: text.to_owned(),
        eof,
    })
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    ::image::RgbaImage::new(width, height)
        .write_to(&mut Cursor::new(&mut bytes), ::image::ImageFormat::Png)
        .unwrap();
    bytes
}

/// What one frame sent to the actor.
#[derive(Default, Debug)]
struct Sent {
    queries: Vec<(u64, ArtifactsQuery)>,
    started: Vec<(u64, DataSource)>,
    cancelled: Vec<u64>,
    previews: Vec<ArtifactRef>,
    images: Vec<crate::core_client::transcript::artifacts::OpenArtifact>,
}

struct Rig {
    feature: ArtifactsFeature,
    selection: Selection,
    cache: Cache,
    inbox: DataInbox,
    frame: FeatureFrame,
    keys: HashMap<u64, DataKey>,
    /// Drawn as the dock does, in a pane that fills its tab.
    in_pane: bool,
    /// The cut on screen is being replaced.
    reads_held: bool,
    /// The feature is available (connected, with its capabilities).
    available: bool,
}

impl Rig {
    fn new(thread_name: &str) -> Self {
        Self {
            feature: ArtifactsFeature::default(),
            selection: Selection {
                project: Some(project("p")),
                thread: Some(thread(thread_name)),
            },
            cache: Cache::default(),
            inbox: DataInbox::default(),
            frame: FeatureFrame::default(),
            keys: HashMap::new(),
            in_pane: false,
            reads_held: false,
            available: true,
        }
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        let mut ctx = FeatureContext {
            feature: FeatureId::Artifacts,
            view: FeatureView {
                reads_held: self.reads_held,
                connected: true,
                capabilities: &[],
                cache: &self.cache,
                selection: &self.selection,
            },
            frame: &mut self.frame,
            data: &mut self.inbox,
        };
        if self.in_pane {
            super::super::layout::in_pane(ui, None, |ui| self.feature.render(ui, &mut ctx));
        } else {
            self.feature.render(ui, &mut ctx);
        }
    }

    fn maintain(&mut self) {
        self.maintain_as(false);
    }

    /// A maintenance pass of a panel that is drawn (`visible`) or not.
    fn maintain_as(&mut self, visible: bool) {
        let mut ctx = FeatureContext {
            feature: FeatureId::Artifacts,
            view: FeatureView {
                reads_held: self.reads_held,
                connected: true,
                capabilities: &[],
                cache: &self.cache,
                selection: &self.selection,
            },
            frame: &mut self.frame,
            data: &mut self.inbox,
        };
        let visibility = Visibility {
            available: self.available,
            expanded: visible,
            minimized: false,
        };
        self.feature.maintain(&mut ctx, visibility);
    }

    /// The connection's side of what the feature queued.
    fn settle(&mut self) -> Sent {
        let mut sent = Sent::default();
        for action in self.frame.actions.drain(..) {
            let FeatureRequest::Query(Query::Artifacts(query)) = action.request else {
                panic!("the artifact feature only asks artifact queries");
            };
            sent.queries.push((action.tag, query));
        }
        for action in self.frame.data.drain(..) {
            match &action.request {
                DataRequest::Start(source) => {
                    let key = self.inbox.claim(&action, source.clone()).expect("claim");
                    self.keys.insert(action.tag, key);
                    sent.started.push((action.tag, source.clone()));
                }
                DataRequest::Cancel => {
                    self.keys.remove(&action.tag);
                    if self.inbox.remove(FeatureId::Artifacts, action.tag) {
                        sent.cancelled.push(action.tag);
                        // The connection says so too; the feature ignores it by tag.
                        self.feature.data(action.tag, DataNotice::Cancelled);
                    }
                }
            }
        }
        sent.previews = std::mem::take(&mut self.frame.previews);
        sent.images = std::mem::take(&mut self.frame.images);
        sent
    }

    fn publish_blob(&mut self, tag: u64, digest: [u8; 32], total: u64, bytes: Vec<u8>) {
        let start = BlobStart {
            core_epoch: 1,
            transfer_id: 1,
            source: BlobSource::Artifact,
            media_type: MediaType::Png,
            total_bytes: total,
            digest,
        };
        assert!(
            self.inbox
                .publish(self.keys[&tag], DataPayload::Blob(Blob { start, bytes }))
        );
        self.feature.data(tag, DataNotice::Ready);
    }

    fn finish_decode(&mut self, egui_ctx: &egui::Context) {
        let job = self.feature.job.take().expect("a decode is running");
        let serial = job.serial;
        let result = job.wait();
        self.feature.decoded(egui_ctx, serial, result);
    }

    fn body(&self) -> &Body {
        &self
            .feature
            .open
            .as_ref()
            .expect("an artifact is open")
            .body
    }

    fn text(&self) -> &TextBody {
        match self.body() {
            Body::Text(view) => &view.body,
            _ => panic!("not a text body"),
        }
    }
}

fn harness(rig: Rig) -> Harness<'static, Rig> {
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(900.0, 900.0))
        .build_ui_state(|ui, rig: &mut Rig| rig.show(ui), rig)
}

/// Render a few frames and hand what they sent to the connection.
fn frames(harness: &mut Harness<'static, Rig>) -> Sent {
    harness.run_steps(3);
    harness.state_mut().settle()
}

fn only_query(sent: &Sent) -> (u64, &ArtifactsQuery) {
    assert_eq!(sent.queries.len(), 1, "{sent:?}");
    (sent.queries[0].0, &sent.queries[0].1)
}

/// Click the list row titled `title` (the opened artifact repeats the title as a label).
fn click_row(harness: &mut Harness<'static, Rig>, title: &str) {
    harness.run_steps(2);
    harness
        .get_all_by_label_contains(title)
        .find(|node| node.accesskit_node().role() != egui::accesskit::Role::Label)
        .expect("a row")
        .click();
}

/// Open the row titled `title` and answer `Get` with `metadata`; returns what the next frames sent.
fn open_row(harness: &mut Harness<'static, Rig>, title: &str, metadata: &ArtifactMetadata) -> Sent {
    click_row(harness, title);
    let sent = frames(harness);
    let (tag, query) = only_query(&sent);
    assert!(matches!(query, ArtifactsQuery::Get { artifact } if *artifact == metadata.reference));
    harness
        .state_mut()
        .feature
        .reply(tag, ok(ArtifactsReply::Metadata(metadata.clone())));
    frames(harness)
}

#[test]
fn the_feature_needs_queries_and_commands() {
    assert_eq!(
        ArtifactsFeature::default().availability(),
        Availability::Implemented {
            required: &[Capability::Queries, Capability::Commands]
        }
    );
}

#[test]
fn the_selected_thread_is_listed_opened_and_read_in_utf8_chunks() {
    let note = reference("t1", 1);
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, query) = only_query(&sent);
    assert_eq!(
        *query,
        ArtifactsQuery::List {
            project: project("p"),
            thread: thread("t1"),
            after: None,
            limit: LIST_PAGE
        }
    );
    // Asking again while nothing changed sends nothing.
    assert!(frames(&mut harness).queries.is_empty());
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&note, "memo.txt", "text/plain", 20)], None),
    );
    let sent = open_row(
        &mut harness,
        "memo.txt",
        &meta(&note, "memo.txt", "text/plain", 20),
    );
    let (tag, query) = only_query(&sent);
    assert_eq!(
        *query,
        ArtifactsQuery::ReadContent {
            artifact: note.clone(),
            offset: 0,
            max_bytes: text::CHUNK_BYTES
        }
    );
    // The core cut the chunk before an incomplete character: the next read
    // starts at the bytes held (6), not at the size asked for.
    harness
        .state_mut()
        .feature
        .reply(tag, content(&note, 0, "あい", false));
    let sent = frames(&mut harness);
    let (tag, query) = only_query(&sent);
    assert!(
        matches!(query, ArtifactsQuery::ReadContent { offset: 6, .. }),
        "{query:?}"
    );
    harness
        .state_mut()
        .feature
        .reply(tag, content(&note, 6, "う\n二行目", true));
    assert!(frames(&mut harness).queries.is_empty());
    let body = harness.state().text();
    assert_eq!((body.len(), body.line_count()), (6 + 3 + 1 + 9, 2));
}

#[test]
fn showing_the_list_again_reads_it_once_from_the_first_page_and_keeps_the_open_text() {
    let note = reference("t1", 1);
    let mut rig = Rig::new("t1");
    rig.maintain_as(true);
    let mut harness = harness(rig);
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&note, "memo.txt", "text/plain", 2)], None),
    );
    let sent = open_row(
        &mut harness,
        "memo.txt",
        &meta(&note, "memo.txt", "text/plain", 2),
    );
    let (tag, _) = only_query(&sent);
    harness
        .state_mut()
        .feature
        .reply(tag, content(&note, 0, "ok", true));
    assert!(frames(&mut harness).queries.is_empty());
    // Staying shown, for as many passes as it takes, asks for nothing.
    for _ in 0..3 {
        harness.state_mut().maintain_as(true);
        assert!(frames(&mut harness).queries.is_empty());
    }

    harness.state_mut().maintain_as(false);
    assert!(
        frames(&mut harness).queries.is_empty(),
        "nothing while hidden"
    );
    harness.state_mut().maintain_as(true);
    let sent = frames(&mut harness);
    let (_, query) = only_query(&sent);
    assert_eq!(
        *query,
        ArtifactsQuery::List {
            project: project("p"),
            thread: thread("t1"),
            after: None,
            limit: LIST_PAGE
        },
        "the first page, not the old cursor"
    );
    assert!(
        sent.started.is_empty(),
        "the opened content is not fetched again"
    );
    assert_eq!(harness.state().text().len(), 2);
    assert!(frames(&mut harness).queries.is_empty());

    // That read is still out: hiding and showing the list does not ask a second time.
    harness.state_mut().maintain_as(false);
    harness.state_mut().maintain_as(true);
    assert!(frames(&mut harness).queries.is_empty());
}

#[test]
fn a_failed_list_is_read_again_when_shown_again_and_has_a_retry_while_it_fails() {
    let mut rig = Rig::new("t1");
    rig.maintain_as(true);
    let mut harness = harness(rig);
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness
        .state_mut()
        .feature
        .reply(tag, err(FeatureError::new("the core is busy")));
    frames(&mut harness);
    harness.get_by_label("Retry loading artifacts").click();
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness
        .state_mut()
        .feature
        .reply(tag, err(FeatureError::new("still busy")));
    harness.state_mut().maintain_as(false);
    harness.state_mut().maintain_as(true);
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness
        .state_mut()
        .feature
        .reply(tag, list(vec![memo("t1", 1)], None));
    assert!(frames(&mut harness).queries.is_empty());
    assert!(harness.query_by_label("Retry loading artifacts").is_none());
}

/// The `n`th artifact of the thread, titled by its number.
fn memo(thread_name: &str, n: u8) -> ArtifactMetadata {
    meta(
        &reference(thread_name, n),
        &format!("memo-{n}.txt"),
        "text/plain",
        2,
    )
}

fn rows_shown(harness: &Harness<'static, Rig>) -> usize {
    harness.query_all_by_label_contains("memo-").count()
}

// Given: a thread's artifacts on screen
// When: a run of the thread stores artifacts, two of them while the list is being read, and
//       another thread's run does too
// Then: the list is read again by itself, one read at a time and once more for what came
//       meanwhile; the rows stay until the answer replaces them, and there is no Reload
#[test]
fn a_stored_artifact_has_the_list_read_again_in_place() {
    let stored = |harness: &mut Harness<'static, Rig>, thread: &str, tool: &str| {
        harness
            .state_mut()
            .feature
            .event(&tool_committed(thread, tool));
    };
    let mut harness = harness(Rig::new("t1"));
    let (tag, _) = {
        let sent = frames(&mut harness);
        (only_query(&sent).0, ())
    };
    harness
        .state_mut()
        .feature
        .reply(tag, list(vec![memo("t1", 1)], None));
    assert!(frames(&mut harness).queries.is_empty());
    assert!(harness.query_by_label_contains("Reload").is_none());

    stored(&mut harness, "t2", STORES_ARTIFACTS);
    stored(&mut harness, "t1", "shell");
    assert!(frames(&mut harness).queries.is_empty());
    stored(&mut harness, "t1", STORES_ARTIFACTS);
    let sent = frames(&mut harness);
    let (tag, query) = only_query(&sent);
    assert!(matches!(query, ArtifactsQuery::List { after: None, .. }));
    assert_eq!(rows_shown(&harness), 1, "the row stays");

    stored(&mut harness, "t1", STORES_ARTIFACTS);
    stored(&mut harness, "t1", STORES_ARTIFACTS);
    assert!(frames(&mut harness).queries.is_empty(), "one at a time");
    let two = vec![memo("t1", 1), memo("t1", 2)];
    harness.state_mut().feature.reply(tag, list(two, None));
    let sent = frames(&mut harness);
    only_query(&sent);
    assert_eq!(rows_shown(&harness), 2);
}

// Given: two pages of artifacts on screen
// When: another one is stored, and the first page is read again
// Then: the second is asked for before the rows are replaced: none of those held is lost for a
//       moment, and a read that fails leaves them
#[test]
fn a_list_read_again_goes_as_far_as_the_rows_that_were_held() {
    let mut harness = harness(Rig::new("t1"));
    for (row, next) in [(1, Some("cursor-1")), (2, None)] {
        let sent = frames(&mut harness);
        let (tag, _) = only_query(&sent);
        harness
            .state_mut()
            .feature
            .reply(tag, list(vec![memo("t1", row)], next));
    }
    assert!(frames(&mut harness).queries.is_empty());
    assert_eq!(rows_shown(&harness), 2);

    let store = tool_committed("t1", STORES_ARTIFACTS);
    harness.state_mut().feature.event(&store);
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness
        .state_mut()
        .feature
        .reply(tag, list(vec![memo("t1", 3)], Some("cursor-2")));
    let sent = frames(&mut harness);
    let (tag, query) = only_query(&sent);
    assert!(
        matches!(query, ArtifactsQuery::List { after: Some(after), .. } if after == "cursor-2")
    );
    assert_eq!(rows_shown(&harness), 2);
    assert!(harness.query_by_label_contains("memo-3").is_none());
    harness
        .state_mut()
        .feature
        .reply(tag, err(FeatureError::new("busy")));
    assert!(frames(&mut harness).queries.is_empty());
    assert_eq!(rows_shown(&harness), 2, "the rows held are still there");

    harness.get_by_label("Retry loading artifacts").click();
    let sent = frames(&mut harness);
    let (tag, query) = only_query(&sent);
    assert!(matches!(query, ArtifactsQuery::List { after: None, .. }));
    let all = vec![memo("t1", 1), memo("t1", 2), memo("t1", 3)];
    harness.state_mut().feature.reply(tag, list(all, None));
    assert!(frames(&mut harness).queries.is_empty());
    assert_eq!(rows_shown(&harness), 3);
}

#[test]
fn the_next_page_continues_from_the_cursor_and_stops_where_the_core_does() {
    let thread_name = "t1";
    let mut harness = harness(Rig::new(thread_name));
    let (tag, _) = {
        let sent = frames(&mut harness);
        (sent.queries[0].0, ())
    };
    let first: Vec<_> = (1..=2)
        .map(|n| {
            meta(
                &reference(thread_name, n),
                &format!("one-{n}"),
                "text/plain",
                1,
            )
        })
        .collect();
    harness
        .state_mut()
        .feature
        .reply(tag, list(first, Some("cursor-1")));
    harness.run_steps(2);
    // Every row is shown and the end is in view: the next page is asked for by itself.
    let sent = frames(&mut harness);
    let (tag, query) = only_query(&sent);
    assert!(
        matches!(query, ArtifactsQuery::List { after: Some(after), .. } if after == "cursor-1"),
        "{query:?}"
    );
    // Row 2 again (a page overlap) is not shown twice; the last page names no cursor.
    let second = vec![
        meta(&reference(thread_name, 2), "one-2", "text/plain", 1),
        meta(&reference(thread_name, 3), "one-3", "text/plain", 1),
    ];
    harness.state_mut().feature.reply(tag, list(second, None));
    harness.run_steps(2);
    assert_eq!(harness.state().feature.items.len(), 3);
    assert!(harness.query_by_label("End of list").is_some());
}

#[test]
fn a_cursor_that_does_not_move_on_ends_the_paging() {
    let mut rig = Rig::new("t1");
    rig.feature.scope = Some((project("p"), thread("t1")));
    rig.feature.list_after = Some("same".to_owned());
    rig.feature.list_tag = Some(9);
    rig.feature.reply(9, list(vec![], Some("same")));
    assert_eq!(rig.feature.next, None);
}

#[test]
fn text_is_cut_on_character_boundaries_and_gaps_are_refused() {
    let mut body = TextBody::default();
    assert_eq!(body.append(0, "あ", false), Ok(()));
    // 1 is inside the first character, and the chunk after it does not start at 3.
    assert_eq!(body.append(1, "い", false), Err(text::AppendError::Gap));
    assert_eq!(
        body.append(3, "", false),
        Err(text::AppendError::NoProgress)
    );
    assert_eq!(body.append(3, "い", false), Ok(()));
    assert!(body.wants_more() && !body.capped());
    // A long line is shortened by characters: never inside a multi-byte one.
    let mut long = TextBody::default();
    long.append(0, &"あ".repeat(text::MAX_LINE_CHARS + 5), true)
        .unwrap();
    let (line, cut) = long.line(0);
    assert!(cut);
    assert_eq!(line.chars().count(), text::MAX_LINE_CHARS);
    // The viewer's limit stops the read, one chunk may overshoot it.
    let mut big = TextBody::default();
    let chunk = "x".repeat(text::CHUNK_BYTES as usize);
    let mut offset = 0;
    while big.wants_more() {
        big.append(offset as u64, &chunk, false).unwrap();
        offset += chunk.len();
    }
    assert!(big.capped());
    assert!(big.len() < text::MAX_TEXT_BYTES + text::CHUNK_BYTES as usize);
}

#[test]
fn replies_of_another_thread_are_dropped() {
    let note = reference("t1", 1);
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (stale_list, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        stale_list,
        list(vec![meta(&note, "memo.txt", "text/plain", 20)], None),
    );
    let sent = open_row(
        &mut harness,
        "memo.txt",
        &meta(&note, "memo.txt", "text/plain", 20),
    );
    let (stale_read, _) = only_query(&sent);
    // The view moves to another thread while the read is in flight.
    harness.state_mut().selection.thread = Some(thread("t2"));
    let sent = frames(&mut harness);
    let (fresh_list, query) = only_query(&sent);
    assert!(matches!(query, ArtifactsQuery::List { thread: t, .. } if *t == thread("t2")));
    assert!(harness.state().feature.open.is_none());
    let rig = harness.state_mut();
    // Every answer of the first thread arrives late: list, get and read.
    rig.feature
        .reply(stale_read, content(&note, 0, "secret", true));
    rig.feature.reply(
        stale_list,
        list(vec![meta(&note, "memo.txt", "text/plain", 20)], None),
    );
    rig.feature.reply(
        stale_list + 1,
        ok(ArtifactsReply::Metadata(meta(
            &note,
            "memo.txt",
            "text/plain",
            20,
        ))),
    );
    assert!(rig.feature.items.is_empty() && rig.feature.open.is_none());
    // A row that names another thread is not shown in this one either.
    let foreign = reference("t1", 7);
    rig.feature.reply(
        fresh_list,
        list(vec![meta(&foreign, "foreign", "text/plain", 1)], None),
    );
    assert!(rig.feature.items.is_empty());
}

#[test]
fn a_late_data_notice_or_payload_of_the_old_selection_shows_nothing() {
    let picture = reference("t1", 1);
    let bytes = png(4, 3);
    let len = bytes.len() as u64;
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&picture, "shot.png", "image/png", len)], None),
    );
    let sent = open_row(
        &mut harness,
        "shot.png",
        &meta(&picture, "shot.png", "image/png", len),
    );
    assert!(sent.queries.is_empty());
    let [(data_tag, DataSource::Artifact(asked))] = sent.started.as_slice() else {
        panic!("one artifact transfer is started: {sent:?}");
    };
    assert_eq!(*asked, picture);
    let data_tag = *data_tag;
    harness
        .state_mut()
        .feature
        .data(data_tag, DataNotice::Started);
    let old_key = harness.state().keys[&data_tag];
    harness.state_mut().selection.thread = Some(thread("t2"));
    let sent = frames(&mut harness);
    // The transfer of the old selection is cancelled and its slot is gone.
    assert_eq!(sent.cancelled, [data_tag]);
    let rig = harness.state_mut();
    assert!(!rig.inbox.publish(
        old_key,
        DataPayload::Blob(Blob {
            start: BlobStart {
                core_epoch: 1,
                transfer_id: 1,
                source: BlobSource::Artifact,
                media_type: MediaType::Png,
                total_bytes: len,
                digest: digest(1),
            },
            bytes,
        })
    ));
    rig.feature.data(data_tag, DataNotice::Ready);
    rig.feature.data(data_tag, DataNotice::Completed);
    assert!(rig.feature.open.is_none() && rig.feature.job.is_none());
}

#[test]
fn an_image_is_fetched_by_reference_decoded_and_its_slot_ends_with_the_selection() {
    let picture = reference("t1", 1);
    let bytes = png(4, 3);
    let len = bytes.len() as u64;
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&picture, "shot.png", "image/png", len)], None),
    );
    let sent = open_row(
        &mut harness,
        "shot.png",
        &meta(&picture, "shot.png", "image/png", len),
    );
    let data_tag = sent.started[0].0;
    harness
        .state_mut()
        .publish_blob(data_tag, digest(1), len, bytes);
    // One frame takes the bytes and starts the decode; it cannot be polled before the next.
    harness.step();
    assert!(matches!(
        harness.state().body(),
        Body::Image(ImageView::Decoding)
    ));
    let egui_ctx = harness.ctx.clone();
    harness.state_mut().finish_decode(&egui_ctx);
    assert!(matches!(
        harness.state().body(),
        Body::Image(ImageView::Shown { size: [4, 3], .. })
    ));
    // The finished image keeps its slot, so a disconnect reaches it.
    assert_eq!(harness.state().inbox.usage().0, 1);
    harness
        .state_mut()
        .feature
        .data(data_tag, DataNotice::Completed);
    assert!(matches!(
        harness.state().body(),
        Body::Image(ImageView::Shown { .. })
    ));
    // Another thread: the texture is dropped and the slot released.
    harness.state_mut().selection.thread = Some(thread("t2"));
    let sent = frames(&mut harness);
    assert_eq!(sent.cancelled, [data_tag]);
    assert_eq!(harness.state().inbox.usage().0, 0);
    assert!(harness.state().feature.open.is_none());
}

#[test]
fn a_disconnect_drops_the_decoded_image_and_a_resync_drops_the_text() {
    let picture = reference("t1", 1);
    let bytes = png(4, 3);
    let len = bytes.len() as u64;
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&picture, "shot.png", "image/png", len)], None),
    );
    let sent = open_row(
        &mut harness,
        "shot.png",
        &meta(&picture, "shot.png", "image/png", len),
    );
    let data_tag = sent.started[0].0;
    harness
        .state_mut()
        .publish_blob(data_tag, digest(1), len, bytes);
    // One frame takes the bytes and starts the decode; it cannot be polled before the next.
    harness.step();
    let egui_ctx = harness.ctx.clone();
    harness.state_mut().finish_decode(&egui_ctx);
    // The connection ends: every slot, a completed one too, is told `Cancelled`.
    harness
        .state_mut()
        .feature
        .data(data_tag, DataNotice::Cancelled);
    assert!(matches!(
        harness.state().body(),
        Body::Failed(Problem::Disconnected)
    ));

    // A text read cut by a new snapshot: what was read is gone and the late chunk is dropped.
    let note = reference("t1", 2);
    let mut rig = Rig::new("t1");
    rig.feature.scope = Some((project("p"), thread("t1")));
    rig.feature.serial = 1;
    rig.feature.open = Some(Open {
        serial: 1,
        reference: note.clone(),
        title: "memo".to_owned(),
        meta: Some(meta(&note, "memo", "text/plain", 99)),
        meta_tag: None,
        data_tag: None,
        body: Body::Text(TextView {
            body: TextBody::default(),
            read_tag: Some(5),
            problem: None,
        }),
    });
    rig.feature.reply(5, content(&note, 0, "half", false));
    assert_eq!(rig.text().len(), 4);
    rig.feature.reset();
    assert!(rig.feature.open.is_none() && rig.feature.items.is_empty());
    rig.feature.reply(5, content(&note, 4, "late", true));
    assert!(rig.feature.open.is_none());
}

#[test]
fn images_over_the_limits_are_refused_before_decoding() {
    // Over the compressed limit: no transfer is even started.
    let picture = reference("t1", 1);
    let huge = MAX_IMAGE_BLOB_BYTES + 1;
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&picture, "big.png", "image/png", huge)], None),
    );
    let sent = open_row(
        &mut harness,
        "big.png",
        &meta(&picture, "big.png", "image/png", huge),
    );
    assert!(sent.started.is_empty() && sent.queries.is_empty());
    assert!(matches!(
        harness.state().body(),
        Body::Failed(Problem::TooLarge(_))
    ));

    // Small files that declare more than the decoded limits: the header decides.
    let too_wide = png(image::MAX_SIDE + 1, 1);
    assert!(matches!(
        image::decode(&too_wide, MediaType::Png),
        Err(image::ImageProblem::TooLarge(_))
    ));
    let too_many_pixels = png(4000, 3000);
    assert!(too_many_pixels.len() as u64 <= MAX_IMAGE_BLOB_BYTES);
    assert!(matches!(
        image::decode(&too_many_pixels, MediaType::Png),
        Err(image::ImageProblem::TooLarge(_))
    ));
    assert!(matches!(
        image::decode(b"not a png", MediaType::Png),
        Err(image::ImageProblem::Decode(_))
    ));
    assert_eq!(
        image::decode(&png(4, 3), MediaType::Png)
            .unwrap()
            .resolution(),
        [4, 3]
    );
}

#[test]
fn bytes_that_do_not_match_the_reference_are_never_decoded_and_free_their_slot() {
    let picture = reference("t1", 1);
    let bytes = png(4, 3);
    let len = bytes.len() as u64;
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&picture, "shot.png", "image/png", len)], None),
    );
    let sent = open_row(
        &mut harness,
        "shot.png",
        &meta(&picture, "shot.png", "image/png", len),
    );
    let data_tag = sent.started[0].0;
    // Another artifact's digest.
    harness
        .state_mut()
        .publish_blob(data_tag, digest(2), len, bytes);
    harness.run_steps(2);
    assert!(matches!(
        harness.state().body(),
        Body::Failed(Problem::DigestMismatch)
    ));
    assert!(harness.state().feature.job.is_none());
    let sent = frames(&mut harness);
    assert_eq!(sent.cancelled, [data_tag]);
    assert_eq!(harness.state().inbox.usage().0, 0);
}

#[test]
fn what_went_wrong_is_told_apart() {
    let busy = FeatureError::new("busy")
        .with_code(ErrorCode::Busy)
        .with_retry(RetryAdvice::SameRequest);
    let cases = [
        (Problem::from_error(&busy), true),
        (
            Problem::from_error(&FeatureError::new("no").with_code(ErrorCode::PermissionDenied)),
            false,
        ),
        (
            Problem::from_error(&FeatureError::new("gone").with_code(ErrorCode::NotFound)),
            false,
        ),
        (
            Problem::from_error(&FeatureError::new(
                "data protocol violation: record out of order: data source or control epoch mismatch",
            )),
            false,
        ),
        (
            Problem::from_error(&FeatureError::outcome_unknown("lost")),
            true,
        ),
    ];
    assert!(matches!(
        cases[0].0,
        Problem::Busy(Some(RetryAdvice::SameRequest))
    ));
    assert_eq!(cases[1].0, Problem::Denied);
    assert_eq!(cases[2].0, Problem::Gone);
    assert_eq!(cases[3].0, Problem::DigestMismatch);
    assert_eq!(cases[4].0, Problem::Disconnected);
    let mut lines: Vec<_> = cases.iter().map(|(p, _)| p.line()).collect();
    lines.sort();
    lines.dedup();
    assert_eq!(lines.len(), cases.len(), "each cause is worded on its own");
    for (problem, retry) in &cases {
        assert_eq!(problem.can_retry(), *retry, "{problem:?}");
    }
    assert!(
        !Problem::from_error(&busy.clone().with_retry(RetryAdvice::Never)).can_retry(),
        "the core said never"
    );
}
#[test]
fn a_refused_get_and_a_reply_for_another_digest_are_not_shown_as_content() {
    let note = reference("t1", 1);
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&note, "memo.txt", "text/plain", 20)], None),
    );
    harness.run_steps(2);
    click_row(&mut harness, "memo.txt");
    let sent = frames(&mut harness);
    let (get, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        get,
        err(FeatureError::new("not found").with_code(ErrorCode::NotFound)),
    );
    assert!(matches!(
        harness.state().body(),
        Body::Failed(Problem::Gone)
    ));
    // The row it was opened from may be out of date: the list is read again.
    let sent = frames(&mut harness);
    let (tag, query) = only_query(&sent);
    assert!(matches!(query, ArtifactsQuery::List { after: None, .. }));
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&note, "memo.txt", "text/plain", 20)], None),
    );

    // The core answers `Get` with the metadata of another digest.
    let mut other = note.clone();
    other.digest = format!("{:02x}", 9).repeat(32);
    click_row(&mut harness, "memo.txt");
    let sent = frames(&mut harness);
    let (get, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        get,
        ok(ArtifactsReply::Metadata(meta(
            &other,
            "memo.txt",
            "text/plain",
            20,
        ))),
    );
    assert!(matches!(
        harness.state().body(),
        Body::Failed(Problem::DigestMismatch)
    ));

    // A chunk that names another artifact is dropped with the text read so far.
    let sent = open_row(
        &mut harness,
        "memo.txt",
        &meta(&note, "memo.txt", "text/plain", 20),
    );
    let (read, _) = only_query(&sent);
    harness
        .state_mut()
        .feature
        .reply(read, content(&other, 0, "not yours", true));
    assert!(matches!(
        harness.state().body(),
        Body::Failed(Problem::DigestMismatch)
    ));
}

#[test]
fn html_is_shown_as_source_and_its_preview_is_a_reference_for_the_browser_feature() {
    let page = reference("t1", 1);
    let note = reference("t1", 2);
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(
            vec![
                meta(&page, "page.html", "text/html", 40),
                meta(&note, "note.txt", "text/plain", 5),
            ],
            None,
        ),
    );
    harness.run_steps(2);
    let sent = open_row(
        &mut harness,
        "page.html",
        &meta(&page, "page.html", "text/html", 40),
    );
    let (read, _) = only_query(&sent);
    let source = "<script>alert(1)</script>";
    harness
        .state_mut()
        .feature
        .reply(read, content(&page, 0, source, true));
    let sent = frames(&mut harness);
    assert!(sent.queries.is_empty() && sent.started.is_empty() && sent.previews.is_empty());
    assert_eq!(harness.state().text().line(0).0, source);
    harness.get_by_label("Open in View").click();
    let sent = frames(&mut harness);
    assert_eq!(sent.previews, [page]);
    assert!(sent.queries.is_empty() && sent.started.is_empty());

    // Plain text has no preview.
    click_row(&mut harness, "note.txt");
    let sent = open_row_after_click(&mut harness, &meta(&note, "note.txt", "text/plain", 5));
    assert!(sent.previews.is_empty());
    harness.run_steps(2);
    assert!(harness.query_by_label("Open in View").is_none());
}

/// The `Get` of a row that was just clicked, answered.
fn open_row_after_click(harness: &mut Harness<'static, Rig>, metadata: &ArtifactMetadata) -> Sent {
    let sent = frames(harness);
    let _ = sent;
    let get = harness
        .state()
        .feature
        .open
        .as_ref()
        .and_then(|o| o.meta_tag)
        .expect("a Get is in flight");
    harness
        .state_mut()
        .feature
        .reply(get, ok(ArtifactsReply::Metadata(metadata.clone())));
    frames(harness)
}

#[test]
fn a_connection_lost_while_an_image_is_received_leaves_nothing_to_show() {
    let picture = reference("t1", 1);
    let bytes = png(4, 3);
    let len = bytes.len() as u64;
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&picture, "shot.png", "image/png", len)], None),
    );
    let sent = open_row(
        &mut harness,
        "shot.png",
        &meta(&picture, "shot.png", "image/png", len),
    );
    let data_tag = sent.started[0].0;
    harness
        .state_mut()
        .feature
        .data(data_tag, DataNotice::Started);
    // What the actor does when the connection ends: every slot is dropped and told so.
    let rig = harness.state_mut();
    rig.inbox.reset(FeatureId::Artifacts);
    rig.feature.data(data_tag, DataNotice::Cancelled);
    assert!(matches!(rig.body(), Body::Failed(Problem::Disconnected)));
    assert!(rig.feature.job.is_none() && rig.feature.open.as_ref().unwrap().data_tag.is_none());
    // The slot is gone, so a frame after it finds no payload and starts nothing.
    let sent = frames(&mut harness);
    assert!(sent.started.is_empty() && sent.cancelled.is_empty());
    // A refusal of the bind (the core is busy) is a different message.
    let rig = harness.state_mut();
    rig.feature.open.as_mut().unwrap().data_tag = Some(77);
    rig.feature.data(
        77,
        DataNotice::Failed(FeatureError::new("busy").with_code(ErrorCode::Busy)),
    );
    assert!(matches!(rig.body(), Body::Failed(Problem::Busy(_))));
}

/// A 1×1 PNG whose compressed ICC profile expands to `icc_bytes`: the decoder
/// expands it while it is created, long before any pixel.
fn png_with_icc(icc_bytes: usize) -> Vec<u8> {
    use ::image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
    let mut bytes = Vec::new();
    let mut encoder = PngEncoder::new(&mut bytes);
    encoder.set_icc_profile(vec![0; icc_bytes]).unwrap();
    encoder
        .write_image(&[0, 0, 0, 0], 1, 1, ExtendedColorType::Rgba8)
        .unwrap();
    bytes
}

#[test]
fn compressed_metadata_never_reaches_the_decoder_so_it_allocates_nothing_large() {
    // The profile is 48 MiB once expanded, a few KiB on the wire. Decoding it as
    // is allocates it in one piece while the decoder is created.
    let bomb = png_with_icc(48 * 1024 * 1024);
    assert!(bomb.len() < 256 * 1024, "{}", bomb.len());
    let stripped = image::strip_png(&bomb).unwrap();
    assert!(
        !stripped.windows(4).any(|w| w == b"iCCP"),
        "the profile is dropped before a decoder exists"
    );
    let (decoded, largest, _) = alloc_probe::measure(|| image::decode(&bomb, MediaType::Png));
    assert_eq!(decoded.unwrap().resolution(), [1, 1]);
    assert!(
        largest < 1024 * 1024,
        "the largest single allocation while decoding was {largest} bytes"
    );
    // A broken chunk stream is refused, not guessed at.
    assert!(image::strip_png(b"not a png at all").is_err());
    assert!(image::strip_png(&bomb[..bomb.len() / 2]).is_err());
}

/// Counts the largest single allocation of the calling thread while armed: the
/// decode under test runs on it.
mod alloc_probe {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::Cell,
    };

    thread_local! {
        static ARMED: Cell<bool> = const { Cell::new(false) };
        static LARGEST: Cell<usize> = const { Cell::new(0) };
        static LIVE: Cell<isize> = const { Cell::new(0) };
        static PEAK: Cell<isize> = const { Cell::new(0) };
    }

    struct Probe;

    fn note(size: usize) {
        let _ = ARMED.try_with(|armed| {
            if armed.get() {
                let _ = LARGEST.try_with(|largest| largest.set(largest.get().max(size)));
                let _ = LIVE.try_with(|live| {
                    live.set(live.get() + size as isize);
                    let _ = PEAK.try_with(|peak| peak.set(peak.get().max(live.get())));
                });
            }
        });
    }

    fn forget(size: usize) {
        let _ = ARMED.try_with(|armed| {
            if armed.get() {
                let _ = LIVE.try_with(|live| live.set(live.get() - size as isize));
            }
        });
    }

    // SAFETY: every call is forwarded to `System` unchanged; only a size is noted.
    unsafe impl GlobalAlloc for Probe {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            note(layout.size());
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            note(layout.size());
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            // The old block is given up as the new one is taken: a buffer that grows
            // by doubling must not count every size it passed through as held.
            forget(layout.size());
            note(new_size);
            unsafe { System.realloc(ptr, layout, new_size) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            forget(layout.size());
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static PROBE: Probe = Probe;

    /// The result with the largest single allocation and the peak of bytes held at once.
    pub(super) fn measure<T>(run: impl FnOnce() -> T) -> (T, usize, usize) {
        LARGEST.with(|largest| largest.set(0));
        LIVE.with(|live| live.set(0));
        PEAK.with(|peak| peak.set(0));
        ARMED.with(|armed| armed.set(true));
        let result = run();
        ARMED.with(|armed| armed.set(false));
        let peak = PEAK.with(Cell::get).max(0) as usize;
        (result, LARGEST.with(Cell::get), peak)
    }
}

#[test]
fn a_decode_that_is_abandoned_leaves_no_image_behind_and_blocks_no_new_one() {
    let picture = reference("t1", 1);
    let bytes = png(4, 3);
    let len = bytes.len() as u64;
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&picture, "shot.png", "image/png", len)], None),
    );
    let sent = open_row(
        &mut harness,
        "shot.png",
        &meta(&picture, "shot.png", "image/png", len),
    );
    let data_tag = sent.started[0].0;
    harness
        .state_mut()
        .publish_blob(data_tag, digest(1), len, bytes);
    harness.step();
    assert!(matches!(
        harness.state().body(),
        Body::Image(ImageView::Decoding)
    ));
    // The connection is lost while the decode runs.
    harness.state_mut().inbox.reset(FeatureId::Artifacts);
    harness
        .state_mut()
        .feature
        .data(data_tag, DataNotice::Cancelled);
    let job = harness
        .state_mut()
        .feature
        .job
        .as_mut()
        .expect("still running or done");
    assert!(job.abandoned(), "nobody waits for its result");
    // The thread ends by itself; its result is dropped, not left in a channel.
    job.join();
    harness.step();
    assert!(
        harness.state().feature.job.is_none(),
        "the next decode may start"
    );
    assert!(matches!(
        harness.state().body(),
        Body::Failed(Problem::Disconnected)
    ));
}

/// The feature as the production composition holds it, with a handle on it so a
/// test can look at what it keeps. Every hook is forwarded unchanged.
struct Held(std::sync::Arc<std::sync::Mutex<ArtifactsFeature>>);

impl Held {
    fn feature(&self) -> std::sync::MutexGuard<'_, ArtifactsFeature> {
        self.0.lock().unwrap()
    }
}

impl Feature for Held {
    fn id(&self) -> FeatureId {
        FeatureId::Artifacts
    }
    fn title(&self) -> &'static str {
        "Artifacts"
    }
    fn availability(&self) -> Availability {
        self.feature().availability()
    }
    fn reset(&mut self) {
        self.feature().reset();
    }
    fn disconnected(&mut self) {
        self.feature().disconnected();
    }
    fn selection_changed(&mut self, ctx: &mut FeatureContext<'_>) {
        self.feature().selection_changed(ctx);
    }
    fn maintain(&mut self, ctx: &mut FeatureContext<'_>, visibility: Visibility) {
        self.feature().maintain(ctx, visibility);
    }
    fn reply(&mut self, tag: u64, reply: FeatureReply) {
        self.feature().reply(tag, reply);
    }
    fn data(&mut self, tag: u64, notice: DataNotice) {
        self.feature().data(tag, notice);
    }
    fn render(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        self.feature().render(ui, ctx);
    }
}

type Wire = tokio::sync::mpsc::Receiver<crate::core_client::connection::Action>;

/// The screen with the real `Features` around the artifact feature, selecting
/// `t1`, connected with the capabilities the feature needs.
fn composition() -> (
    CoreClientScreen,
    std::sync::Arc<std::sync::Mutex<crate::core_client::Shared>>,
    std::sync::Arc<std::sync::Mutex<ArtifactsFeature>>,
    Wire,
) {
    use crate::core_client::features::Features;
    let feature = std::sync::Arc::new(std::sync::Mutex::new(ArtifactsFeature::default()));
    let shared = std::sync::Arc::new(std::sync::Mutex::new(crate::core_client::Shared {
        connected: true,
        capabilities: vec![Capability::Queries, Capability::Commands],
        features: Features {
            grants: Default::default(),
            features: vec![Box::new(Held(feature.clone()))],
            data: DataInbox::default(),
            selection: None,
            expanded: Default::default(),
            pins: Default::default(),
        },
        ..crate::core_client::Shared::default()
    }));
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    let mut screen = CoreClientScreen::new(shared.clone(), tx, None, None);
    screen.project = Some(project("p"));
    screen.selected = Some(thread("t1"));
    (screen, shared, feature, rx)
}

fn compose(
    ctx: &egui::Context,
    screen: &mut CoreClientScreen,
    events: Vec<egui::Event>,
) -> (Vec<egui::epaint::ClippedShape>, Vec<egui::TextureId>) {
    let input = egui::RawInput {
        events,
        ..Default::default()
    };
    let mut output = ctx.run_ui(input, |ui| {
        screen.logic(ui.ctx());
        screen.ui(ui);
    });
    let freed = output.textures_delta.free.iter().copied().collect();
    output.textures_delta.clear();
    (output.shapes, freed)
}

/// Click the neighbouring tab of the artifacts tab, which hides the panel.
fn hide_panel(ctx: &egui::Context, screen: &mut CoreClientScreen) {
    use crate::core_client::{features::FeatureId, shell::feature_icon};
    let label = feature_icon(FeatureId::PullRequests).to_owned();
    let find = |shape: &egui::Shape| -> Option<egui::Pos2> {
        fn walk(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some(text.pos + text.galley.rect.center().to_vec2())
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|s| walk(s, label)),
                _ => None,
            }
        }
        walk(shape, &label)
    };
    let pos = compose(ctx, screen, vec![])
        .0
        .iter()
        .find_map(|s| find(&s.shape))
        .expect("the neighbouring tab was drawn");
    for pressed in [true, false] {
        compose(
            ctx,
            screen,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
    }
}

fn data_cancels(wire: &mut Wire) -> Vec<u64> {
    let mut tags = Vec::new();
    while let Ok(action) = wire.try_recv() {
        if let crate::core_client::connection::Action::Data(action) = action {
            assert!(matches!(action.request, DataRequest::Cancel));
            tags.push(action.tag);
        }
    }
    tags
}

/// An opened artifact as a frame leaves it: `body` shown, `data_tag` its data slot.
fn opened(note: &ArtifactRef, body: Body, data_tag: Option<u64>) -> Open {
    Open {
        serial: 1,
        reference: note.clone(),
        title: "memo".to_owned(),
        meta: Some(meta(note, "memo", "text/plain", 99)),
        meta_tag: None,
        data_tag,
        body,
    }
}

fn text_view(read_tag: Option<u64>) -> Body {
    Body::Text(TextView {
        body: TextBody::default(),
        read_tag,
        problem: None,
    })
}

#[test]
fn a_selection_change_drops_the_body_texture_and_slot_while_the_panel_is_hidden() {
    let (mut screen, _shared, feature, mut wire) = composition();
    let ctx = egui::Context::default();
    compose(&ctx, &mut screen, vec![]);
    assert_eq!(
        feature.lock().unwrap().scope,
        Some((project("p"), thread("t1"))),
        "the first pass follows the selection"
    );
    hide_panel(&ctx, &mut screen);
    while wire.try_recv().is_ok() {}
    // Something is open for t1: a picture on screen, its slot held.
    let picture = reference("t1", 1);
    let texture = ctx.load_texture("shot", egui::ColorImage::example(), Default::default());
    let texture_id = texture.id();
    feature.lock().unwrap().open = Some(opened(
        &picture,
        Body::Image(ImageView::Shown {
            texture,
            size: [1, 1],
        }),
        Some(7),
    ));
    compose(&ctx, &mut screen, vec![]);
    assert!(
        feature.lock().unwrap().open.is_some(),
        "the same selection keeps what is open"
    );
    assert!(data_cancels(&mut wire).is_empty());
    // Another thread is selected while the panel is hidden (never drawn).
    screen.selected = Some(thread("t2"));
    let (_, freed) = compose(&ctx, &mut screen, vec![]);
    let held = feature.lock().unwrap();
    assert!(held.open.is_none(), "the old body is gone");
    assert_eq!(held.scope, Some((project("p"), thread("t2"))));
    drop(held);
    assert!(
        freed.contains(&texture_id),
        "the texture is freed in the same pass"
    );
    assert_eq!(
        data_cancels(&mut wire),
        [7],
        "the slot is released at the actor"
    );
}

#[test]
fn a_disconnect_drops_the_text_at_once_and_a_late_chunk_is_not_shown() {
    let (mut screen, shared, feature, mut wire) = composition();
    let ctx = egui::Context::default();
    compose(&ctx, &mut screen, vec![]);
    let note = reference("t1", 2);
    feature.lock().unwrap().open = Some(opened(&note, text_view(Some(5)), None));
    feature.lock().unwrap().serial = 1;
    feature
        .lock()
        .unwrap()
        .reply(5, content(&note, 0, "half", false));
    assert!(feature.lock().unwrap().open.is_some());
    while wire.try_recv().is_ok() {}
    // No composition runs between the loss and the check.
    shared.lock().unwrap().disconnect();
    let mut held = feature.lock().unwrap();
    assert!(
        held.open.is_none(),
        "the text is dropped when the connection is lost"
    );
    assert!(held.items.is_empty() && held.list.is_none());
    held.reply(5, content(&note, 4, "late", true));
    assert!(
        held.open.is_none(),
        "a reply that arrives later finds nothing to show"
    );
    drop(held);
    // While disconnected the feature is still maintained, and nothing is sent for the dropped slot.
    compose(&ctx, &mut screen, vec![]);
    assert!(feature.lock().unwrap().open.is_none());
    assert!(data_cancels(&mut wire).is_empty());
}

/// A lossy WebP whose canvas says `canvas` and whose VP8 frame says `inner`.
fn webp_with_vp8x(canvas: (u32, u32), inner: (u16, u16)) -> Vec<u8> {
    let mut vp8 = vec![0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a];
    vp8.extend_from_slice(&inner.0.to_le_bytes());
    vp8.extend_from_slice(&inner.1.to_le_bytes());
    let mut vp8x = vec![0, 0, 0, 0];
    vp8x.extend_from_slice(&(canvas.0 - 1).to_le_bytes()[..3]);
    vp8x.extend_from_slice(&(canvas.1 - 1).to_le_bytes()[..3]);
    let mut body = b"WEBP".to_vec();
    for (kind, payload) in [(b"VP8X", &vp8x), (b"VP8 ", &vp8)] {
        body.extend_from_slice(kind);
        body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        body.extend_from_slice(payload);
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend(body);
    out
}

/// A GIF whose screen is 1×1 and whose first frame says `frame`.
fn gif_with_frame(frame: (u16, u16)) -> Vec<u8> {
    let mut out = b"GIF89a".to_vec();
    out.extend_from_slice(&[1, 0, 1, 0, 0x80, 0, 0, 0, 0, 0, 255, 255, 255]);
    out.extend_from_slice(&[0x2c, 0, 0, 0, 0]);
    out.extend_from_slice(&frame.0.to_le_bytes());
    out.extend_from_slice(&frame.1.to_le_bytes());
    out.extend_from_slice(&[0, 2, 2, 0x4c, 0x01, 0, 0x3b]);
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A PNG that declares a picture and carries no pixels at all.
fn png_header_only(width: u32, height: u32, depth: u8, color: u8, interlace: u8) -> Vec<u8> {
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut chunk = |kind: &[u8; 4], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend_from_slice(data);
        out.extend_from_slice(&body);
        out.extend_from_slice(&crc32(&body).to_be_bytes());
    };
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[depth, color, 0, 0, interlace]);
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
    chunk(b"IEND", &[]);
    out
}

/// A baseline JPEG that declares `width`×`height` with three components and no scan data.
fn jpeg_header_only(width: u16, height: u16) -> Vec<u8> {
    let mut out = vec![0xff, 0xd8, 0xff, 0xdb, 0x00, 0x43, 0x00];
    out.extend_from_slice(&[1; 64]);
    out.extend_from_slice(&[0xff, 0xc0, 0x00, 0x11, 8]);
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0]);
    for class_id in [0x00u8, 0x10] {
        out.extend_from_slice(&[0xff, 0xc4, 0x00, 0x14, class_id, 1]);
        out.extend_from_slice(&[0; 15]);
        out.push(0);
    }
    out.extend_from_slice(&[0xff, 0xda, 0x00, 0x0c, 3, 1, 0, 2, 0, 3, 0, 0, 0x3f, 0]);
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(&[0xff, 0xd9]);
    out
}

/// Largest single allocation and peak held while `bytes` is decoded, and the verdict.
fn measured(
    bytes: &[u8],
    media: MediaType,
) -> (Result<egui::ColorImage, image::ImageProblem>, usize, usize) {
    alloc_probe::measure(|| image::decode(bytes, media))
}

#[test]
fn a_webp_whose_frame_is_larger_than_its_canvas_is_refused_before_anything_is_allocated() {
    // 48 bytes: the canvas says 1×1, the VP8 frame says 16383×16383.
    let bomb = webp_with_vp8x((1, 1), (16383, 16383));
    assert_eq!(bomb.len(), 48);
    let (result, largest, peak) = measured(&bomb, MediaType::Webp);
    assert!(
        matches!(result, Err(image::ImageProblem::TooLarge(_))),
        "{result:?}"
    );
    assert!(
        largest < 64 * 1024 && peak < 1024 * 1024,
        "{largest} {peak}"
    );
    // A frame that merely differs from the canvas is refused as well, and so is
    // one that is within the limits but not the canvas, or the other way round.
    for (canvas, inner) in [
        ((16, 16), (17, 16)),
        ((9000, 1), (9000, 1)),
        ((1, 1), (8193, 1)),
    ] {
        let file = webp_with_vp8x(canvas, inner);
        let (result, largest, _) = measured(&file, MediaType::Webp);
        assert!(result.is_err(), "{canvas:?} {inner:?}");
        assert!(largest < 64 * 1024, "{canvas:?} {inner:?}: {largest}");
    }
    // The frames of an animation and a lossless frame are held to the same limits.
    let lossless = webp_lossless((16383, 16383));
    let (result, largest, _) = measured(&lossless, MediaType::Webp);
    assert!(
        matches!(result, Err(image::ImageProblem::TooLarge(_))),
        "{result:?}"
    );
    assert!(largest < 64 * 1024, "{largest}");
    let animated = webp_animated((1, 1), (16383, 16383));
    let (result, largest, _) = measured(&animated, MediaType::Webp);
    assert!(
        matches!(result, Err(image::ImageProblem::TooLarge(_))),
        "{result:?}"
    );
    assert!(largest < 64 * 1024, "{largest}");
    // Not a WebP, or cut short: refused, not guessed at.
    assert!(image::check_webp(b"RIFF....WEBX").is_err());
    assert!(image::check_webp(&bomb[..40]).is_err());
}

// Given: one image of each type that can be handed to another program, and things that are not
// Then: the signature of the first bytes is the type's own and no other's
#[test]
fn the_signature_of_an_image_is_its_types_and_no_others() {
    let samples = [
        (MediaType::Png, png(2, 2)),
        (MediaType::Jpeg, jpeg_header_only(1, 1)),
        (MediaType::Gif, gif_with_frame((1, 1))),
        (MediaType::Webp, webp_lossless((1, 1))),
    ];
    for (media, bytes) in &samples {
        for (other, _) in &samples {
            assert_eq!(
                image::signature_matches(bytes, *other),
                media == other,
                "{media:?} bytes as {other:?}"
            );
        }
    }
    for media in samples.map(|(media, _)| media) {
        assert!(!image::signature_matches(b"", media));
        assert!(!image::signature_matches(b"<!doctype html><p>x</p>", media));
    }
}

#[test]
fn a_file_that_matches_its_header_is_decoded_for_every_format_within_a_bounded_allocation() {
    // What each decoder allocates from a header alone, at the largest size let through
    // (a 4K frame) and beyond it: nothing is more than the budget, and what is
    // over the limits is refused.
    let budget = image::MAX_ALLOC as usize;
    for (name, bytes, media, accepted) in [
        (
            "png 16-bit interlaced 4K",
            png_header_only(3840, 2160, 16, 6, 1),
            MediaType::Png,
            true,
        ),
        (
            "png 8-bit 4K",
            png_header_only(3840, 2160, 8, 6, 0),
            MediaType::Png,
            true,
        ),
        (
            "png 16-bit over the pixels",
            png_header_only(8192, 8192, 16, 6, 1),
            MediaType::Png,
            false,
        ),
        (
            "jpeg 4K",
            jpeg_header_only(3840, 2160),
            MediaType::Jpeg,
            true,
        ),
        (
            "jpeg over the pixels",
            jpeg_header_only(8192, 8192),
            MediaType::Jpeg,
            false,
        ),
        (
            "jpeg 65535 wide",
            jpeg_header_only(65535, 65535),
            MediaType::Jpeg,
            false,
        ),
        (
            "gif frame 65535",
            gif_with_frame((65535, 65535)),
            MediaType::Gif,
            false,
        ),
        ("gif frame 1", gif_with_frame((1, 1)), MediaType::Gif, true),
    ] {
        let (result, largest, peak) = measured(&bytes, media);
        assert!(
            largest <= budget && peak <= 2 * budget,
            "{name}: {largest} {peak}"
        );
        if !accepted {
            assert!(
                matches!(result, Err(image::ImageProblem::TooLarge(_))),
                "{name}: {result:?}"
            );
        }
    }
}

/// A lossless WebP frame (VP8L) that declares `size`.
fn webp_lossless(size: (u32, u32)) -> Vec<u8> {
    let bits = (size.0 - 1) | (size.1 - 1) << 14;
    let mut payload = vec![0x2f];
    payload.extend_from_slice(&bits.to_le_bytes());
    riff(&[(b"VP8L", payload)])
}

/// An animated WebP with one frame that says `inner` inside a canvas of `canvas`.
fn webp_animated(canvas: (u32, u32), inner: (u16, u16)) -> Vec<u8> {
    let mut vp8x = vec![0x02, 0, 0, 0];
    vp8x.extend_from_slice(&(canvas.0 - 1).to_le_bytes()[..3]);
    vp8x.extend_from_slice(&(canvas.1 - 1).to_le_bytes()[..3]);
    let mut vp8 = vec![0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a];
    vp8.extend_from_slice(&inner.0.to_le_bytes());
    vp8.extend_from_slice(&inner.1.to_le_bytes());
    // x, y, width-1, height-1 (3 bytes each), duration (3), flags.
    let mut anmf = vec![0; 6];
    anmf.extend_from_slice(&(u32::from(inner.0) - 1).to_le_bytes()[..3]);
    anmf.extend_from_slice(&(u32::from(inner.1) - 1).to_le_bytes()[..3]);
    anmf.extend_from_slice(&[0, 0, 0, 0]);
    anmf.extend_from_slice(b"VP8 ");
    anmf.extend_from_slice(&(vp8.len() as u32).to_le_bytes());
    anmf.extend(vp8);
    riff(&[(b"VP8X", vp8x), (b"ANMF", anmf)])
}

fn riff(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut body = b"WEBP".to_vec();
    for (kind, payload) in chunks {
        body.extend_from_slice(*kind);
        body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        body.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend(body);
    out
}

#[test]
fn a_real_webp_passes_the_check_and_decodes() {
    use ::image::{ExtendedColorType, ImageEncoder, codecs::webp::WebPEncoder};
    let mut bytes = Vec::new();
    WebPEncoder::new_lossless(&mut bytes)
        .write_image(&[255; 4 * 4 * 3], 4, 3, ExtendedColorType::Rgba8)
        .unwrap();
    image::check_webp(&bytes).unwrap();
    assert_eq!(
        image::decode(&bytes, MediaType::Webp).unwrap().resolution(),
        [4, 3]
    );
}

#[test]
fn a_decode_held_back_blocks_the_next_one_until_its_thread_ends_whatever_is_done_meanwhile() {
    use std::sync::mpsc::channel;
    let first = reference("t1", 1);
    let second = reference("t2", 1);
    let bytes = png(4, 3);
    let len = bytes.len() as u64;
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&first, "one.png", "image/png", len)], None),
    );
    let sent = open_row(
        &mut harness,
        "one.png",
        &meta(&first, "one.png", "image/png", len),
    );
    let data_tag = sent.started[0].0;
    harness
        .state_mut()
        .publish_blob(data_tag, digest(1), len, bytes.clone());
    harness.step();
    assert!(matches!(
        harness.state().body(),
        Body::Image(ImageView::Decoding)
    ));
    // The decode is replaced by one that waits for the test: it is running, and stays so.
    let egui_ctx = harness.ctx.clone();
    let (release, released) = channel::<()>();
    let (started_tx, started) = channel::<()>();
    let held_serial = harness
        .state()
        .feature
        .job
        .as_ref()
        .expect("decoding")
        .serial;
    harness.state_mut().feature.job =
        Some(image::Job::spawn_with(held_serial, egui_ctx, move || {
            started_tx.send(()).unwrap();
            released.recv().unwrap();
            Ok(egui::ColorImage::example())
        }));
    started.recv().unwrap();

    // Another thread is selected, then maintained and drawn while the worker is held.
    harness.state_mut().selection.thread = Some(thread("t2"));
    harness.state_mut().maintain();
    {
        let rig = harness.state();
        assert!(rig.feature.open.is_none(), "the old image is gone");
        let job = rig
            .feature
            .job
            .as_ref()
            .expect("the thread is still running");
        assert!(job.abandoned() && !job.finished());
        assert_eq!(job.serial, held_serial);
    }
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&second, "two.png", "image/png", len)], None),
    );
    let sent = open_row(
        &mut harness,
        "two.png",
        &meta(&second, "two.png", "image/png", len),
    );
    let next_tag = sent.started[0].0;
    harness
        .state_mut()
        .publish_blob(next_tag, digest(1), len, bytes);
    for _ in 0..3 {
        harness.state_mut().maintain();
        harness.step();
    }
    {
        let rig = harness.state();
        let job = rig.feature.job.as_ref().expect("still the held one");
        assert_eq!(job.serial, held_serial, "no second decode runs beside it");
        assert!(matches!(rig.body(), Body::Image(ImageView::Receiving)));
        assert!(
            rig.inbox
                .tags()
                .any(|slot| slot == (FeatureId::Artifacts, next_tag)),
            "the new bytes wait in their slot"
        );
    }

    // The held thread ends; its result is dropped and the waiting bytes are decoded.
    release.send(()).unwrap();
    harness
        .state_mut()
        .feature
        .job
        .as_mut()
        .expect("held")
        .join();
    harness.step();
    let rig = harness.state_mut();
    let job = rig.feature.job.take().expect("the next decode started");
    assert_ne!(job.serial, held_serial);
    assert!(matches!(rig.body(), Body::Image(ImageView::Decoding)));
    let image = job.wait().expect("decodes");
    assert_eq!(
        image.resolution(),
        [4, 3],
        "the picture shown is the new one"
    );
}

fn has_cjk(text: &str) -> bool {
    text.chars()
        .any(|c| matches!(c, '\u{3000}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{ff00}'..='\u{ffef}'))
}

fn assert_english(harness: &Harness<'static, Rig>) {
    for node in harness.root().children_recursive() {
        let node = node.accesskit_node();
        for text in [node.label(), node.value()].into_iter().flatten() {
            let text = text.to_string();
            assert!(!has_cjk(&text), "{text}");
        }
    }
}

#[test]
fn the_panel_reads_in_english() {
    let page = reference("t1", 1);
    let note = reference("t1", 2);
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(
            vec![
                meta(&page, "page.html", "text/html", 40),
                meta(&note, "note.txt", "text/plain", 5),
            ],
            None,
        ),
    );
    harness.run_steps(2);
    assert!(harness.query_by_label_contains("Artifacts (2)").is_some());
    assert!(harness.query_by_label("End of list").is_some());
    assert!(
        harness
            .query_by_label("page.html  (text/html, 40 B)")
            .is_some()
    );
    assert_english(&harness);

    let sent = open_row(
        &mut harness,
        "page.html",
        &meta(&page, "page.html", "text/html", 40),
    );
    let (read, _) = only_query(&sent);
    harness
        .state_mut()
        .feature
        .reply(read, content(&page, 0, "<p>hello</p>", true));
    harness.run_steps(2);
    assert!(harness.query_by_label("Open in View").is_some());
    assert!(
        harness
            .query_by_label("Showing the HTML source; it is not run here.")
            .is_some()
    );
    assert_english(&harness);

    let sent = open_row(
        &mut harness,
        "note.txt",
        &meta(&note, "note.txt", "text/plain", 5),
    );
    let (read, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        read,
        err(FeatureError::new("busy").with_code(ErrorCode::Busy)),
    );
    harness.run_steps(2);
    assert!(
        harness
            .query_by_label("The core is busy. Press Retry in a moment.")
            .is_some()
    );
    assert!(harness.query_by_label("Retry").is_some());
    assert_english(&harness);

    let Err(image::ImageProblem::TooLarge(why)) =
        image::decode(&png(image::MAX_SIDE + 1, 1), MediaType::Png)
    else {
        panic!("an image over the side limit is too large");
    };
    let problems = [
        Problem::Busy(None),
        Problem::Denied,
        Problem::Gone,
        Problem::DigestMismatch,
        Problem::TooLarge(why),
        Problem::Unsupported("application/zip".to_owned()),
        Problem::Disconnected,
        Problem::Other("held".to_owned()),
    ];
    for problem in &problems {
        assert!(!has_cjk(&problem.line()), "{}", problem.line());
    }
}

// Given: a card's request for an image the thread's list does not hold
// Then: nothing is sent when it is queued; the feature's next pass asks the core for exactly
//       that artifact, fetches it by reference and decodes it
#[test]
fn a_card_opens_an_image_the_list_does_not_hold() {
    let listed = reference("t1", 2);
    let picture = reference("t1", 1);
    let bytes = png(4, 3);
    let len = bytes.len() as u64;
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&listed, "listed.png", "image/png", len)], None),
    );
    frames(&mut harness);
    harness
        .state_mut()
        .feature
        .request_open(picture.clone(), "chart.png".into());
    assert!(frames(&mut harness).queries.is_empty());
    harness.state_mut().maintain_as(false);
    let sent = frames(&mut harness);
    let (tag, query) = only_query(&sent);
    assert!(matches!(query, ArtifactsQuery::Get { artifact } if *artifact == picture));
    harness.state_mut().feature.reply(
        tag,
        ok(ArtifactsReply::Metadata(meta(
            &picture,
            "chart.png",
            "image/png",
            len,
        ))),
    );
    let sent = frames(&mut harness);
    assert!(matches!(&sent.started[..], [(_, DataSource::Artifact(r))] if *r == picture));
    let data_tag = sent.started[0].0;
    harness
        .state_mut()
        .publish_blob(data_tag, digest(1), len, bytes);
    harness.step();
    let egui_ctx = harness.ctx.clone();
    harness.state_mut().finish_decode(&egui_ctx);
    assert!(matches!(
        harness.state().body(),
        Body::Image(ImageView::Shown { size: [4, 3], .. })
    ));
    assert!(harness.state().feature.requested().is_none());
}

// Given: a queued request from a card, and then a card of another thread or project, a
//        selection change, a disconnect, or a new snapshot before the next pass
// Then: it is dropped, and nothing is asked of the core for it
#[test]
fn a_requested_artifact_is_dropped_when_its_scope_is_gone() {
    for case in 0..5 {
        let mut harness = harness(Rig::new("t1"));
        frames(&mut harness);
        let mut picture = reference(if case == 0 { "t2" } else { "t1" }, 1);
        if case == 4 {
            picture.project = project("q");
        }
        harness
            .state_mut()
            .feature
            .request_open(picture, "chart.png".into());
        match case {
            1 => harness.state_mut().selection.thread = Some(thread("t2")),
            2 => harness.state_mut().feature.disconnected(),
            3 => harness.state_mut().feature.reset(),
            _ => {}
        }
        harness.state_mut().maintain_as(false);
        let sent = frames(&mut harness);
        assert!(
            sent.queries
                .iter()
                .all(|(_, query)| !matches!(query, ArtifactsQuery::Get { .. })),
            "case {case}: {sent:?}"
        );
        assert!(harness.state().feature.open.is_none(), "case {case}");
        assert!(harness.state().feature.requested().is_none(), "case {case}");
    }
}

// Given: a card's request for an artifact whose content was deleted after it was presented
// Then: the core's refusal shows as the existing "gone" state, and the card is not involved
#[test]
fn a_card_whose_artifact_is_gone_gets_the_existing_unavailable_state() {
    let picture = reference("t1", 1);
    let mut harness = harness(Rig::new("t1"));
    frames(&mut harness);
    harness
        .state_mut()
        .feature
        .request_open(picture, "chart.png".into());
    harness.state_mut().maintain_as(false);
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        err(FeatureError::new("not found").with_code(ErrorCode::NotFound)),
    );
    assert!(matches!(
        harness.state().body(),
        Body::Failed(Problem::Gone)
    ));
}

// Given: a long list of artifacts in a pane that fills its tab, none opened
// When: one is clicked and its metadata arrives
// Then: the opened artifact starts inside the pane at once, with no scrolling, and before
//       that no empty frame took room under the list
#[test]
fn an_opened_artifact_is_in_view_in_a_pane_without_scrolling() {
    let mut rig = Rig::new("t1");
    rig.in_pane = true;
    let mut harness = harness(rig);
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    let items: Vec<_> = (1..=40)
        .map(|n| meta(&reference("t1", n), &format!("doc-{n:02}"), "text/plain", 1))
        .collect();
    harness
        .state_mut()
        .feature
        .reply(tag, list(items.clone(), None));
    harness.run_steps(4);
    assert!(
        harness
            .query_by_label("Select an artifact to show its content.")
            .is_some(),
        "the hint is above the list, not in an empty detail frame"
    );
    open_row(&mut harness, "doc-01", &items[0]);
    harness.run_steps(4);
    let title = harness
        .get_all_by_label_contains("doc-01")
        .find(|node| node.accesskit_node().role() == egui::accesskit::Role::Label)
        .expect("the opened artifact's title")
        .rect();
    assert!(
        title.top() >= 0.0 && title.bottom() <= 900.0,
        "the opened artifact is in the pane: {title:?}"
    );
    assert!(
        harness
            .query_by_label("Select an artifact to show its content.")
            .is_none()
    );
}

// Given: the first page of the artifacts, which has more pages, and a replacement of the cut
//        under way when the end of the list comes into view
// When: the frames run during the replacement, then after the install
// Then: nothing is asked and no failure is shown meanwhile; the next page is asked once, from the
//       cursor of the first page, after the install
#[test]
fn the_next_page_waits_for_the_install_and_is_asked_once_after_it() {
    let thread_name = "t1";
    let mut harness = harness(Rig::new(thread_name));
    let tag = frames(&mut harness).queries[0].0;
    harness.state_mut().reads_held = true;
    let first = vec![meta(&reference(thread_name, 1), "one-1", "text/plain", 1)];
    harness
        .state_mut()
        .feature
        .reply(tag, list(first, Some("cursor-1")));
    for _ in 0..3 {
        harness.run_steps(2);
        let sent = frames(&mut harness);
        assert!(sent.queries.is_empty(), "asked during the replacement");
    }
    assert!(harness.query_by_label("Retry loading artifacts").is_none());

    harness.state_mut().reads_held = false;
    harness.run_steps(2);
    let sent = frames(&mut harness);
    let (_, query) = only_query(&sent);
    assert!(
        matches!(query, ArtifactsQuery::List { after: Some(after), .. } if after == "cursor-1"),
        "{query:?}"
    );
}

fn want(harness: &mut Harness<'static, Rig>, shown: Vec<ArtifactRef>) {
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .feature
        .want_previews(&ctx, shown, Vec::new());
}

fn view_of(harness: &Harness<'static, Rig>, artifact: &ArtifactRef) -> CardView {
    harness
        .state()
        .cache
        .card_snapshots
        .view(&harness.ctx, artifact)
}

fn pass(harness: &mut Harness<'static, Rig>) -> Sent {
    harness.state_mut().maintain();
    harness.state_mut().settle()
}

fn is_artifact(source: &DataSource, artifact: &ArtifactRef) -> bool {
    matches!(source, DataSource::Artifact(reference) if reference == artifact)
}

// Given: two image cards in view, the panel of the feature not drawn
// When: the pictures are made
// Then: they go one at a time, by reference, in the order drawn; the bytes are verified, the slot
//       is released as soon as they are taken, the picture is decoded off the pass and put on the
//       board at its size, and what is on the board is not asked for again
#[test]
fn image_cards_in_view_are_made_one_at_a_time_by_reference() {
    let (first, second) = (reference("t1", 1), reference("t1", 2));
    let mut harness = harness(Rig::new("t1"));
    want(&mut harness, vec![first.clone(), second.clone()]);
    let sent = pass(&mut harness);
    assert_eq!(sent.started.len(), 1, "{sent:?}");
    let tag = sent.started[0].0;
    assert!(is_artifact(&sent.started[0].1, &first));
    assert!(matches!(view_of(&harness, &first), CardView::Making));
    assert!(pass(&mut harness).started.is_empty(), "one at a time");

    let bytes = png(4, 3);
    let len = bytes.len() as u64;
    harness.state_mut().publish_blob(tag, digest(1), len, bytes);
    let sent = pass(&mut harness);
    assert_eq!(sent.cancelled, [tag], "the slot goes with the bytes");
    assert!(sent.started.is_empty(), "the decode is not over");
    harness
        .state_mut()
        .feature
        .previews
        .decoding()
        .expect("the picture is being decoded")
        .join();
    let sent = pass(&mut harness);
    match view_of(&harness, &first) {
        CardView::Picture(texture) => assert_eq!(texture.resolution_vec2(), egui::vec2(4.0, 3.0)),
        _ => panic!("the picture is on the board"),
    }
    assert_eq!(sent.started.len(), 1, "{sent:?}");
    assert!(is_artifact(&sent.started[0].1, &second));

    // A picture on the board is not asked for again, whatever happened to the feature since.
    harness.state_mut().feature.reset();
    want(&mut harness, vec![first]);
    assert!(pass(&mut harness).started.is_empty());
}

// Given: bytes that are not the artifact the card names, and a transfer that fails
// Then: nothing is decoded, the card is marked failed (Open only), the slot is released and the
//       next card is made
#[test]
fn bytes_that_do_not_match_and_failed_transfers_leave_the_card_failed() {
    let (first, second, third) = (reference("t1", 1), reference("t1", 2), reference("t1", 3));
    let mut harness = harness(Rig::new("t1"));
    want(
        &mut harness,
        vec![first.clone(), second.clone(), third.clone()],
    );
    let tag = pass(&mut harness).started[0].0;
    let bytes = png(4, 3);
    let len = bytes.len() as u64;
    harness.state_mut().publish_blob(tag, digest(9), len, bytes);
    let sent = pass(&mut harness);
    assert_eq!(sent.cancelled, [tag]);
    assert!(harness.state_mut().feature.previews.decoding().is_none());
    assert!(matches!(view_of(&harness, &first), CardView::Failed));
    assert_eq!(sent.started.len(), 1);
    assert!(is_artifact(&sent.started[0].1, &second));

    harness.state_mut().feature.data(
        sent.started[0].0,
        DataNotice::Failed(FeatureError::new("gone")),
    );
    let sent = pass(&mut harness);
    assert!(matches!(view_of(&harness, &second), CardView::Failed));
    assert!(is_artifact(&sent.started[0].1, &third));
}

// Given: a feature that cannot read (not connected, no capability), or a cut being replaced
// Then: a card is failed in the first case and waits in the second; nothing is sent either way
#[test]
fn nothing_is_asked_where_the_feature_cannot_read() {
    let card = reference("t1", 1);
    let mut harness = harness(Rig::new("t1"));
    harness.state_mut().reads_held = true;
    want(&mut harness, vec![card.clone()]);
    assert!(pass(&mut harness).started.is_empty());
    assert!(matches!(view_of(&harness, &card), CardView::NotTaken));
    harness.state_mut().reads_held = false;
    harness.state_mut().available = false;
    assert!(pass(&mut harness).started.is_empty());
    assert!(matches!(view_of(&harness, &card), CardView::Failed));
}

// Given: a picture being received and one being decoded
// When: the projection is replaced (reset) or the connection is lost
// Then: both cards are not taken again (not failed), a late payload shows nothing, and no new
//       decode starts before the abandoned one has ended
#[test]
fn a_reset_forgets_the_pictures_in_work() {
    let (first, second) = (reference("t1", 1), reference("t1", 2));
    let mut harness = harness(Rig::new("t1"));
    want(&mut harness, vec![first.clone(), second.clone()]);
    pass(&mut harness);
    harness.state_mut().feature.reset();
    assert!(matches!(view_of(&harness, &first), CardView::NotTaken));
    assert!(harness.state().feature.previews.idle());

    want(&mut harness, vec![first.clone()]);
    let tag = pass(&mut harness).started[0].0;
    let bytes = png(4, 3);
    let len = bytes.len() as u64;
    harness.state_mut().publish_blob(tag, digest(1), len, bytes);
    pass(&mut harness);
    harness.state_mut().feature.disconnected();
    assert!(matches!(view_of(&harness, &first), CardView::NotTaken));
    assert!(harness.state_mut().feature.previews.decoding().is_none());
}

// Given: a picture larger than a card needs
// Then: it is reduced to fit 1280 by 960 with its proportions; a smaller one is kept as it is
#[test]
fn a_picture_is_reduced_to_what_a_card_can_show() {
    use super::preview::{MAX_HEIGHT, MAX_WIDTH, reduce};
    let small = egui::ColorImage::filled([300, 200], egui::Color32::RED);
    assert_eq!(reduce(small).resolution(), [300, 200]);
    let wide = reduce(egui::ColorImage::filled([2560, 1000], egui::Color32::RED));
    assert_eq!(wide.resolution(), [MAX_WIDTH, 500]);
    let tall = reduce(egui::ColorImage::filled([1000, 2400], egui::Color32::RED));
    assert_eq!(tall.resolution(), [400, MAX_HEIGHT]);
    let thin = reduce(egui::ColorImage::filled([8000, 1], egui::Color32::RED));
    assert_eq!(thin.resolution(), [MAX_WIDTH, 1]);
}

// Given: a full board whose oldest picture is the snapshot of a page card in view
// When: the picture of an image card in view is kept
// Then: another picture goes, never the one of a card in view (the capacity stays 16)
#[test]
fn keeping_a_picture_never_pushes_out_the_one_of_a_page_in_view() {
    let image = reference("t1", 1);
    let page = reference("t1", 2);
    let mut harness = harness(Rig::new("t1"));
    let board = harness.state().cache.card_snapshots.handle();
    let picture = || egui::ColorImage::filled([2, 2], egui::Color32::RED);
    assert!(board.ready(&page, picture(), &[]));
    for n in 3..=17 {
        assert!(board.ready(&reference("t1", n), picture(), &[]));
    }
    assert_eq!(board.pictures(), 16);
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .feature
        .want_previews(&ctx, vec![image.clone()], vec![page.clone()]);
    let tag = pass(&mut harness).started[0].0;
    let bytes = png(4, 3);
    let len = bytes.len() as u64;
    harness.state_mut().publish_blob(tag, digest(1), len, bytes);
    pass(&mut harness);
    harness
        .state_mut()
        .feature
        .previews
        .decoding()
        .expect("the picture is being decoded")
        .join();
    pass(&mut harness);
    assert!(matches!(view_of(&harness, &image), CardView::Picture(_)));
    assert!(
        matches!(view_of(&harness, &page), CardView::Picture(_)),
        "the page in view keeps its picture"
    );
    assert!(
        matches!(view_of(&harness, &reference("t1", 3)), CardView::NotTaken),
        "the oldest picture of a card not in view went instead"
    );
    assert_eq!(board.pictures(), 16);
}

// Given: a translucent picture larger than a card needs
// Then: reducing it keeps its colour and opacity (the pixels are premultiplied)
#[test]
fn reducing_a_translucent_picture_does_not_darken_it() {
    use super::preview::reduce;
    let source = egui::ColorImage::from_rgba_unmultiplied(
        [2560, 1000],
        &[255, 0, 0, 128].repeat(2560 * 1000),
    );
    let expected = source.pixels()[0];
    let reduced = reduce(source);
    for pixel in reduced.pixels() {
        for (got, want) in pixel.to_array().into_iter().zip(expected.to_array()) {
            assert!(got.abs_diff(want) <= 1, "{pixel:?} against {expected:?}");
        }
    }
}

// Given: an image opened in the Artifacts pane, whatever stage its picture is at
// When: "Open in View" is pressed
// Then: one request for the View pane leaves, naming the artifact with the title and type the
//       core confirmed; nothing is queried, read or previewed, and the pane keeps its picture
#[test]
fn an_image_of_the_detail_is_opened_in_view_by_its_reference() {
    let picture = reference("t1", 1);
    let bytes = png(4, 3);
    let len = bytes.len() as u64;
    let mut harness = harness(Rig::new("t1"));
    let sent = frames(&mut harness);
    let (tag, _) = only_query(&sent);
    harness.state_mut().feature.reply(
        tag,
        list(vec![meta(&picture, "shot.png", "image/png", len)], None),
    );
    let sent = open_row(
        &mut harness,
        "shot.png",
        &meta(&picture, "shot.png", "image/png", len),
    );
    let data_tag = sent.started[0].0;
    harness
        .state_mut()
        .publish_blob(data_tag, digest(1), len, bytes);
    harness.step();
    let egui_ctx = harness.ctx.clone();
    harness.state_mut().finish_decode(&egui_ctx);
    assert!(matches!(
        harness.state().body(),
        Body::Image(ImageView::Shown { .. })
    ));
    harness.get_by_label("Open in View").click();
    let sent = frames(&mut harness);
    let [open] = sent.images.as_slice() else {
        panic!("{:?}", sent.images);
    };
    assert_eq!(open.reference, picture);
    assert_eq!(
        (open.title.as_str(), open.media_type.as_str()),
        ("shot.png", "image/png")
    );
    assert!(sent.queries.is_empty() && sent.started.is_empty() && sent.previews.is_empty());
    assert!(matches!(
        harness.state().body(),
        Body::Image(ImageView::Shown { .. })
    ));
}
