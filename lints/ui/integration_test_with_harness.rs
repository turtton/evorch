// compile-flags: --test
// edition:2024
// rustc-env:CARGO_TARGET_TMPDIR=/ui-fixture
// An integration test target of Cargo, wherever its file is (a `[[test]]` can
// point into `src/`): every function of it is test code, helpers that no
// `#[test]` calls included.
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
