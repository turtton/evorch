//! Markdown work of the transcript bench (`transcript-bench` builds only).

use std::cell::Cell;
use std::time::Duration;

use pulldown_cmark::{Options, Parser};
use web_time::Instant;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Counters {
    pub viewer_calls: usize,
    pub prepares: usize,
    /// Time in `render`, preparation and viewers included.
    pub render: Duration,
    /// The parse probe only: the time of one more parse of every text handed to a viewer.
    pub parse: Duration,
}

thread_local! {
    static COUNTERS: Cell<Counters> = const { Cell::new(Counters {
        viewer_calls: 0,
        prepares: 0,
        render: Duration::ZERO,
        parse: Duration::ZERO,
    }) };
    static PARSE_PROBE: Cell<bool> = const { Cell::new(false) };
}

/// The counters since the last call, which starts them over.
pub(crate) fn take() -> Counters {
    COUNTERS.take()
}

pub(crate) fn set_parse_probe(on: bool) {
    PARSE_PROBE.set(on);
}

fn add(change: impl FnOnce(&mut Counters)) {
    let mut counters = COUNTERS.get();
    change(&mut counters);
    COUNTERS.set(counters);
}

pub(super) fn prepared() {
    add(|counters| counters.prepares += 1);
}

/// A viewer is about to parse and draw `source`.
pub(super) fn viewer(source: &str) {
    add(|counters| counters.viewer_calls += 1);
    if PARSE_PROBE.get() {
        // The options of `egui_commonmark_backend::pulldown::parser_options`.
        let options = Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_DEFINITION_LIST;
        let since = Instant::now();
        std::hint::black_box(Parser::new_ext(source, options).count());
        let elapsed = since.elapsed();
        add(|counters| counters.parse += elapsed);
    }
}

pub(super) struct RenderTimer(Instant);

pub(super) fn render_timer() -> RenderTimer {
    RenderTimer(Instant::now())
}

impl Drop for RenderTimer {
    fn drop(&mut self) {
        let elapsed = self.0.elapsed();
        add(|counters| counters.render += elapsed);
    }
}
