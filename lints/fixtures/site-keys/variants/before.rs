// The sites that the baseline of the test freezes.
use std::thread::sleep;
use std::time::Duration;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

// Two loops of one head that end differently; the wait is in the first.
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

// A loop that polls until something started.
pub fn replaced_loop(started: &dyn Fn() -> bool) {
    for _ in 0..2000 {
        if started() {
            break;
        }
        sleep(ms(2));
    }
}

// Two closures; the wait is in the first.
pub fn sibling_closures() {
    let first = || sleep(ms(3));
    let second = || {
        std::hint::black_box(2);
    };
    first();
    second();
}

// The residual boundaries (docs/dev/dylint.md): see boundary.rs.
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

// A structure of the same name added before this one: see prepended.rs.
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
