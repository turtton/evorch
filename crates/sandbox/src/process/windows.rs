//! Adapt Tokio's optional process handle to the shared Windows Job owner.
use std::{io, os::windows::io::BorrowedHandle};
pub(crate) use windows_security::job::{
    Pid, ProcessGroup, apply_launch_policy, has_exited, wait_for_exit,
};

fn handle(child: &tokio::process::Child) -> Option<BorrowedHandle<'_>> {
    // SAFETY: the child's shared borrow prevents a mutable wait or drop.
    Some(unsafe { BorrowedHandle::borrow_raw(child.raw_handle()?) })
}

pub(crate) fn unreaped_pid(child: &tokio::process::Child) -> Option<Pid> {
    Pid::duplicate(handle(child)?).ok()
}

pub(crate) fn assign(child: &tokio::process::Child) -> io::Result<ProcessGroup> {
    ProcessGroup::assign(
        handle(child).ok_or_else(|| io::Error::other("child is no longer available"))?,
    )
}
