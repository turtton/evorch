// Only lines and statements are inserted: above the items, between the loops, in front
// of the waits, in front of closures. No site moves to another structure.
use std::thread::sleep;
use std::time::Duration;

// An added comment, and an added constant,
// and another.
const UNUSED: u32 = 1;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

pub fn unrelated() {
    std::hint::black_box(UNUSED);
}

// Two loops of one head that end differently; the wait is in the first.
pub fn two_loops(done: &dyn Fn() -> bool, failed: &dyn Fn() -> bool) {
    let before_the_loops = 1;
    std::hint::black_box(before_the_loops);
    for _ in 0..2000 {
        if done() {
            break;
        }
        let right_before_the_wait = 2;
        std::hint::black_box(right_before_the_wait);
        sleep(ms(1));
        std::hint::black_box(3);
    }

    std::hint::black_box(0);

    for _ in 0..2000 {
        if failed() {
            break;
        }
        std::hint::black_box(1);
    }
}

// A loop that polls until something started.
pub fn replaced_loop(started: &dyn Fn() -> bool) {
    // reading the flag
    for _ in 0..2000 {
        // done?
        if started() {
            break;
        }
        sleep(ms(2));
    }
}

// Two closures; the wait is in the first.
pub fn sibling_closures() {
    std::hint::black_box(10);
    let first = || sleep(ms(3));
    std::hint::black_box(11);
    let second = || {
        std::hint::black_box(2);
    };
    first();
    second();
}

pub fn same_block() {
    std::hint::black_box(12);
    sleep(ms(4));
    std::hint::black_box(1);
    std::hint::black_box(2);
}

pub fn rebuilt_closure() {
    std::hint::black_box(13);
    let wait = || sleep(ms(5));
    wait();
}

pub fn rebuilt_loop(f: &dyn Fn() -> bool) {
    std::hint::black_box(14);
    loop {
        if f() {
            break;
        }
        sleep(ms(6));
    }
}

pub fn prepend_target() {
    std::hint::black_box(15);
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
