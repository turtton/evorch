// Waits that move to another structure of the same item. Each is a new site.
use std::thread::sleep;
use std::time::Duration;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

// The wait moved from the first loop to the second: same head, same text.
pub fn two_loops(done: &dyn Fn() -> bool, failed: &dyn Fn() -> bool) {
    for _ in 0..2000 {
        if done() {
            break;
        }
        std::hint::black_box(1);
    }
    for _ in 0..2000 {
        if failed() {
            break;
        }
        sleep(ms(1));
    }
}

// The polling loop is gone (a notification took its place); a new loop elsewhere
// in the item waits for something else with the same head and the same wait.
pub fn replaced_loop(finished: &dyn Fn() -> bool) {
    std::hint::black_box(0);
    for _ in 0..2000 {
        if finished() {
            break;
        }
        sleep(ms(2));
    }
}

// The wait moved from the first closure to the second.
pub fn sibling_closures() {
    let first = || {
        std::hint::black_box(3);
    };
    let second = || sleep(ms(3));
    first();
    second();
}

pub fn same_block() {
    sleep(ms(4));
    std::hint::black_box(1);
    std::hint::black_box(2);
}

pub fn rebuilt_closure() {
    let wait = || sleep(ms(5));
    wait();
}

pub fn rebuilt_loop(f: &dyn Fn() -> bool) {
    loop {
        if f() {
            break;
        }
        sleep(ms(6));
    }
}

pub fn prepend_target() {
    let a = || sleep(ms(7));
    a();
}

#[test]
fn compiled_as_a_test() {}

// Same final loop labels: the ordinal, not the exit condition, separates them.
pub fn same_label_loops(done: &dyn Fn() -> bool) {
    for _ in 0..2000 {
        if done() { break; }
        std::hint::black_box(1);
    }
    for _ in 0..2000 {
        if done() { break; }
        sleep(ms(8));
    }
}

pub fn sibling_ifs(flag: bool) {
    if flag { std::hint::black_box(1); }
    if flag { sleep(ms(8)); }
}

pub fn sibling_arms(n: u8) {
    match n { 0 => { std::hint::black_box(1); }, _ => {} }
    match n { 0 => { sleep(ms(8)); }, _ => {} }
}
