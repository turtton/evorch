//! F1 start gate (hand-run measurement, not a CI assertion): does an unrenderable card
//! snapshot tab hold the executor long enough to stall a Browser pane tab?
//!
//! Every test is `#[ignore]`d and prints one line per observation (the elapsed times are
//! reported, never asserted: the 1.5 s bound belongs to the person reading the result).
//! They need the real helper (real CEF):
//!
//! `EVORCH_GUI_TEST_RENDERER=$PWD/target/debug/evorch-renderer cargo nextest run -p gui \
//!  --run-ignored only --no-capture -E 'test(/snapshot_gate/)'`
//!
//! The snapshot tab uses the card values (`OpenArtifact` 500 ms / 30 fps / 960x540, `Capture`
//! 250 ms); the pane tab opens like the Browser pane's (960x640, 30 fps, 30 s).
use std::time::Instant;

use super::*;

const CARD_VIEW: Viewport = Viewport {
    width: 960,
    height: 540,
};
const PANE_VIEW: Viewport = Viewport {
    width: 960,
    height: 640,
};
/// Mouse position -> background colour, so a frame shows which input it answers.
const PANE: &str = "<body style='margin:0;background:rgb(1,2,3)' \
    onmousemove=\"document.body.style.background='rgb('+Math.round(event.clientX)+','+Math.round(event.clientY)+',9)'\">";
const NORMAL: &str = "<body style='background:#c06030'>card</body>";
/// The main thread never gets to finish loading.
const STALL_IN_LOAD: &str = "<body style='background:#808080'><script>for(;;){}</script>";
/// Loads, then holds the main thread (the Capture times out).
const STALL_AFTER_LOAD: &str = "<body style='background:#808080'><script>\
    addEventListener('load',()=>setTimeout(()=>{for(;;){}},90))</script>";

fn card(html: &str) -> Open {
    Open {
        html: html.as_bytes().to_vec(),
        viewport: CARD_VIEW,
        frame_rate: 30,
        timeout_ms: 500,
    }
}

fn ms(from: Instant) -> f64 {
    from.elapsed().as_secs_f64() * 1000.0
}

fn pixel_is(frame: &ReceivedFrame, x: u32, y: u32, rgb: [u8; 3]) -> bool {
    let at = ((y * frame.width + x) * 4) as usize;
    let bgra = &frame.bgra[at..at + 4];
    [bgra[2], bgra[1], bgra[0]] == rgb
}

fn wait_for<T>(events: &Receiver<()>, deadline: Instant, mut read: impl FnMut() -> Option<T>) -> T {
    loop {
        if let Some(value) = read() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "an expected change never arrived"
        );
        let _ = events.recv_timeout(Duration::from_millis(1));
    }
}

fn pane_tab(owner: &LocalPreview, events: &Receiver<()>) -> Tab {
    let pane = owner
        .open(
            SCOPE,
            Open {
                html: PANE.as_bytes().to_vec(),
                viewport: PANE_VIEW,
                frame_rate: 30,
                timeout_ms: 30_000,
            },
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    wait_for(events, deadline, || match pane.status() {
        Status::Opening => None,
        Status::Ready(_) => Some(()),
        Status::Ended(error) => panic!("pane tab: {error}"),
    });
    pane.set_visible(true);
    // Warm: a frame has arrived and the page has taken one input.
    wait_for(events, deadline, || pane.take_frame());
    pane
}

/// A frame of `tab` whose pixel shows the mouse position `at` of the pane page.
fn frame_answering(
    events: &Receiver<()>,
    pane: &Tab,
    at: (u32, u32),
    deadline: Instant,
) -> Arc<ReceivedFrame> {
    wait_for(events, deadline, || {
        pane.take_frame()
            .filter(|frame| pixel_is(frame, 480, 320, [at.0 as u8, at.1 as u8, 9]))
    })
}

fn tab_count(owner: &LocalPreview) -> usize {
    owner.shared.state.lock().unwrap().tabs.len()
}

fn entered_the_executor(owner: &LocalPreview, id: TabId) -> bool {
    owner
        .shared
        .state
        .lock()
        .unwrap()
        .tabs
        .get(&id)
        .is_some_and(|slot| slot.open.is_none())
}

fn move_to(x: f64, y: f64) -> Input {
    Input::Move { x, y, buttons: 0 }
}

/// Plain pages: the snapshot settings must be enough to open and capture.
#[test]
#[ignore = "real CEF: hand-run F1 gate"]
fn snapshot_gate_ordinary_page_is_captured() {
    let dir = tempfile::tempdir().unwrap();
    let (owner, events) = local_owner(dir.path(), cef());
    let deadline = Instant::now() + Duration::from_secs(120);
    for round in 0..6 {
        let started = Instant::now();
        let tab = owner.open(SCOPE, card(NORMAL)).ok().unwrap();
        wait_for(&events, deadline, || match tab.status() {
            Status::Opening => None,
            Status::Ready(_) => Some(()),
            Status::Ended(error) => panic!("open failed: {error}"),
        });
        let opened = ms(started);
        assert!(tab.request(Action::Capture { timeout_ms: 250 }));
        let png = match wait_for(&events, deadline, || tab.take_result()).unwrap() {
            ActionResult::Capture(png) => png,
            _ => panic!("expected a PNG"),
        };
        let captured = ms(started);
        drop(tab);
        wait_for(&events, deadline, || (tab_count(&owner) == 0).then_some(()));
        println!(
            "GATE ordinary round={round} open_ms={opened:.0} open+capture_ms={captured:.0} \
             closed_ms={:.0} png_bytes={}",
            ms(started),
            png.len()
        );
    }
    owner.shutdown().join().unwrap();
}

/// A snapshot tab that never finishes loading (or stops answering after loading) is in the
/// executor while the pane gets an input and an explicit Open of an ordinary page arrives.
fn stalled_snapshot_with_pane(html: &str, name: &str) {
    let dir = tempfile::tempdir().unwrap();
    let (owner, events) = local_owner(dir.path(), cef());
    let pane = pane_tab(&owner, &events);
    // The pane answers an input while nothing else runs.
    let deadline = Instant::now() + Duration::from_secs(120);
    let baseline = Instant::now();
    pane.input(move_to(200., 100.));
    frame_answering(&events, &pane, (200, 100), deadline);
    println!("GATE {name} baseline input->frame_ms={:.0}", ms(baseline));

    let started = Instant::now();
    let snapshot = owner.open(SCOPE, card(html)).ok().unwrap();
    let snapshot_id = snapshot.id;
    wait_for(&events, deadline, || {
        entered_the_executor(&owner, snapshot_id).then_some(())
    });
    let entered = ms(started);
    if html == STALL_AFTER_LOAD {
        // The Capture is queued before the competing work, as the card's own request is.
        wait_for(&events, deadline, || match snapshot.status() {
            Status::Opening => None,
            Status::Ready(_) => Some(()),
            Status::Ended(error) => panic!("snapshot open failed: {error}"),
        });
        assert!(snapshot.request(Action::Capture { timeout_ms: 250 }));
    }
    // Both competing requests arrive while the snapshot is in the executor.
    let (input_at, open_at) = (Instant::now(), Instant::now());
    pane.input(move_to(50., 30.));
    let explicit = owner.open(SCOPE, card(NORMAL)).ok().unwrap();
    explicit.set_visible(true);
    let _ = open_at;

    let mut input_ms = None;
    let mut open_ms = None;
    let mut explicit_ready = false;
    wait_for(&events, deadline, || {
        if input_ms.is_none()
            && let Some(frame) = pane.take_frame()
            && pixel_is(&frame, 480, 320, [50, 30, 9])
        {
            input_ms = Some(ms(input_at));
        }
        if open_ms.is_none() {
            if !explicit_ready && matches!(explicit.status(), Status::Ready(_)) {
                explicit_ready = true;
                // The explicit tab shows only after streaming is enabled; keep waiting.
            }
            if let Status::Ended(error) = explicit.status() {
                panic!("explicit open failed: {error}");
            }
            if explicit.take_frame().is_some() {
                open_ms = Some(ms(open_at));
            }
        }
        (input_ms.is_some() && open_ms.is_some()).then_some(())
    });
    let capture = if html == STALL_AFTER_LOAD {
        match wait_for(&events, deadline, || snapshot.take_result()) {
            Ok(_) => "capture=ok".to_owned(),
            Err(error) => format!("capture=err({error})"),
        }
    } else {
        String::new()
    };
    let outcome = match snapshot.status() {
        Status::Ended(error) => format!("ended: {error}"),
        Status::Ready(_) => "still ready".to_owned(),
        Status::Opening => "still opening".to_owned(),
    };
    // The snapshot is reclaimed, the pane and the explicit tab live.
    drop(snapshot);
    wait_for(&events, deadline, || (tab_count(&owner) == 2).then_some(()));
    let again = Instant::now();
    pane.input(move_to(120., 80.));
    frame_answering(&events, &pane, (120, 80), deadline);
    println!(
        "GATE {name} snapshot_entered_ms={entered:.0} snapshot={outcome} {capture} \
         input->frame_ms={:.0} open->first_picture_ms={:.0} after_reclaim input->frame_ms={:.0} \
         tabs_after={}",
        input_ms.unwrap(),
        open_ms.unwrap(),
        ms(again),
        tab_count(&owner)
    );
    assert!(matches!(pane.status(), Status::Ready(_)));
    owner.shutdown().join().unwrap();
}

#[test]
#[ignore = "real CEF: hand-run F1 gate"]
fn snapshot_gate_stall_in_load_does_not_hold_pane_or_open() {
    stalled_snapshot_with_pane(STALL_IN_LOAD, "stall_in_load");
}

#[test]
#[ignore = "real CEF: hand-run F1 gate"]
fn snapshot_gate_stall_after_load_does_not_hold_pane_or_open() {
    stalled_snapshot_with_pane(STALL_AFTER_LOAD, "stall_after_load");
}

/// A page near the 8 MiB bound at the same settings (does a large artifact open within 500 ms?).
#[test]
#[ignore = "real CEF: hand-run F1 gate"]
fn snapshot_gate_large_page_is_captured_or_reported() {
    let dir = tempfile::tempdir().unwrap();
    let (owner, events) = local_owner(dir.path(), cef());
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut html = String::from("<body style='background:#2060c0'><!--");
    html.push_str(&"x".repeat(7_500_000));
    html.push_str("-->big</body>");
    for round in 0..4 {
        let started = Instant::now();
        let tab = owner.open(SCOPE, card(&html)).ok().unwrap();
        let opened = wait_for(&events, deadline, || match tab.status() {
            Status::Opening => None,
            Status::Ready(_) => Some("open=ok".to_owned()),
            Status::Ended(error) => Some(format!("open=err({error})")),
        });
        println!(
            "GATE large round={round} {opened} open_ms={:.0}",
            ms(started)
        );
    }
    owner.shutdown().join().unwrap();
}
