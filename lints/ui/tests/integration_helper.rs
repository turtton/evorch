// compile-flags: --test
// edition:2024
// A file under `tests/` is an integration test target: every function of it is
// test code, helpers that no `#[test]` calls included.
#![allow(dead_code)]

use std::time::Duration;

fn wait_for_the_server() {
    std::thread::sleep(Duration::from_millis(1));
}

mod support {
    pub fn settle() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}
