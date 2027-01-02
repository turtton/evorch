//! Runs the transcript measurement harness (docs/dev/transcript-bench.md). Built only with
//! `--features transcript-bench`.
//!
//! Natively it prints one JSON line per frame. Built for wasm32 it exports the same steps for
//! the page of `scripts/transcript-bench`, which times the frames with the browser's clock.

#[cfg(not(target_arch = "wasm32"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    use gui::core_client::cache::bench::{Bench, MODES, Options, SAMPLES, SIZES, WARMUP};
    use std::io::Write;

    let mut options = Options::default();
    let mut sizes = SIZES.to_vec();
    let mut modes: Vec<usize> = (0..MODES.len()).collect();
    let mut args = std::env::args().skip(1);
    let list = |value: Option<String>| -> Vec<usize> {
        value
            .expect("a comma-separated list follows")
            .split(',')
            .map(|part| part.parse().expect("a number"))
            .collect()
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--detached" => options.detached = true,
            "--tool-states" => options.tool_states = true,
            "--parse-probe" => options.parse_probe = true,
            "--sizes" => sizes = list(args.next()),
            "--modes" => modes = list(args.next()),
            _ => {
                eprintln!(
                    "usage: transcript-bench [--sizes N,..] [--modes 0,..,8] [--detached] \
                     [--tool-states] [--parse-probe]"
                );
                std::process::exit(2);
            }
        }
    }
    let mut bench = Bench::new(options);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for rows in sizes {
        for &mode in &modes {
            for sample in 0..WARMUP + SAMPLES {
                bench.prepare(rows, mode, sample);
                let started = std::time::Instant::now();
                bench.frame();
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                writeln!(out, "{}", bench.report(ms)).expect("stdout is writable");
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(target_arch = "wasm32")]
mod page {
    use std::cell::RefCell;

    use gui::core_client::cache::bench::{Bench, Options};
    use wasm_bindgen::prelude::wasm_bindgen;

    thread_local! {
        static BENCH: RefCell<Option<Bench>> = const { RefCell::new(None) };
    }

    fn with<R>(run: impl FnOnce(&mut Bench) -> R) -> R {
        BENCH.with_borrow_mut(|bench| run(bench.as_mut().expect("start comes first")))
    }

    #[wasm_bindgen]
    pub fn start(detached: bool, tool_states: bool, parse_probe: bool) {
        let options = Options {
            detached,
            tool_states,
            parse_probe,
        };
        BENCH.with_borrow_mut(|bench| *bench = Some(Bench::new(options)));
    }

    #[wasm_bindgen]
    pub fn prepare(rows: usize, mode: usize, sample: usize) {
        with(|bench| bench.prepare(rows, mode, sample));
    }

    #[wasm_bindgen]
    pub fn frame() {
        with(Bench::frame);
    }

    #[wasm_bindgen]
    pub fn report(ms: f64) -> String {
        with(|bench| bench.report(ms))
    }
}
