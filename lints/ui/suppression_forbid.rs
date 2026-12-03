// compile-flags: --test
// edition:2024
// `evorch_unjustified_suppression` is forbidden by default, so the report of an
// exception that has no reason cannot itself be allowed away.
#![allow(dead_code)]

#[test]
#[allow(evorch_std_thread_sleep, evorch_unjustified_suppression)]
fn allow_of_the_report_itself() {
    std::thread::sleep(std::time::Duration::from_millis(1));
}
