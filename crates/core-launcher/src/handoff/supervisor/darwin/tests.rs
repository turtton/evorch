use super::*;
use std::cell::Cell;

const CANDIDATE: i32 = 4242;
const CANDIDATE_STATUS: i32 = 3;

thread_local! {
    static CALLS: Cell<u32> = const { Cell::new(0) };
}

/// A candidate whose exit note arrived before it became a zombie: one interrupted wait, then a
/// non-blocking wait finds no status yet, and only a blocking wait returns it.
unsafe extern "C" fn status_after_the_note(
    _: libc::idtype_t,
    id: libc::id_t,
    info: *mut libc::siginfo_t,
    options: libc::c_int,
) -> libc::c_int {
    let call = CALLS.with(|calls| {
        calls.set(calls.get() + 1);
        calls.get()
    });
    assert_eq!(id, CANDIDATE as libc::id_t);
    assert_ne!(options & libc::WNOWAIT, 0, "the leader stays unreaped");
    if call == 1 {
        unsafe { *libc::__error() = libc::EINTR };
        return -1;
    }
    if options & libc::WNOHANG == 0 {
        unsafe {
            (*info).si_pid = CANDIDATE;
            (*info).si_code = libc::CLD_EXITED;
            (*info).si_status = CANDIDATE_STATUS;
        }
    }
    0
}

#[test]
fn a_candidate_noted_before_its_status_is_waitable_reports_its_own_status() {
    CALLS.with(|calls| calls.set(0));
    let status = unsafe { noted_exit(CANDIDATE, status_after_the_note) };
    assert_eq!(status, Some(CANDIDATE_STATUS));
    assert_eq!(CALLS.with(Cell::get), 2, "the interrupted wait was retried");
}

#[test]
fn a_candidate_exit_is_never_read_as_the_deadline() {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    info.si_code = libc::CLD_EXITED;
    info.si_status = EXIT_DEADLINE;
    assert_eq!(status(&info), EXIT_FAILURE);
    info.si_code = libc::CLD_KILLED;
    assert_eq!(status(&info), 128);
}
