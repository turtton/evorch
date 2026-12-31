//! A page asked for in the default app, as the window drives it: the real dock pass, the
//! connection's side played by hand (a read is answered when the test says so) and the system
//! played by a recorder. Completion is awaited on the recorder's channel, never by sleeping.
use std::collections::HashMap;

use super::*;
use crate::core_client::{
    features::data::{Blob, DataKey, DataNotice, DataPayload, DataRequest, DataSource},
    transcript::artifacts::OpenArtifact,
};
use workbench_protocol::namespaces::browser::data::{BlobSource, BlobStart, MediaType};

const CAPS: [Capability; 2] = [Capability::Queries, Capability::Commands];
const PAGE: &str = "<!doctype html><p>asked for</p>";

struct State {
    features: Features,
    cache: Cache,
    selection: Selection,
    connected: bool,
    frames: Vec<FeatureFrame>,
}

fn selection(thread: &str) -> Selection {
    Selection {
        project: Some(ProjectId::new("p").unwrap()),
        thread: Some(ThreadId::new(thread).unwrap()),
    }
}

fn artifact(thread: &str, n: u64) -> ArtifactRef {
    ArtifactRef {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new(thread).unwrap(),
        artifact_id: format!("artifact-{n:032x}"),
        digest: "a".repeat(64),
    }
}

fn open(thread: &str, n: u64) -> OpenArtifact {
    OpenArtifact {
        reference: artifact(thread, n),
        title: format!("page {n}"),
        media_type: "text/html".to_owned(),
    }
}

fn image_open(thread: &str, n: u64) -> OpenArtifact {
    OpenArtifact {
        title: format!("image {n}"),
        media_type: "image/png".to_owned(),
        ..open(thread, n)
    }
}

struct Rig {
    harness: Harness<'static, State>,
    pages: std::sync::mpsc::Receiver<Vec<u8>>,
    dir: tempfile::TempDir,
    /// The reads the connection was asked to start, not yet answered.
    reads: Vec<(HtmlReadScope, ArtifactRef)>,
    cancels: Vec<HtmlReadScope>,
    /// The data requests the connection was asked to start, with the slot claimed for each.
    started: Vec<(u64, DataSource)>,
    keys: HashMap<u64, DataKey>,
    /// The data requests that were cancelled, in order.
    cancelled: Vec<u64>,
}

impl Rig {
    fn new() -> Self {
        let mut browser = BrowserFeature::default();
        let dir = tempfile::tempdir().unwrap();
        let pages = browser.use_test_portal(dir.path());
        Feature::reset(&mut browser);
        let state = State {
            features: Features {
                grants: Default::default(),
                features: vec![Box::new(browser)],
                data: DataInbox::default(),
                selection: None,
                expanded: Default::default(),
                pins: Default::default(),
            },
            cache: Cache::default(),
            selection: selection("t"),
            connected: true,
            frames: Vec::new(),
        };
        let harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(320.0, 240.0))
            .build_ui_state(
                |ui, st: &mut State| {
                    let view = FeatureView {
                        reads_held: false,
                        connected: st.connected,
                        capabilities: &CAPS,
                        cache: &st.cache,
                        selection: &st.selection,
                    };
                    let mut pass = st.features.begin_dock_pass(false, view);
                    pass.render_tab(FeatureId::Browser, ui);
                    st.frames.push(pass.finish(ui));
                },
                state,
            );
        let mut rig = Self {
            harness,
            pages,
            dir,
            reads: Vec::new(),
            cancels: Vec::new(),
            started: Vec::new(),
            keys: HashMap::new(),
            cancelled: Vec::new(),
        };
        rig.pass();
        rig.pass();
        rig
    }

    /// One composition pass; the connection's actions of the passes so far are taken in.
    fn pass(&mut self) {
        self.harness.run_steps(1);
        for frame in std::mem::take(&mut self.harness.state_mut().frames) {
            for action in frame.data {
                let features = &mut self.harness.state_mut().features;
                match &action.request {
                    DataRequest::Start(source) => {
                        let key = features.data.claim(&action, source.clone()).expect("claim");
                        self.keys.insert(action.tag, key);
                        self.started.push((action.tag, source.clone()));
                    }
                    DataRequest::Cancel => {
                        self.keys.remove(&action.tag);
                        if features.data.remove(FeatureId::Browser, action.tag) {
                            self.cancelled.push(action.tag);
                            features.data_notice(
                                FeatureId::Browser,
                                action.tag,
                                DataNotice::Cancelled,
                            );
                        }
                    }
                }
            }
            for action in frame.html {
                match action {
                    HtmlAction::Read(scope, artifact) | HtmlAction::Snapshot(scope, artifact) => {
                        self.reads.push((scope, artifact));
                    }
                    HtmlAction::Cancel(scope) => self.cancels.push(scope),
                }
            }
        }
    }

    fn request(&mut self, open: OpenArtifact) -> Result<(), String> {
        let ctx = self.harness.ctx.clone();
        let state = self.harness.state_mut();
        state
            .features
            .request_external(open, &ctx, state.connected, &CAPS)
    }

    fn browser<T>(&mut self, f: impl FnOnce(&mut BrowserFeature) -> T) -> T {
        f(self
            .harness
            .state_mut()
            .features
            .browser_mut()
            .expect("the browser feature"))
    }

    /// The oldest read that was asked for is answered with the page.
    fn answer(&mut self) {
        let (scope, artifact) = self.reads.remove(0);
        self.harness
            .state_mut()
            .features
            .html_read(scope, Ok((artifact, PAGE.as_bytes().to_vec())));
    }

    /// The core's blob for the data request `tag` (with the digest and length it must have),
    /// and its signal.
    fn publish(&mut self, tag: u64, of: &ArtifactRef, media: MediaType, bytes: Vec<u8>) -> bool {
        let start = BlobStart {
            core_epoch: 1,
            transfer_id: 1,
            source: BlobSource::Artifact,
            media_type: media,
            total_bytes: bytes.len() as u64,
            digest: BlobStart::artifact_digest(&of.digest).unwrap(),
        };
        let key = self.keys[&tag];
        let state = self.harness.state_mut();
        let taken = state
            .features
            .data
            .publish(key, DataPayload::Blob(Blob { start, bytes }));
        state
            .features
            .data_notice(FeatureId::Browser, tag, DataNotice::Ready);
        taken
    }

    /// The files made for the system, by name.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn notes(&mut self) -> Vec<String> {
        let state = self.harness.state_mut();
        std::iter::from_fn(|| state.features.take_external_notice().map(|(note, _)| note)).collect()
    }
}

// Given: a page of another conversation than the selected one (a lane's card in the Subagents
//        tab), and a pane read that holds the connection's reader
// Then: the request waits for the reader, reads that page when it is free (whatever is
//       selected), and the verified page reaches the system once
#[test]
fn a_request_reads_its_own_page_when_the_reader_is_free_and_hands_it_over_once() {
    let mut rig = Rig::new();
    rig.browser(|browser| browser.open_preview(artifact("t", 1)));
    rig.pass();
    rig.pass();
    assert_eq!(rig.reads.len(), 1, "the pane's read holds the reader");

    rig.request(open("lane", 2)).unwrap();
    rig.pass();
    rig.pass();
    assert_eq!(
        rig.reads.len(),
        1,
        "it waits: only the pane's read was asked"
    );

    rig.answer();
    rig.pass();
    rig.pass();
    assert_eq!(rig.reads.len(), 1);
    assert_eq!(rig.reads[0].1, artifact("lane", 2));
    assert_eq!(rig.reads[0].0.kind, HtmlReadKind::PaneOpen);
    rig.answer();
    assert_eq!(rig.pages.recv().unwrap(), PAGE.as_bytes());
    rig.pass();
    assert!(rig.reads.is_empty(), "nothing is read again");
    assert!(rig.notes().is_empty());
    assert!(rig.pages.try_recv().is_err(), "once");
}

// Given: a request that waits for the reader, or whose page is being read
// When: a new snapshot, a disconnect or another conversation ends the session it was made in
// Then: it ends with one note, the page that arrives later reaches no one, and the next request
//       is served
#[test]
fn a_request_ends_with_one_note_when_its_session_changes_before_the_hand_over() {
    type Change = fn(&mut Rig);
    let changes: [(&str, Change); 3] = [
        ("snapshot", |rig| {
            rig.harness
                .state_mut()
                .features
                .begin_session(&[], Vec::new());
        }),
        ("disconnect", |rig| {
            rig.harness.state_mut().features.disconnected();
            rig.harness.state_mut().connected = false;
        }),
        ("selection", |rig| {
            rig.harness.state_mut().selection = selection("other")
        }),
    ];
    for (name, change) in changes {
        for reading in [false, true] {
            let mut rig = Rig::new();
            if !reading {
                // The reader is held by a pane's read, so the request is still waiting.
                rig.browser(|browser| browser.open_preview(artifact("t", 1)));
                rig.pass();
                rig.pass();
            }
            rig.request(open("t", 2)).unwrap();
            rig.pass();
            rig.pass();
            assert_eq!(rig.reads.len(), 1, "{name}");
            let asked = if reading { 2 } else { 1 };
            assert_eq!(
                rig.reads[0].1,
                artifact("t", asked),
                "{name}: waiting or reading"
            );
            change(&mut rig);
            rig.pass();
            rig.pass();
            let notes = rig.notes();
            assert_eq!(notes.len(), 1, "{name} reading={reading}: {notes:?}");
            if name == "selection" && reading {
                assert_eq!(rig.cancels.len(), 1, "the read in flight is cancelled");
            }
            // What the connection answers late is nobody's.
            while !rig.reads.is_empty() {
                rig.answer();
            }
            rig.pass();
            assert!(rig.notes().is_empty(), "{name}");
            assert!(
                rig.pages.try_recv().is_err(),
                "{name}: nothing was handed over"
            );
        }
    }
}

// Given: a window that is not connected
// Then: a request is declined with its words and nothing waits
#[test]
fn a_request_is_declined_while_not_connected() {
    let mut rig = Rig::new();
    rig.harness.state_mut().features.disconnected();
    rig.harness.state_mut().connected = false;
    rig.pass();
    assert!(rig.request(open("t", 1)).is_err());
    assert!(rig.browser(|browser| browser.external.waiting().is_none()));
}

// Given: a request being read
// When: a second is made
// Then: it is declined, the first goes on and nothing is read twice
#[test]
fn a_second_request_is_declined_while_the_first_is_not_handed_over() {
    let mut rig = Rig::new();
    rig.request(open("t", 1)).unwrap();
    assert!(rig.request(open("t", 2)).is_err());
    rig.pass();
    rig.pass();
    assert!(rig.request(open("t", 2)).is_err());
    assert_eq!(rig.reads.len(), 1);
    rig.answer();
    assert_eq!(rig.pages.recv().unwrap(), PAGE.as_bytes());
    rig.request(open("t", 2)).unwrap();
}

// Given: a pane read that holds the connection's page reader, and an image of another
//        conversation asked for in the default app
// Then: the image does not wait for the reader: it is read by reference at once on a tag of its
//       own, the pane's page read is not touched, its slot is released when its bytes are taken,
//       and the verified image reaches the system once in a `.png` file
#[test]
fn an_image_is_read_by_reference_without_the_page_reader_and_handed_over_once() {
    let mut rig = Rig::new();
    rig.browser(|browser| browser.open_preview(artifact("t", 1)));
    rig.pass();
    rig.pass();
    assert_eq!(rig.reads.len(), 1, "the pane's read holds the reader");

    let asked = image_open("lane", 2);
    rig.request(asked.clone()).unwrap();
    rig.pass();
    rig.pass();
    let [(tag, DataSource::Artifact(reference))] = rig.started.as_slice() else {
        panic!("one artifact read was started: {:?}", rig.started);
    };
    let tag = *tag;
    assert_eq!(*reference, asked.reference);
    assert!(
        (1 << 62..1 << 63).contains(&tag),
        "the tag is the external range's: {tag:#x}"
    );
    assert_eq!(rig.reads.len(), 1, "no page is read for the image");
    assert!(
        rig.cancelled.is_empty(),
        "the slot is held until its bytes arrive"
    );

    let bytes = png(3, 3);
    assert!(rig.publish(tag, &asked.reference, MediaType::Png, bytes.clone()));
    rig.pass();
    rig.pass();
    assert_eq!(rig.pages.recv().unwrap(), bytes);
    assert_eq!(
        rig.cancelled,
        [tag],
        "the slot is released when its bytes are taken"
    );
    let files = rig.files();
    assert!(
        matches!(files.as_slice(), [only] if only.ends_with(".png")),
        "{files:?}"
    );
    assert!(rig.notes().is_empty());
    assert_eq!(rig.started.len(), 1, "nothing is read again");
    assert!(rig.pages.try_recv().is_err(), "once");

    // The next image is another request on a tag that was not used before.
    rig.request(image_open("lane", 3)).unwrap();
    rig.pass();
    assert!(matches!(rig.started.as_slice(), [_, (second, _)] if *second != tag));
}

// Given: an image being received
// When: a new snapshot, a disconnect or another conversation ends the session it was asked in
// Then: it ends with one note; only a change of conversation cancels the data request (the
//       others void it); what the connection publishes later reaches no one
#[test]
fn an_image_request_ends_with_one_note_when_its_session_changes_before_the_hand_over() {
    type Change = fn(&mut Rig);
    let changes: [(&str, Change); 3] = [
        ("snapshot", |rig| {
            rig.harness
                .state_mut()
                .features
                .begin_session(&[], Vec::new());
        }),
        ("disconnect", |rig| {
            rig.harness.state_mut().features.disconnected();
            rig.harness.state_mut().connected = false;
        }),
        ("selection", |rig| {
            rig.harness.state_mut().selection = selection("other")
        }),
    ];
    for (name, change) in changes {
        let mut rig = Rig::new();
        let asked = image_open("t", 1);
        rig.request(asked.clone()).unwrap();
        rig.pass();
        rig.pass();
        let tag = rig.started[0].0;
        change(&mut rig);
        rig.pass();
        rig.pass();
        let notes = rig.notes();
        assert_eq!(notes.len(), 1, "{name}: {notes:?}");
        assert_eq!(
            rig.cancelled,
            if name == "selection" {
                vec![tag]
            } else {
                Vec::new()
            },
            "{name}"
        );
        if rig.keys.contains_key(&tag) {
            // A slot that is still there may take the bytes; nobody reads them.
            rig.publish(tag, &asked.reference, MediaType::Png, png(2, 2));
        }
        rig.pass();
        assert!(rig.notes().is_empty(), "{name}");
        assert!(
            rig.pages.try_recv().is_err(),
            "{name}: nothing was handed over"
        );
        assert!(rig.files().is_empty(), "{name}");
    }
}

// Given: an image being received
// Then: the data signals of the pane's image tabs and of the agents' observation are not its own
#[test]
fn the_signals_of_other_data_requests_do_not_reach_the_image_request() {
    let mut rig = Rig::new();
    rig.request(image_open("t", 1)).unwrap();
    rig.pass();
    rig.pass();
    let tag = rig.started[0].0;
    rig.browser(|browser| {
        Feature::data(browser, 1, DataNotice::Cancelled);
        Feature::data(browser, observation::TAG_BASE + 1, DataNotice::Cancelled);
    });
    assert_eq!(
        rig.browser(|browser| browser.external.receiving_tag()),
        Some(tag)
    );
    assert!(rig.notes().is_empty());
    rig.browser(|browser| Feature::data(browser, tag, DataNotice::Cancelled));
    assert_eq!(rig.notes().len(), 1, "its own tag ends it");
}
