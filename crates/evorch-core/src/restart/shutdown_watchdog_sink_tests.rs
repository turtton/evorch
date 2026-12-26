//! Diagnostic/lifetime leaf units, not production-composition evidence.
use super::test_clock::{self, TestClock};
use libc::{close, fcntl, grantpt, posix_openpt, unlockpt};
use std::{
    ffi::c_char,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::net::UnixStream,
    },
    process::{Child, Command, Stdio},
};
unsafe extern "C" {
    // glibc, and macOS since 13.4; the `libc` crate does not declare it for macOS.
    fn ptsname_r(fd: libc::c_int, name: *mut c_char, len: usize) -> libc::c_int;
}
/// macOS also reports `FWASWRITTEN` (`<sys/fcntl.h>`), which the kernel sets once a description
/// was written; it is not a flag anyone can set.
const WAS_WRITTEN: i32 = if cfg!(target_os = "macos") {
    0x10000
} else {
    0
};
fn flags(fd: &impl AsRawFd) -> i32 {
    let flags = unsafe { fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    assert!(flags >= 0);
    flags & !WAS_WRITTEN
}
fn nonblock(fd: &impl AsRawFd, enabled: bool) {
    let old = flags(fd);
    let bit = libc::O_NONBLOCK;
    assert_eq!(
        unsafe {
            fcntl(
                fd.as_raw_fd(),
                libc::F_SETFL,
                if enabled { old | bit } else { old & !bit },
            )
        },
        0
    );
}
/// Linux writes the diagnostic through a second description of a pipe and with MSG_DONTWAIT to a
/// socket; macOS makes the shared description nonblocking just before `_exit(74)` instead.
/// Nothing else may change.
fn flags_after_expiry(before: i32) -> i32 {
    if cfg!(target_os = "macos") {
        before | libc::O_NONBLOCK
    } else {
        before
    }
}
fn fill(writer: &mut (impl Write + AsRawFd)) {
    nonblock(writer, true);
    for _ in 0..1024 {
        match writer.write(&[b'x'; 16384]) {
            Ok(n) => assert!(n > 0),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                nonblock(writer, false);
                return;
            }
            Err(error) => panic!("fill: {error}"),
        }
    }
    panic!("sink unexpectedly accepted over 16 MiB");
}
struct Reap(Child);
impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
/// Both diagnostics ride the same sink: (kind, its fixed text).
const KINDS: [(&str, &str); 2] = [
    ("planned", "planned shutdown exceeded 10s"),
    ("normal", "shutdown exceeded 85s"),
];
fn child(kind: &str, case: &str, stderr: Stdio) -> Reap {
    Reap(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "restart::shutdown_watchdog_tests::sink_tests::sink_child",
                "--ignored",
                "--nocapture",
            ])
            .env("EVORCH_MASKED_TEST_CHILD", "1")
            .env("EVORCH_WATCHDOG_SINK", case)
            .env("EVORCH_WATCHDOG_KIND", kind)
            .env("TOKIO_WORKER_THREADS", "2")
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .unwrap(),
    )
}
fn expired(child: &mut Reap) {
    assert_eq!(child.0.wait().unwrap().code(), Some(74));
}
#[test]
fn diagnostic_pipe_full_and_disconnected_never_block_or_change_stderr_flags() {
    for (kind, text) in KINDS {
        for case in ["pipe", "full", "disconnected"] {
            let (reader, mut writer) = io::pipe().unwrap();
            if case == "full" {
                fill(&mut writer);
            }
            let before = flags(&writer);
            let mut reader = if case == "disconnected" {
                drop(reader);
                None
            } else {
                Some(reader)
            };
            let mut process = child(kind, case, writer.try_clone().unwrap().into());
            expired(&mut process);
            assert_eq!(
                flags(&writer),
                flags_after_expiry(before),
                "{kind}/{case} changed original OFD flags"
            );
            drop(writer);
            if let Some(reader) = &mut reader {
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes).unwrap();
                let diagnostic = String::from_utf8_lossy(&bytes).contains(text);
                assert_eq!(diagnostic, case == "pipe", "{kind}/{case}");
            }
        }
    }
}
#[test]
fn diagnostic_socket_full_and_disconnected_never_block_or_sigpipe() {
    for (kind, text) in KINDS {
        for case in ["socket", "full", "disconnected"] {
            let (reader, mut writer) = UnixStream::pair().unwrap();
            if case == "full" {
                fill(&mut writer);
            }
            let before = flags(&writer);
            let mut reader = if case == "disconnected" {
                drop(reader);
                None
            } else {
                Some(reader)
            };
            let stderr: std::os::fd::OwnedFd = writer.try_clone().unwrap().into();
            let mut process = child(kind, case, stderr.into());
            expired(&mut process);
            assert_eq!(flags(&writer), flags_after_expiry(before));
            drop(writer);
            if let Some(reader) = &mut reader {
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes).unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&bytes).contains(text),
                    case == "socket",
                    "{kind}/{case}"
                );
            }
        }
    }
}
#[test]
fn diagnostic_omits_regular_tty_and_closed_stderr() {
    for (kind, _) in KINDS {
        omits_regular_tty_and_closed_stderr(kind);
    }
}
fn omits_regular_tty_and_closed_stderr(kind: &str) {
    let file = tempfile::tempfile().unwrap();
    let before = flags(&file);
    let mut process = child(kind, "file", file.try_clone().unwrap().into());
    expired(&mut process);
    assert_eq!(file.metadata().unwrap().len(), 0);
    assert_eq!(flags(&file), before);
    let fd = unsafe { posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    assert!(fd >= 0, "posix_openpt: {}", io::Error::last_os_error());
    let mut master = unsafe { File::from_raw_fd(fd) };
    assert_eq!(unsafe { grantpt(fd) }, 0);
    assert_eq!(unsafe { unlockpt(fd) }, 0);
    let mut name = [0 as c_char; 128];
    assert_eq!(unsafe { ptsname_r(fd, name.as_mut_ptr(), name.len()) }, 0);
    let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }
        .to_str()
        .unwrap();
    let slave = OpenOptions::new().write(true).open(name).unwrap();
    let before = flags(&slave);
    let mut process = child(kind, "tty", slave.try_clone().unwrap().into());
    expired(&mut process);
    assert_eq!(flags(&slave), before);
    nonblock(&master, true);
    assert_eq!(
        master.read(&mut [0u8; 64]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(slave);
    let mut process = child(kind, "closed", Stdio::null());
    expired(&mut process);
}
#[test]
#[ignore = "subprocess-only diagnostic unit: deliberately _exit(74)"]
fn sink_child() {
    let mask = crate::signal_test_entry::mask();
    let inbox = mask.inbox().unwrap();
    // Close only after obtaining the real inbox, so no fake fd can reuse 2.
    if std::env::var("EVORCH_WATCHDOG_SINK").unwrap() == "closed" {
        assert_eq!(unsafe { close(2) }, 0);
    }
    let kind = std::env::var("EVORCH_WATCHDOG_KIND").unwrap();
    let clock = TestClock::default();
    let controlled = clock.clone();
    let _: io::Result<()> = clock
        .run_with_inbox((), inbox, |(), _, _inbox, observer| {
            let due = if kind == "planned" {
                observer.capture_started();
                test_clock::PLANNED_NS
            } else {
                test_clock::NORMAL_NS
            };
            test_clock::signal(&observer);
            assert_eq!(test_clock::parts(test_clock::deadline(&observer)).0, due);
            controlled.advance_to(due, &observer);
            loop {
                std::thread::park();
            }
        })
        .unwrap_or_else(|failure| panic!("setup: {}", failure.error));
    panic!("expiry returned");
}
