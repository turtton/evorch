// compile-flags: --test
// edition:2024
// `std::thread::sleep` in test code is reported; product code that this
// `--test` build compiles again, and look-alikes, are not.
#![allow(dead_code)]

use std::thread::{self, sleep as nap};
use std::time::Duration;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

// A virtual-clock look-alike: a paused Tokio test is no exception, because
// `std::thread::sleep` blocks the OS thread for real time either way.
mod tokio {
    pub mod time {
        pub fn pause() {}
    }
}

#[test]
fn full_path() {
    std::thread::sleep(ms(1));
}

#[test]
fn module_path() {
    thread::sleep(ms(1));
}

#[test]
fn alias() {
    nap(ms(1));
}

#[test]
fn as_fn_value() {
    Some(ms(1)).into_iter().for_each(std::thread::sleep);
}

#[test]
fn in_closure() {
    let wait = || {
        let _ = 1;
        std::thread::sleep(ms(1));
    };
    wait();
}

#[test]
fn in_paused_test() {
    tokio::time::pause();
    std::thread::sleep(ms(1));
}

#[test]
fn nested_item() {
    fn helper() {
        std::thread::sleep(ms(1));
    }
    helper();
}

#[test]
fn same_statement_twice() {
    std::thread::sleep(ms(1));
    std::thread::sleep(ms(1));
}

#[cfg(test)]
mod helpers {
    pub fn wait_a_bit() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

// Not test code: compiled again by `--test`, but a product function.
fn product() {
    std::thread::sleep(ms(1));
}

struct Product;
impl Product {
    fn tick(&self) {
        nap(ms(1));
    }
}

// Not `std::thread::sleep`.
fn sleep(_: Duration) {}

#[test]
fn look_alikes() {
    sleep(ms(1));
    let _ = "std::thread::sleep(Duration::from_millis(1))";
    // std::thread::sleep(Duration::from_millis(1));
}

// A justified exception on the smallest item or statement is let through.
#[test]
#[cfg_attr(
    dylint_lib = "evorch_lints",
    allow(evorch_std_thread_sleep, reason = "waits for a file no event announces")
)]
fn excepted_item() {
    std::thread::sleep(ms(1));
}

#[test]
fn excepted_statement() {
    #[cfg_attr(
        dylint_lib = "evorch_lints",
        allow(evorch_std_thread_sleep, reason = "waits for a file no event announces")
    )]
    std::thread::sleep(ms(1));
    std::thread::sleep(ms(2));
}

#[test]
#[cfg_attr(
    dylint_lib = "evorch_lints",
    expect(evorch_std_thread_sleep, reason = "waits for a file no event announces")
)]
fn expected_item() {
    std::thread::sleep(ms(1));
}

// Anything else is reported, and the exception itself is reported too.
#[test]
#[allow(evorch_std_thread_sleep)]
fn bare_allow() {
    std::thread::sleep(ms(1));
}

#[test]
#[allow(evorch_std_thread_sleep, reason = "   ")]
fn blank_reason() {
    std::thread::sleep(ms(1));
}

#[test]
#[expect(evorch_std_thread_sleep)]
fn expect_without_reason() {
    std::thread::sleep(ms(1));
}

#[allow(evorch_std_thread_sleep, reason = "a module-wide allow lets every later site through")]
mod wide {
    #[test]
    fn in_allowed_module() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[expect(evorch_std_thread_sleep, reason = "a module-wide expect lets every later site through")]
mod wide_expect {
    #[test]
    fn in_expecting_module() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}
