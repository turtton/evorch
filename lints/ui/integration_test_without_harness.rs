// edition:2024
// rustc-env:CARGO_TARGET_TMPDIR=/ui-fixture
// An integration test target with `harness = false` is built as a binary, with
// no `--test`, and its own `main` runs the cases. Its helpers are test code.
use std::time::Duration;

fn wait_for_the_server() {
    std::thread::sleep(Duration::from_millis(1));
}

fn main() {
    wait_for_the_server();
}
