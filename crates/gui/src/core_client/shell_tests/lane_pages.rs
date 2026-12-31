//! The lane board's page pictures in the whole window (F2b): the read the board asks for through
//! the dock, how a selection change or a lane leaving ends it at once, and the Web asking for none.
use super::lanes::held_detail;
use super::*;
use workbench_protocol::events::UiEvent;
use workbench_protocol::namespaces::LanesEvent;
use workbench_protocol::namespaces::artifacts::ArtifactRef;

use crate::core_client::connection::html_artifact::{HtmlAction, HtmlReadScope};
use crate::core_client::web_shell::WebShell;

const ROW: &str = "Cover the redirect with tests";

/// A page of the lane's own thread, thr-4, which the lead thr-1 did not open.
fn page() -> ArtifactRef {
    ArtifactRef {
        project: ProjectId::new("proj-1").unwrap(),
        thread: ThreadId::new("thr-4").unwrap(),
        artifact_id: format!("artifact-{}", "02".repeat(16)),
        digest: "02".repeat(32),
    }
}

fn detail() -> serde_json::Value {
    let mut detail = held_detail();
    detail["latest_report"]["artifact_refs"] = json!([{
        "claim": {"kind": "artifact", "id": page().artifact_id},
        "resolution": {"state": "artifact", "metadata": {"reference": page(),
            "title": "page.html", "media_type": "text/html", "byte_len": 11}}}]);
    detail
}

fn click_row(screen: &mut Screen) -> Vec<Action> {
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, ROW)
        .click();
    screen.settle_lanes_with(&detail()).1
}

fn snapshot_reads(actions: &[Action]) -> Vec<(HtmlReadScope, ArtifactRef)> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Html(HtmlAction::Snapshot(scope, artifact)) => Some((*scope, artifact.clone())),
            _ => None,
        })
        .collect()
}

impl Screen {
    fn lane_grant(&self) -> Option<u64> {
        let shared = self.shared.lock().unwrap();
        shared
            .features
            .lanes()
            .expect("the lanes feature")
            .lane_grant(&page().thread)
    }

    fn still_read(&self, scope: HtmlReadScope) -> bool {
        self.shared.lock().unwrap().features.html_live(scope)
    }

    /// The row of `title` pressed in the sidebar, and the one frame that selects it.
    fn select_in_one_frame(&mut self, title: &str) {
        self.harness.get_by_label(title).click();
        self.harness.step();
    }
}

/// The lead's board on the desktop, with a renderer, and lane-4 expanded; the read it asked for.
fn expanded_board() -> (Screen, HtmlReadScope) {
    let mut screen = screen(egui::vec2(1440.0, 1200.0));
    screen.settle();
    screen.browser_online(true);
    screen.harness.run_steps(2);
    shell::focus(
        &mut screen.harness.state_mut().dock,
        CoreTab::Feature(FeatureId::Lanes),
    );
    screen.settle_lanes_with(&detail());
    assert_eq!(screen.lane_grant(), None, "a collapsed lane is not granted");
    let reads = snapshot_reads(&click_row(&mut screen));
    let [(scope, artifact)] = reads.as_slice() else {
        panic!("one snapshot read of the lane's page, got {reads:?}");
    };
    assert_eq!(*artifact, page());
    assert!(screen.still_read(*scope));
    let scope = *scope;
    (screen, scope)
}

// Given: the lead's board on the desktop with a lane expanded, its page being read
// When: another conversation is selected, a late event of the lane arrives before the next pass,
//       and the lead is selected again
// Then: the selection frame alone ends the read and the grant, nothing revives them, and the lane
//       expanded again is read under a later grant
#[test]
fn a_selection_change_ends_the_lanes_grant_in_its_own_frame() {
    let (mut screen, scope) = expanded_board();
    let first = screen.lane_grant().expect("the expanded lane is granted");

    screen.select_in_one_frame("Refactor storage writer");
    assert!(!screen.still_read(scope));
    assert_eq!(screen.lane_grant(), None);
    let lane = serde_json::from_value(detail()["summary"].clone()).unwrap();
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&UiEvent::Lanes(LanesEvent::LaneChanged {
            lane,
            also_for: Vec::new(),
        }));
    assert_eq!(screen.lane_grant(), None, "a late event grants nothing");
    screen.settle_lanes_with(&detail());

    screen.select_in_one_frame("Fix login redirect");
    screen.settle_lanes_with(&detail());
    assert_eq!(
        screen.lane_grant(),
        None,
        "the board starts collapsed again"
    );
    assert!(!screen.still_read(scope));
    let reads = snapshot_reads(&click_row(&mut screen));
    assert!(screen.lane_grant().expect("granted again") > first);
    let [(next, _)] = reads.as_slice() else {
        panic!("one new read, got {reads:?}");
    };
    assert_ne!(*next, scope);
    assert!(screen.still_read(*next));
}

// Given: the lead's board with a lane expanded, its page being read
// When: the lane moves to another lead
// Then: the grant and the read end with the event
#[test]
fn a_lane_leaving_the_lead_ends_its_read() {
    let (screen, scope) = expanded_board();
    let mut moved = detail()["summary"].clone();
    moved["lead_thread_id"] = json!("thr-2");
    moved["management_revision"] = json!("6");
    let moved = serde_json::from_value(moved).unwrap();

    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&UiEvent::Lanes(LanesEvent::LaneChanged {
            lane: moved,
            also_for: vec![ThreadId::new("thr-1").unwrap()],
        }));
    assert_eq!(screen.lane_grant(), None);
    assert!(!screen.still_read(scope));
}

// Given: the lead's board in the Web with the lane expanded
// Then: its page is shown by title and media type only: no picture place, no read and no Open
#[test]
fn the_web_board_asks_for_no_page_picture() {
    for size in [egui::vec2(390.0, 844.0), egui::vec2(1280.0, 900.0)] {
        let mut screen = super::web_shell::web_screen_from(size, WebShell::default(), |_| ());
        screen.settle();
        for hash in ["#/t/thr-1", "#/t/thr-1/lanes"] {
            let shell = screen
                .harness
                .state_mut()
                .web_shell_mut()
                .expect("the Web shell");
            shell.apply_hash(hash);
            screen.harness.run_steps(3);
        }
        screen.settle_lanes_with(&detail());
        let actions = click_row(&mut screen);

        screen.harness.get_by_label("page.html");
        screen.harness.get_by_label("text/html");
        for label in [
            "Loading preview… (page.html)",
            "Preview not available (page.html)",
            "Preview of page.html",
            "Picture shown in its own conversation",
            "Open page.html",
        ] {
            assert!(screen.harness.query_by_label(label).is_none(), "{label}");
        }
        assert!(snapshot_reads(&actions).is_empty());
    }
}
