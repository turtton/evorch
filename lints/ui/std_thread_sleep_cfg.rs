// compile-flags: --test
// edition:2024
// A `cfg` that holds only in a test build marks test code, however it is
// combined; one that a product build satisfies as well does not.
#![allow(dead_code)]

use std::time::Duration;

// `all(test, ...)`: test is required.
#[cfg(all(test, not(target_os = "no-such-os")))]
mod platform_helpers {
    pub fn wait() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[cfg(all(not(target_os = "no-such-os"), test))]
fn test_second() {
    std::thread::sleep(Duration::from_millis(1));
}

#[cfg(all(not(target_os = "no-such-os"), any(test, test)))]
fn nested_any() {
    std::thread::sleep(Duration::from_millis(1));
}

// `any(test, ...)`: a product build compiles this too.
#[cfg(any(test, not(target_os = "no-such-os")))]
mod shared {
    pub fn wait() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[cfg(any(all(test, unix), not(target_os = "no-such-os")))]
fn mixed_any() {
    std::thread::sleep(Duration::from_millis(1));
}

// Not conditional at all.
fn product() {
    std::thread::sleep(Duration::from_millis(1));
}
