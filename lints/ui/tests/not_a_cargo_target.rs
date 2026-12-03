// compile-flags: --test
// edition:2024
// A file under `tests/` is not an integration test target by its path: Cargo
// decides (it sets `CARGO_TARGET_TMPDIR` for those units, which fixtures with
// `rustc-env` do). Without that, this is a `--test` build of a product crate
// and its helpers are product code.
#![allow(dead_code)]

use std::time::Duration;

fn wait_for_the_server() {
    std::thread::sleep(Duration::from_millis(1));
}
