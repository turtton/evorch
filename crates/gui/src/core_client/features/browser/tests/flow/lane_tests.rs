//! Pictures of a lane's pages for the lead board (F2b): one capture under a grant, checked from
//! the read to the picture kept, and apart from the conversation's.
use super::*;
use crate::core_client::card_snapshots::{CardView, Holder, MAX_PICTURES};
use egui::{Color32, ColorImage};

const LANE: &str = "lt";

fn lead() -> ThreadId {
    ThreadId::new("t").unwrap()
}

fn page(n: u64) -> ArtifactRef {
    ArtifactRef {
        thread: ThreadId::new(LANE).unwrap(),
        ..artifact(n)
    }
}

fn serving() -> Option<(ProjectId, ThreadId)> {
    Some((ProjectId::new("p").unwrap(), lead()))
}

impl Comp {
    /// The window shows the lead and the board has the lane expanded.
    fn expand_lane(&mut self) {
        let mut grants = self.grants.lock();
        grants.follow(serving());
        grants.publish(
            &serving(),
            [ThreadId::new(LANE).unwrap()].into_iter().collect(),
        );
    }

    fn collapse_lane(&mut self) {
        self.grants.lock().publish(&serving(), Default::default());
    }

    fn lane_page(&self, n: u64) -> LanePage {
        let grant = self
            .grants
            .lock()
            .grant(
                &ProjectId::new("p").unwrap(),
                &lead(),
                &ThreadId::new(LANE).unwrap(),
            )
            .expect("the lane is granted");
        LanePage {
            lead: lead(),
            grant,
            artifact: page(n),
        }
    }

    /// The board draws these pages in view from now on.
    fn draws(&mut self, pages: Vec<LanePage>) {
        self.harness.state_mut().lane_pages = Some(pages);
    }

    fn picture_of(&self, holder: &Holder, artifact: &ArtifactRef) -> bool {
        matches!(
            self.board().view_for(holder, &self.harness.ctx, artifact),
            CardView::Picture(_)
        )
    }

    fn cancelled(&self, scope: HtmlReadScope) -> bool {
        self.html
            .iter()
            .any(|action| matches!(action, HtmlAction::Cancel(cancel) if *cancel == scope))
    }

    fn busy(&self) -> bool {
        self.with(|f| f.snapshots.busy())
    }

    /// Delivers the held read of the snapshot.
    fn deliver(&mut self) {
        let (scope, artifact) = self.snap.held.pop().expect("a held read");
        self.harness
            .state_mut()
            .features
            .html_read(scope, Ok((artifact, PAGE.as_bytes().to_vec())));
    }
}

fn red() -> ColorImage {
    ColorImage::filled([8, 4], Color32::RED)
}

// Given: a page of a lane's thread that the conversation also shows, which the conversation's
//        cards cannot have pictured
// When: the lead board draws it under its grant
// Then: it is read and captured for the board only; the conversation's card stays without a
//       picture
#[test]
fn a_lanes_page_is_pictured_for_the_board_and_not_for_the_conversation() {
    let mut comp = Comp::new();
    comp.want(&[page(1)]);
    comp.pump();
    assert!(matches!(
        comp.board().view(&comp.harness.ctx, &page(1)),
        CardView::Unavailable
    ));
    comp.expand_lane();
    let lane = comp.lane_page(1);
    comp.draws(vec![lane.clone()]);
    comp.pump();
    comp.settle_until(|c| c.picture_of(&lane.holder(), &page(1)));

    assert_eq!(comp.snapshot_reads(), 1);
    assert!(matches!(
        comp.board().view(&comp.harness.ctx, &page(1)),
        CardView::Unavailable
    ));
    assert_eq!(comp.board().pictures(), 1);
}

// Given: a page pictured for the board
// When: the conversation's card asks for it
// Then: the board's picture is never shown to it
#[test]
fn the_boards_picture_never_reaches_the_conversations_card() {
    let mut comp = Comp::new();
    comp.expand_lane();
    let lane = comp.lane_page(1);
    comp.draws(vec![lane.clone()]);
    comp.pump();
    comp.settle_until(|c| c.picture_of(&lane.holder(), &page(1)));

    assert!(!comp.board().known(&page(1)));
    comp.want(&[page(1)]);
    comp.pump();
    assert!(matches!(
        comp.board().view(&comp.harness.ctx, &page(1)),
        CardView::Unavailable
    ));
    assert_eq!(comp.snapshot_reads(), 1);
}

// Given: a lane's page whose read is on its way
// When: the row is collapsed
// Then: the read is cancelled, no tab is opened and nothing is kept
#[test]
fn a_collapse_while_reading_cancels_the_read() {
    let mut comp = Comp::new();
    comp.snap.hold_read = true;
    comp.expand_lane();
    let lane = comp.lane_page(1);
    comp.draws(vec![lane.clone()]);
    comp.pump();
    let (scope, _) = comp.snap.held[0].clone();
    assert!(comp.harness.state().features.html_live(scope));

    comp.collapse_lane();
    assert!(!comp.harness.state().features.html_live(scope));
    comp.draws(Vec::new());
    comp.pump();
    assert!(comp.cancelled(scope));
    assert!(!comp.busy());
    assert!(comp.snap.tabs.is_empty());
    assert!(!comp.board().known_for(&lane.holder(), &page(1)));
}

// Given: a lane's page being captured by the helper
// When: the row is collapsed
// Then: the tab is closed and nothing is kept, also when the answer comes later
#[test]
fn a_collapse_while_capturing_closes_the_tab() {
    let mut comp = Comp::new();
    comp.snap.hold_snapshot = true;
    comp.expand_lane();
    let lane = comp.lane_page(1);
    comp.draws(vec![lane.clone()]);
    comp.pump();
    assert_eq!(comp.snap.tabs.len(), 1);
    assert!(comp.board().known_for(&lane.holder(), &page(1)));
    let closed = comp.snap.closed;

    comp.collapse_lane();
    comp.draws(Vec::new());
    comp.pump();
    assert_eq!(comp.snap.closed, closed + 1);
    assert!(!comp.busy());
    assert!(!comp.board().known_for(&lane.holder(), &page(1)));
}

// Given: a lane's page whose capture is being reduced
// When: the row is collapsed before the result is taken
// Then: the result is discarded
#[test]
fn a_collapse_while_reducing_discards_the_picture() {
    let mut comp = Comp::new();
    comp.snap.hold_snapshot = true;
    comp.expand_lane();
    let lane = comp.lane_page(1);
    comp.draws(vec![lane.clone()]);
    comp.pump();
    let tab = comp.snap.tabs[0];
    comp.with(|f| {
        f.test_preview()
            .unwrap()
            .answer_snapshot(tab, Ok(png(8, 4)))
    });
    comp.harness.step();
    comp.snap.woken.as_ref().unwrap().recv().unwrap();

    comp.collapse_lane();
    comp.draws(Vec::new());
    comp.pump();
    assert!(!comp.busy());
    assert!(!comp.board().known_for(&lane.holder(), &page(1)));
    assert_eq!(comp.board().pictures(), 0);
}

// Given: a lane's page being captured
// When: its lane is collapsed and expanded again before the next turn
// Then: the earlier capture is discarded by its number and the page is captured anew
#[test]
fn a_new_grant_during_the_capture_drops_it_and_captures_again() {
    let mut comp = Comp::new();
    comp.snap.hold_snapshot = true;
    comp.expand_lane();
    let first = comp.lane_page(1);
    comp.draws(vec![first.clone()]);
    comp.pump();

    comp.collapse_lane();
    comp.expand_lane();
    let second = comp.lane_page(1);
    assert!(second.grant > first.grant);
    comp.snap.hold_snapshot = false;
    comp.draws(vec![second.clone()]);
    comp.pump();
    comp.settle_until(|c| c.picture_of(&second.holder(), &page(1)));

    assert_eq!(comp.snapshot_reads(), 2);
    assert!(!comp.board().known_for(&first.holder(), &page(1)));
}

// Given: a finished picture of a lane's page
// When: the lane is collapsed and expanded again before the next turn
// Then: the new grant has no picture yet; the turn drops the earlier one and captures again
#[test]
fn a_new_grant_never_reuses_an_earlier_picture() {
    let mut comp = Comp::new();
    comp.expand_lane();
    let first = comp.lane_page(1);
    comp.draws(vec![first.clone()]);
    comp.pump();
    comp.settle_until(|c| c.picture_of(&first.holder(), &page(1)));

    comp.collapse_lane();
    comp.expand_lane();
    let second = comp.lane_page(1);
    assert!(matches!(
        comp.board()
            .view_for(&second.holder(), &comp.harness.ctx, &page(1)),
        CardView::NotTaken
    ));
    comp.draws(vec![second.clone()]);
    comp.pump();
    comp.settle_until(|c| c.picture_of(&second.holder(), &page(1)));
    assert!(!comp.board().known_for(&first.holder(), &page(1)));
    assert_eq!(comp.snapshot_reads(), 2);
}

// Given: a lane's page whose read is asked for but not yet registered by the connection
// When: the grant ends
// Then: the connection will not register it, the next turn cancels it and frees the turn, and
//       a later live page is captured
#[test]
fn a_read_revoked_while_queued_is_never_live_and_gives_up_its_turn() {
    let mut comp = Comp::new();
    comp.snap.hold_read = true;
    comp.expand_lane();
    let first = comp.lane_page(1);
    comp.draws(vec![first]);
    comp.pump();
    let (scope, _) = comp.snap.held.pop().unwrap();
    comp.collapse_lane();
    assert!(!comp.harness.state().features.html_live(scope));

    comp.expand_lane();
    let next = comp.lane_page(2);
    comp.snap.hold_read = false;
    comp.draws(vec![next.clone()]);
    comp.pump();
    assert!(comp.cancelled(scope));
    comp.settle_until(|c| c.picture_of(&next.holder(), &page(2)));
}

// Given: a lane's page whose read is on its way
// When: it goes out of view before the page arrives, then comes back
// Then: nothing is opened for it, and it is captured once it is in view again
#[test]
fn a_page_out_of_view_at_arrival_is_dropped_and_taken_again_later() {
    let mut comp = Comp::new();
    comp.snap.hold_read = true;
    comp.expand_lane();
    let lane = comp.lane_page(1);
    comp.draws(vec![lane.clone()]);
    comp.pump();

    comp.draws(Vec::new());
    comp.deliver();
    comp.pump();
    assert!(comp.snap.tabs.is_empty());
    assert!(!comp.busy());
    assert!(!comp.board().known_for(&lane.holder(), &page(1)));

    comp.snap.hold_read = false;
    comp.draws(vec![lane.clone()]);
    comp.pump();
    comp.settle_until(|c| c.picture_of(&lane.holder(), &page(1)));
    assert_eq!(comp.snapshot_reads(), 2);
}

// Given: sixteen pictures of the frame just drawn, and a lane's page whose picture therefore
//        found no place
// When: only the board's pages change
// Then: the page is asked for again, and not while the set stays
#[test]
fn a_change_of_the_boards_pages_alone_releases_a_deferred_page() {
    let mut comp = Comp::new();
    comp.expand_lane();
    let lane = comp.lane_page(1);
    let held: Vec<ArtifactRef> = (100..100 + MAX_PICTURES as u64).map(artifact).collect();
    for picture in &held {
        assert!(comp.board().ready(picture, red(), &[]));
    }
    let confirm = |comp: &mut Comp, pages: &[LanePage]| {
        let board = comp.board();
        comp.harness
            .state_mut()
            .features
            .confirm_pictures(&board, &held, pages)
    };
    confirm(&mut comp, std::slice::from_ref(&lane));
    comp.draws(vec![lane.clone()]);
    comp.pump();
    comp.settle_until(|c| !c.busy() && c.snapshot_reads() == 1);
    assert!(
        !comp.board().known_for(&lane.holder(), &page(1)),
        "deferred"
    );

    assert!(!confirm(&mut comp, std::slice::from_ref(&lane)));
    comp.pump();
    assert_eq!(comp.snapshot_reads(), 1);

    let other = LanePage {
        artifact: page(2),
        ..lane.clone()
    };
    assert!(confirm(&mut comp, &[lane.clone(), other]));
    comp.pump();
    assert_eq!(comp.snapshot_reads(), 2);
}

// Given: sixteen pictures of the frame just drawn, one of them a lane's, whose grant then ends
// When: a pass begins, in the dock or minimized, before anything else
// Then: that picture is gone and a picture of the conversation finds a place
#[test]
fn a_pass_drops_revoked_pictures_before_anything_takes_a_place() {
    for minimized in [false, true] {
        let mut comp = Comp::new();
        comp.expand_lane();
        let lane = comp.lane_page(1);
        let held: Vec<ArtifactRef> = (100..99 + MAX_PICTURES as u64).map(artifact).collect();
        for picture in &held {
            assert!(comp.board().ready(picture, red(), &[]));
        }
        assert!(comp.board().ready_for(&lane.holder(), &page(1), red(), &[]));
        let board = comp.board();
        let state = comp.harness.state_mut();
        state
            .features
            .confirm_pictures(&board, &held, std::slice::from_ref(&lane));
        assert!(
            !board.ready(&artifact(1), red(), &[]),
            "every place is held"
        );

        comp.collapse_lane();
        let state = comp.harness.state_mut();
        let view = FeatureView {
            reads_held: false,
            connected: true,
            capabilities: &CAPS,
            cache: &state.cache,
            selection: &state.selection,
        };
        if minimized {
            state.features.maintain_minimized(view);
        } else {
            drop(state.features.begin_dock_pass(false, view));
        }
        assert!(!board.known_for(&lane.holder(), &page(1)));
        assert!(board.ready(&artifact(1), red(), &[]));
        assert_eq!(board.pictures(), MAX_PICTURES);
    }
}
