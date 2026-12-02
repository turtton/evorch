// compile-flags: --test
// edition:2024
// The baseline key of a site names the branches, arms, loops and closures
// around it, so the same wait in another branch of the function is another
// site. The notes below are that key.
#![allow(dead_code)]

use std::hint::black_box;
use std::thread::sleep;
use std::time::Duration;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn branches() {
    let flag = black_box(true);
    let n = black_box(3u32);

    if flag {
        sleep(ms(1));
    } else {
        sleep(ms(1));
    }

    if n > 2 {
        sleep(ms(1));
    }

    match n {
        0 => sleep(ms(1)),
        1 | 2 => sleep(ms(1)),
        _ => {}
    }

    for _ in 0..n {
        sleep(ms(1));
    }

    while black_box(n) > 100 {
        sleep(ms(1));
    }

    loop {
        sleep(ms(1));
        break;
    }

    let later = || sleep(ms(1));
    later();

    sleep(ms(1));
}
