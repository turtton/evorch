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

// Structures of one item that have the same name are numbered in source order
// (`#2`, `#3`), the first one is not. Two loops with one head differ by the
// ways out of them.
#[test]
fn siblings() {
    let n = black_box(3u32);

    let first = || sleep(ms(1));
    let second = || sleep(ms(1));
    first();
    second();

    if n > 2 {
        sleep(ms(1));
    }
    if n > 2 {
        sleep(ms(1));
    }

    match n {
        0 => sleep(ms(1)),
        _ => {}
    }
    match n {
        0 => sleep(ms(1)),
        _ => {}
    }
    match n {
        1 if n > 5 => sleep(ms(1)),
        1 => sleep(ms(1)),
        _ => {}
    }

    for _ in 0..2000 {
        if black_box(true) {
            break;
        }
        sleep(ms(1));
    }
    for _ in 0..2000 {
        if black_box(false) {
            break;
        }
        sleep(ms(1));
    }
    for _ in 0..2000 {
        sleep(ms(1));
    }
    for _ in 0..2000 {
        sleep(ms(1));
    }

    loop {
        sleep(ms(1));
        break;
    }
    loop {
        if black_box(true) {
            return;
        }
        sleep(ms(1));
    }
}

#[test]
fn only_exits_of_this_loop() {
    'outer: for _ in 0..10 {
        // This return belongs to a closure, not to the surrounding function.
        let inner = || return;
        inner();
        // Only the labelled break exits the for loop. The other one exits its
        // nested loop; the implicit for/while exits are not source exits.
        loop {
            if black_box(true) {
                break 'outer;
            }
            break;
        }
        while black_box(false) {}
        sleep(ms(1));
    }
}

// Neither the return of `?` nor the loop/break of `.await` is a source exit.
#[test]
fn desugared_exits() {
    let _future = async {
        for _ in 0..10 {
            let _n = Ok::<_, ()>(1)?;
            std::future::ready(()).await;
            sleep(ms(1));
        }
        Ok::<_, ()>(())
    };
}
