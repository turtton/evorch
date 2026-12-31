//! The pages of a lane's own thread on the board (F2b): which rows ask for a picture of which
//! reference under which grant, and the picture opened in place.
use super::*;
use crate::core_client::card_snapshots::Holder;
use crate::core_client::features::lanes::grants::{LanePage, SharedGrants};
use crate::core_client::ref_chips::CardCandidate;
use egui_kittest::Harness;
use workbench_protocol::ids::ProjectId;
use workbench_protocol::namespaces::artifacts::ArtifactRef;

fn reference(thread: &str, n: u64) -> ArtifactRef {
    ArtifactRef {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new(thread).unwrap(),
        artifact_id: format!("artifact-{n:032x}"),
        digest: "a".repeat(64),
    }
}

fn shown(thread: &str, n: u64, title: &str, media_type: &str) -> Value {
    let reference = reference(thread, n);
    json!({"claim": {"kind": "artifact", "id": reference.artifact_id},
        "resolution": {"state": "artifact", "metadata": {
            "reference": reference, "title": title, "media_type": media_type, "byte_len": 1}}})
}

fn page_of(thread: &str, n: u64) -> Value {
    shown(thread, n, &format!("page-{n}.html"), "text/html")
}

/// A claim taller than the window: what follows it is out of view.
fn tall() -> Value {
    json!({"claim": {"kind": "text", "text": "line\n".repeat(400)}})
}

/// Draws and answers until the board asks for nothing more; each lane's detail has the refs
/// `of` names for it.
fn serve(screen: &mut Harness<'_, Screen>, rows: &[&str], of: &[(&str, Vec<Value>)]) {
    loop {
        screen.run_steps(4);
        let actions = std::mem::take(&mut screen.state_mut().frame.actions);
        if actions.is_empty() {
            return;
        }
        for action in actions {
            let FeatureRequest::Query(query) = &action.request else {
                continue;
            };
            let reply = match query {
                Query::Lanes(LanesQuery::ListLanes(list)) if !list.detached => Some(lanes(
                    rows.iter().map(|id| summary(id, "attached", 3)).collect(),
                )),
                Query::Lanes(LanesQuery::ListLanes(_)) => Some(lanes(Vec::new())),
                Query::Lanes(LanesQuery::GetLane { lane_id }) => {
                    let refs = of
                        .iter()
                        .find(|(lane, _)| *lane == lane_id.as_str())
                        .map(|(_, refs)| refs.clone())
                        .unwrap_or_default();
                    Some(query_reply(
                        json!({"type": "lanes", "payload": {"type": "lane", "payload": {
                        "summary": summary(lane_id.as_str(), "attached", 3),
                        "latest_report": {"seq": "4", "status": "working", "summary": "done",
                            "needs_human": false, "management_revision": "3",
                            "brief_revision": "2", "artifact_refs": refs, "created_at": "1"},
                        "delivery": {"held": false, "pending_count": 0}, "attention": []}}}),
                    ))
                }
                Query::Execution(ExecutionQuery::ListRunDetails(_)) => {
                    Some(roots(vec!["run-lead"]))
                }
                _ => board_reply(&action),
            };
            if let Some(reply) = reply {
                screen.state_mut().feature.reply(action.tag, reply);
            }
        }
    }
}

/// The board of the lead `lead` with `rows`, served under `grants`.
fn board(
    grants: &SharedGrants,
    rows: &[&str],
    of: &[(&str, Vec<Value>)],
) -> Harness<'static, Screen> {
    let feature = LanesFeature::with_grants(grants.clone());
    let mut screen = screen(Box::new(feature), Some("lead"));
    screen.state_mut().in_pane = true;
    let lead = serde_json::from_value(json!({"id": "lead", "project": "p", "title": "lead",
        "state": "idle", "revision": "1", "updated_at": "1"}))
    .unwrap();
    screen.state_mut().cache.threads.insert("lead".into(), lead);
    screen.set_size(egui::vec2(900.0, 2400.0));
    serve(&mut screen, rows, of);
    screen
}

/// The window's selection shows the lead, as the real window tells the ledger.
fn follow_lead(grants: &SharedGrants) {
    grants.lock().follow(Some((
        ProjectId::new("p").unwrap(),
        ThreadId::new("lead").unwrap(),
    )));
}

fn expand(screen: &mut Harness<'_, Screen>, rows: &[&str], of: &[(&str, Vec<Value>)], lane: &str) {
    screen
        .get_by_role_and_label(Role::Button, &format!("objective {lane}"))
        .click();
    serve(screen, rows, of);
}

/// The lane pages and the card candidates of the next frame alone.
fn frame(screen: &mut Harness<'_, Screen>) -> (Vec<LanePage>, Vec<CardCandidate>) {
    screen.state_mut().frame.lane_pages.clear();
    screen.state_mut().frame.cards.clear();
    screen.step();
    let frame = &screen.state().frame;
    (frame.lane_pages.clone(), frame.cards.clone())
}

fn grant_of(grants: &SharedGrants, lane: &str) -> Option<u64> {
    grants.lock().grant(
        &ProjectId::new("p").unwrap(),
        &ThreadId::new("lead").unwrap(),
        &ThreadId::new(format!("thread-{lane}")).unwrap(),
    )
}

fn lane_page(grants: &SharedGrants, lane: &str, n: u64) -> LanePage {
    LanePage {
        lead: ThreadId::new("lead").unwrap(),
        grant: grant_of(grants, lane).expect("the lane is granted"),
        artifact: reference(&format!("thread-{lane}"), n),
    }
}

// Given: three lanes, of which a and b are expanded; a's report names three pages and an image
//        of its own thread and a page of another; b's report two pages in view and one below
// Then: the rows ask for exactly the pages of their own thread in view, each under its own
//       grant; the other thread's page stays in its own conversation, the image is a card of the
//       conversation's kind, and no page card is asked for
#[test]
fn each_expanded_row_asks_for_the_pages_of_its_own_thread_in_view_under_its_grant() {
    let grants = SharedGrants::default();
    follow_lead(&grants);
    let rows = ["a", "b", "w"];
    let of = [
        (
            "a",
            vec![
                page_of("thread-a", 1),
                page_of("thread-a", 2),
                page_of("thread-a", 3),
                page_of("thread-z", 4),
                shown("thread-a", 5, "shot.png", "image/png"),
            ],
        ),
        (
            "b",
            vec![
                page_of("thread-b", 6),
                page_of("thread-b", 7),
                tall(),
                page_of("thread-b", 8),
            ],
        ),
    ];
    let mut screen = board(&grants, &rows, &of);
    let (pages, _) = frame(&mut screen);
    assert!(pages.is_empty(), "a collapsed row asks for nothing");

    expand(&mut screen, &rows, &of, "a");
    expand(&mut screen, &rows, &of, "b");
    let (pages, cards) = frame(&mut screen);
    let expected = [
        lane_page(&grants, "a", 1),
        lane_page(&grants, "a", 2),
        lane_page(&grants, "a", 3),
        lane_page(&grants, "b", 6),
        lane_page(&grants, "b", 7),
    ];
    assert_eq!(pages, expected);
    assert_ne!(grant_of(&grants, "a"), grant_of(&grants, "b"));
    assert_eq!(grant_of(&grants, "w"), None);
    assert_eq!(
        cards,
        [CardCandidate::Image(reference("thread-a", 5))],
        "no page card and no lane page of another thread"
    );
    screen.get_by_label("Picture shown in its own conversation");
    assert!(screen.query_by_label("Open page-1.html").is_none());

    expand(&mut screen, &rows, &of, "a");
    assert_eq!(grant_of(&grants, "a"), None, "collapsed");
    let (pages, _) = frame(&mut screen);
    assert_eq!(pages, expected[3..]);
}

// Given: an expanded row whose report names a page of its lane's thread, while the window's
//        selection was never told to the ledger
// Then: the row asks for nothing and the page stays in its own conversation
#[test]
fn without_a_served_lead_no_row_asks_for_a_page() {
    let grants = SharedGrants::default();
    let rows = ["a"];
    let of = [("a", vec![page_of("thread-a", 1)])];
    let mut screen = board(&grants, &rows, &of);
    expand(&mut screen, &rows, &of, "a");

    let (pages, cards) = frame(&mut screen);
    assert!(pages.is_empty() && cards.is_empty());
    screen.get_by_label("Picture shown in its own conversation");
}

// Given: a lane page whose picture is made
// When: the picture is pressed, then closed
// Then: it opens in its row within 960 by 540, asking again only for itself, with no read, no
//       selection change and no Open
#[test]
fn a_lane_page_opens_in_place_without_reading_or_selecting_anything() {
    let grants = SharedGrants::default();
    follow_lead(&grants);
    let rows = ["a"];
    let of = [("a", vec![page_of("thread-a", 1)])];
    let mut screen = board(&grants, &rows, &of);
    expand(&mut screen, &rows, &of, "a");
    let page = lane_page(&grants, "a", 1);
    let board_holder = page.holder();
    let cache = &screen.state().cache;
    assert!(cache.card_snapshots.ready_for(
        &board_holder,
        &page.artifact,
        egui::ColorImage::filled([960, 540], egui::Color32::RED),
        &[],
    ));
    assert!(
        !cache.card_snapshots.known(&page.artifact),
        "the conversation's board holds nothing for it"
    );
    screen.run_steps(4);

    screen
        .get_by_role_and_label(Role::Image, "Preview of page-1.html")
        .click();
    screen.run_steps(4);
    let shown = screen.get_by_label("page-1.html shown in place").rect();
    assert!(shown.width() > 160.0 && shown.width() <= 960.0, "{shown:?}");
    assert!(shown.height() <= 540.0, "{shown:?}");
    let (pages, cards) = frame(&mut screen);
    assert_eq!(pages, [page]);
    assert!(cards.is_empty());
    let state = screen.state();
    assert!(state.frame.actions.is_empty());
    assert!(state.frame.navigation.is_empty());
    assert!(screen.query_by_label("Open page-1.html").is_none());

    screen.get_by_label("Close page-1.html").click();
    screen.run_steps(4);
    assert!(
        screen
            .query_by_label("page-1.html shown in place")
            .is_none()
    );
}

// Given: the row's page was pictured under an earlier grant
// When: the row is collapsed and expanded again
// Then: the earlier picture is never drawn; the row asks under its new grant
#[test]
fn an_earlier_grants_picture_is_not_drawn() {
    let grants = SharedGrants::default();
    follow_lead(&grants);
    let rows = ["a"];
    let of = [("a", vec![page_of("thread-a", 1)])];
    let mut screen = board(&grants, &rows, &of);
    expand(&mut screen, &rows, &of, "a");
    let first = lane_page(&grants, "a", 1);
    assert!(screen.state().cache.card_snapshots.ready_for(
        &first.holder(),
        &first.artifact,
        egui::ColorImage::filled([960, 540], egui::Color32::RED),
        &[],
    ));

    expand(&mut screen, &rows, &of, "a");
    expand(&mut screen, &rows, &of, "a");
    let second = lane_page(&grants, "a", 1);
    assert!(second.grant > first.grant);
    screen.get_by_label("Loading preview… (page-1.html)");
    assert_eq!(frame(&mut screen).0, std::slice::from_ref(&second));
    assert!(matches!(
        second.holder(),
        Holder::LaneBoard { grant, .. } if grant == second.grant
    ));
}
