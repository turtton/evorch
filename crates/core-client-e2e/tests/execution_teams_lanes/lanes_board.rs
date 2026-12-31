//! The Lanes board over the real core, on the desktop page and on a Web page of one lead: the
//! rows, a lane opened in place with what its runs made, and the way from its `Needs you` to
//! Decisions.

use super::decisions::{WebPage, count_in_decisions};
use super::report_refs::{Refs, assert_board_holds_unavailable, board_holder, fetched};
use super::*;

use egui::accesskit::Role;
use gui::core_client::shell::CoreTab;
use gui::core_client::tool_activity::Clock;
use gui::core_client::web_shell::Route;
use serde_json::{Value, json};
use storage::pull_requests::DiffTotals;

const REPORT: &str = "the board report";
const TOTALS: &str = "12 files +340 \u{2212}56";
const PREVIEW: &str = "#1 · the board report";

/// `run` plans one task; its id is returned.
async fn planned(refs: &mut Refs, run: runtime::RunId, title: &str) -> String {
    let made: Value = serde_json::from_str(
        &refs
            .call(
                run,
                "plan_update",
                json!({"expected_revision": 0, "operations": [
                    {"op": "add", "client_ref": "t", "title": title}]}),
            )
            .await,
    )
    .unwrap();
    made["created"][0][1].as_str().expect("the task").to_owned()
}

// E-B. Given: the lead's plan; lane X of the lead with a planned task that a delegated Worker
//             renders a picture and a page for, reporting Ready with both and two pull
//             requests, of which one has stored diff totals
// When: the person looks at the board, opens X, opens its picture and presses its Needs you,
//       on the desktop and on the Web
// Then: the board is beside the conversation and its row reads runs, report and milestones; X
//       opens in place with the lead still selected, the picture is drawn there and the page
//       gets its picture place under X's grant (F2b); Decisions comes forward with X's report,
//       the page named only there; the Web asks for no picture
#[tokio::test(flavor = "multi_thread")]
async fn the_board_shows_a_lanes_work_in_place_and_leads_to_decisions() {
    let mut refs = Refs::start().await;
    let lead = refs.world.lead;
    let x_root = refs.l1.root_run_id;
    let x_thread = refs.l1.thread_id.clone();
    planned(&mut refs, lead, "Ship the board").await;
    // The lead's turn ends before the lane reports to it.
    waiting(&refs.world.boot.runtime, lead).await;
    // The lane's task is done once the Worker that works on it finishes.
    let task = planned(&mut refs, x_root, "Draw the board").await;
    let [png, page] = <[String; 2]>::try_from(
        refs.capture_for(x_root, Some(&task), &["shot.png", "page.html"])
            .await,
    )
    .unwrap();
    let mut counted = fetched(9, "counted");
    counted.display.diff_totals = Some(DiffTotals::Counts {
        changed_files: 12,
        additions: 340,
        deletions: 56,
    });
    refs.link(&x_thread, 9, Some(counted)).await;
    refs.call(
        x_root,
        "lane_report",
        json!({"status": "ready", "summary": REPORT, "artifact_refs": [
            {"kind": "artifact", "id": png},
            {"kind": "artifact", "id": page},
            {"kind": "pull_request", "repo": "owner/repo", "number": 7},
            {"kind": "pull_request", "repo": "owner/repo", "number": 9}]}),
    )
    .await;
    let page = refs
        .detail()
        .await
        .latest_report
        .expect("the report")
        .artifact_refs
        .into_iter()
        .find_map(|item| match item.resolution {
            Some(workbench_protocol::RefResolution::Artifact { metadata })
                if metadata.reference.artifact_id == page =>
            {
                Some(metadata.reference)
            }
            _ => None,
        })
        .expect("the page resolved");

    // The desktop: the board is in the centre, beside the conversation. Its periodic read adds
    // and removes lines above the rows, which moves what a press is aimed at, so its clock is
    // held; the core's own events still drive every update.
    let now = Clock::default().now();
    refs.world
        .shared
        .lock()
        .unwrap()
        .features
        .lanes_mut()
        .expect("the lanes feature")
        .set_clock(Clock::from_fn(move || now));
    let mut desktop = refs.page(LEAD);
    desktop.harness.set_size(egui::vec2(1440.0, 1600.0));
    desktop.drawn(|d| d.shows("Lanes board tab")).await;
    let tab = |d: &Desktop, name: &str| d.harness.get_by_label(name).rect();
    let (conversation, lanes, decisions) = (
        tab(&desktop, "Conversation tab"),
        tab(&desktop, "Lanes board tab"),
        tab(&desktop, "Decisions tab"),
    );
    assert_eq!(conversation.center().y, lanes.center().y);
    assert!(lanes.left() > conversation.left() && lanes.right() < decisions.left());
    desktop.click("Lanes board tab").await;
    desktop
        .drawn(|d| {
            d.shows("0 / 1 milestones")
                && d.shows("Milestones 1/1")
                && d.shows("· 0 running")
                && d.shows_part(PREVIEW)
                && d.shows("Needs you · 1")
        })
        .await;

    // X opens in place; the lead stays selected. Its page is asked for only once X is expanded.
    assert_eq!(board_holder(&refs, &page), None);
    desktop.click_lane(OBJECTIVE).await;
    desktop
        .drawn(|d| {
            d.shows("1 run")
                && d.shows("Preview of shot.png")
                && d.shows("Preview not available (page.html)")
                && d.count(TOTALS) == 1
        })
        .await;
    assert!(desktop.shows_part("Lanes of “"));
    assert!(desktop.shows("page.html"));
    // X's page is pictured for the board under X's grant; this window has no renderer.
    assert_board_holds_unavailable(&refs, &desktop.harness.ctx, &page);
    assert!(!desktop.shows("Open shot.png"));
    assert!(!desktop.shows("Open page.html"));
    // Only the stored totals count anything.
    assert_eq!(desktop.count("\u{2212}"), 1);
    desktop
        .press(|d| {
            d.harness
                .get_by_role_and_label(Role::Image, "Preview of shot.png")
                .rect()
                .center()
        })
        .await;
    desktop.drawn(|d| d.shows("shot.png shown in place")).await;
    assert!(desktop.shows_part("Lanes of “"));
    assert!(
        !refs
            .world
            .shared
            .lock()
            .unwrap()
            .cache
            .card_snapshots
            .known(&page),
        "no picture of the page was asked for"
    );

    // Needs you: Decisions opens X's item, whose report is read there.
    assert_eq!(count_in_decisions(&desktop, "text/html"), 0);
    desktop.click_button("Needs you · 1").await;
    desktop
        .drawn(|d| count_in_decisions(d, "text/html") >= 1)
        .await;
    // Outside the board the page stays with its own conversation.
    assert_eq!(count_in_decisions(&desktop, "(page.html)"), 0);
    assert_eq!(count_in_decisions(&desktop, "Preview of page.html"), 0);

    // The Web: the same board, without pictures.
    let mut web = WebPage::open_at(
        &refs,
        Route::Pane {
            thread: Some(ThreadId::new(LEAD).unwrap()),
            tab: CoreTab::Feature(FeatureId::Lanes),
        },
    );
    web.install(&refs).await;
    web.until(&refs, |w| {
        w.shows("0 / 1 milestones")
            && w.shows("Milestones 1/1")
            && w.shows("· 0 running")
            && w.shows_part(PREVIEW)
            && w.shows("Needs you · 1")
    })
    .await;
    web.click(&refs, OBJECTIVE).await;
    web.until(&refs, |w| {
        w.shows("1 run") && w.shows_part("image/png") && w.shows_part(TOTALS)
    })
    .await;
    assert!(web.shows("page.html"));
    assert!(!web.shows("Open page.html"));
    assert_eq!(web.thumbnails(), 0);
    web.click(&refs, "Needs you · 1").await;
    // The page never drew Decisions before: X's item is open there, its report read.
    web.until(&refs, |w| {
        !w.shows_part("Lanes of “")
            && w.shows_part("Lanes waiting on you")
            && w.shows_part("text/html")
    })
    .await;
    assert_eq!(web.thumbnails(), 0);
    assert!(
        web.shared
            .lock()
            .unwrap()
            .features
            .wanted_previews()
            .is_empty()
    );
}
