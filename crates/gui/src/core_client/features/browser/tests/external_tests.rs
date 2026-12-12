//! A page asked for in the default app, as the window drives it: the real dock pass, the
//! connection's side played by hand (a read is answered when the test says so) and the system
//! played by a recorder. Completion is awaited on the recorder's channel, never by sleeping.
use super::*;
use crate::core_client::transcript::artifacts::OpenArtifact;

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

struct Rig {
    harness: Harness<'static, State>,
    pages: std::sync::mpsc::Receiver<String>,
    _dir: tempfile::TempDir,
    /// The reads the connection was asked to start, not yet answered.
    reads: Vec<(HtmlReadScope, ArtifactRef)>,
    cancels: Vec<HtmlReadScope>,
}

impl Rig {
    fn new() -> Self {
        let mut browser = BrowserFeature::default();
        let dir = tempfile::tempdir().unwrap();
        let pages = browser.use_test_portal(dir.path());
        Feature::reset(&mut browser);
        let state = State {
            features: Features {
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
            _dir: dir,
            reads: Vec::new(),
            cancels: Vec::new(),
        };
        rig.pass();
        rig.pass();
        rig
    }

    /// One composition pass; the connection's actions of the passes so far are taken in.
    fn pass(&mut self) {
        self.harness.run_steps(1);
        for frame in std::mem::take(&mut self.harness.state_mut().frames) {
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
    assert_eq!(rig.pages.recv().unwrap(), PAGE);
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
    assert_eq!(rig.pages.recv().unwrap(), PAGE);
    rig.request(open("t", 2)).unwrap();
}
