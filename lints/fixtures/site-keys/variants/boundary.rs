// What the key does not see, accepted and documented (docs/dev/dylint.md, "Baseline"):
// every item below keeps its key, so the gate passes.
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

// The same statement moved within one block.
pub fn same_block() {
    std::hint::black_box(1);
    std::hint::black_box(2);
    sleep(ms(4));
}

// A closure removed and rebuilt under the same name.
pub fn rebuilt_closure() {
    let wait = |_unused: u8| sleep(ms(5));
    wait(0);
}

// A loop rebuilt with the same head and the same ways out.
pub fn rebuilt_loop(f: &dyn Fn() -> bool) {
    loop {
        std::hint::black_box(3);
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
