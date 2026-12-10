//! The card snapshot job against a real CEF runtime: it is ended by the browser's own notices,
//! and every cancellation, at any step, leaves the page closed and the request ended once.
//! Ignored by default (it needs the CEF distribution); see `docs/dev/browser.md`. Every wait is on
//! a notice the job or the browser sends; no test reads a clock.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};

use browser_cef::offline::ArtifactBundle;
use browser_cef::{CardEnd, CardJob, CardStage, CefRuntime, PageSpec, RuntimeConfig};

const VIEW: [i32; 2] = [960, 540];

/// The page never finishes loading: the script never returns.
const STALL_IN_LOAD: &str = "<body style='background:#808080'><script>for(;;){}</script>";
/// The page loads, then its main thread stops.
const STALL_AFTER_LOAD: &str = "<body style='background:#808080'><script>\
    addEventListener('load',()=>setTimeout(()=>{for(;;){}},0))</script>";

fn start(html: &str, cancelled: bool) -> (Arc<CardJob>, Receiver<CardEnd>) {
    let (ended, ends) = channel();
    let bundle = ArtifactBundle::html(html);
    let spec = PageSpec {
        viewport: VIEW,
        frame_rate: 30,
    };
    let on_end = move |end| ended.send(end).expect("the test is listening");
    let job = if cancelled {
        CardJob::start_cancelled(bundle, spec, on_end)
    } else {
        CardJob::start(bundle, spec, on_end)
    }
    .expect("the job thread starts");
    (job, ends)
}

/// The one end of a job: a second one would be a bug the `try_recv` shows.
fn one_end(job: &CardJob, ends: &Receiver<CardEnd>) -> CardEnd {
    job.join();
    let end = ends.recv().expect("the job ended");
    assert!(ends.try_recv().is_err(), "a job ends once");
    end
}

fn is_cancelled(end: &CardEnd) -> bool {
    matches!(end, CardEnd::Failed(why) if why.contains("cancelled"))
}

#[test]
#[ignore = "needs the CEF runtime and helper; see docs/dev/browser.md"]
fn a_card_job_ends_on_events_and_every_cancel_closes_the_page() {
    // Cargo puts test executables in `<profile>/deps`; the huacnlee/cargo fork does not, so
    // `EVORCH_CEF_HELPER` takes precedence there.
    let helper = std::env::var_os("EVORCH_CEF_HELPER")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("CARGO_BIN_EXE_evorch-cef-helper").unwrap())
        });
    let runtime = CefRuntime::initialize(RuntimeConfig {
        helper_path: helper,
        ..RuntimeConfig::offline()
    })
    .expect("CEF runtime");

    // A page that loads is a picture of that page, once, with its page closed.
    let (job, ends) = start("<body style='background:#369'>", false);
    let CardEnd::Png(png) = one_end(&job, &ends) else {
        panic!("a page that loads is captured");
    };
    let picture = image::load_from_memory(&png).unwrap().to_rgba8();
    assert_eq!((picture.width(), picture.height()), (960, 540));
    assert_eq!(picture.get_pixel(480, 270).0, [0x33, 0x66, 0x99, 0xff]);
    assert_eq!(job.cancel(), Ok(()), "cancelling an ended job confirms it");

    // Cancelled before the page is created: the job still creates its browser, closes it and
    // ends as cancelled.
    let (job, ends) = start("<body style='background:#369'>", true);
    assert_eq!(job.cancel(), Ok(()));
    assert!(is_cancelled(&one_end(&job, &ends)));

    // Cancelled while the page is loading, which it never finishes.
    let (job, ends) = start(STALL_IN_LOAD, false);
    assert!(job.wait_stage(CardStage::Loading));
    assert_eq!(job.cancel(), Ok(()));
    assert!(is_cancelled(&one_end(&job, &ends)));

    // Cancelled when the screenshot has been asked for. Whether the page's main thread stops
    // before the screenshot is Chromium's to say: either way the page is closed and the job
    // ends once, with a picture or as cancelled.
    let (job, ends) = start(STALL_AFTER_LOAD, false);
    if job.wait_stage(CardStage::Capturing) {
        assert_eq!(job.cancel(), Ok(()));
    }
    let end = one_end(&job, &ends);
    assert!(
        matches!(end, CardEnd::Png(_)) || is_cancelled(&end),
        "{end:?}"
    );

    // Two cancels at once both return only after the page is closed.
    let (job, ends) = start(STALL_IN_LOAD, false);
    assert!(job.wait_stage(CardStage::Loading));
    let other = Arc::clone(&job);
    let second = std::thread::spawn(move || other.cancel());
    assert_eq!(job.cancel(), Ok(()));
    assert_eq!(second.join().unwrap(), Ok(()));
    assert!(is_cancelled(&one_end(&job, &ends)));

    drop(runtime);
}
