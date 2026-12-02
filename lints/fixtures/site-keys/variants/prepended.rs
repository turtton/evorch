// A structure of the same name added before the one that holds a frozen wait numbers
// it `#2`: its key changes and the gate fails (it fails on the safe side, and the
// entry is re-keyed in the PR that adds the structure).
use std::thread::sleep;
use std::time::Duration;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

pub fn two_loops(done: &dyn Fn() -> bool, failed: &dyn Fn() -> bool) {
    for _ in 0..2000 {
        if done() {
            break;
        }
        sleep(ms(1));
    }
    for _ in 0..2000 {
        if failed() {
            break;
        }
        std::hint::black_box(1);
    }
}

pub fn replaced_loop(started: &dyn Fn() -> bool) {
    for _ in 0..2000 {
        if started() {
            break;
        }
        sleep(ms(2));
    }
}

pub fn sibling_closures() {
    let first = || sleep(ms(3));
    let second = || {
        std::hint::black_box(2);
    };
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
    let unrelated = || {};
    unrelated();
    let a = || sleep(ms(7));
    a();
}

#[test]
fn compiled_as_a_test() {}

// Same final loop labels: the ordinal, not the exit condition, separates them.
pub fn same_label_loops(done: &dyn Fn() -> bool) {
    for _ in 0..2000 {
        if done() { break; }
        sleep(ms(8));
    }
    for _ in 0..2000 {
        if done() { break; }
        std::hint::black_box(1);
    }
}

pub fn sibling_ifs(flag: bool) {
    if flag { sleep(ms(8)); }
    if flag { std::hint::black_box(1); }
}

pub fn sibling_arms(n: u8) {
    match n { 0 => { sleep(ms(8)); }, _ => {} }
    match n { 0 => { std::hint::black_box(1); }, _ => {} }
}
