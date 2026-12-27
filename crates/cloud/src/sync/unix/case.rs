//! Whether the volume of the root tells `a` from `A`, which decides how the ignore rules
//! compare names.
//!
//! The answer comes from queries on the descriptor of the root alone: no name is looked up, so
//! nothing that is created, removed or linked in the project changes it. A volume that is not
//! proven either way is read both ways.
//!
//! On Linux only ext2, ext3, ext4 and f2fs are decided. They compare the names of a directory
//! without case only when it has the casefold flag, which `FS_IOC_GETFLAGS` reports.

use std::os::fd::AsFd;

use super::hook;

/// How the ignore rules compare names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sync) enum CaseMode {
    /// The volume tells `a` from `A`.
    Sensitive,
    /// The volume takes `a` and `A` for one name.
    Insensitive,
    /// Not known: an entry is excluded when either of the two readings excludes it.
    Both,
}

impl CaseMode {
    /// One element for each reading of the rules: whether it ignores the case of ASCII
    /// letters.
    pub(super) fn readings(self) -> &'static [bool] {
        match self {
            Self::Sensitive => &[false],
            Self::Insensitive => &[true],
            Self::Both => &[false, true],
        }
    }
}

/// The mode of the volume that holds `dir`, which is open for reading.
pub(in crate::sync) fn of(dir: &impl AsFd) -> CaseMode {
    hook::case_mode().unwrap_or_else(|| query(dir))
}

#[cfg(target_vendor = "apple")]
fn query(dir: &impl AsFd) -> CaseMode {
    use std::os::fd::AsRawFd;

    // SAFETY: `fpathconf` takes a descriptor and a number and touches no memory of the
    // caller; `dir` keeps the descriptor open for the call.
    #[allow(unsafe_code)]
    let answer = unsafe { libc::fpathconf(dir.as_fd().as_raw_fd(), libc::_PC_CASE_SENSITIVE) };
    #[allow(clippy::useless_conversion)] // `c_long` is not `i64` on every platform.
    classify_apple(i64::from(answer))
}

#[cfg(target_os = "linux")]
fn query(dir: &impl AsFd) -> CaseMode {
    // `f_type` has another type on some architectures; the magic numbers are 32 bits wide.
    #[allow(clippy::unnecessary_cast)]
    let magic = rustix::fs::fstatfs(dir).ok().map(|stat| stat.f_type as u32);
    let flags = match magic {
        Some(EXT_MAGIC | F2FS_MAGIC) => rustix::fs::ioctl_getflags(dir)
            .ok()
            .map(|flags| flags.bits()),
        _ => None,
    };
    classify_linux(magic, flags)
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn query(_dir: &impl AsFd) -> CaseMode {
    CaseMode::Both
}

/// `answer` is what `fpathconf` gave for `_PC_CASE_SENSITIVE`, -1 when it gave none.
#[cfg(any(target_vendor = "apple", test))]
pub(in crate::sync) fn classify_apple(answer: i64) -> CaseMode {
    match answer {
        1 => CaseMode::Sensitive,
        0 => CaseMode::Insensitive,
        _ => CaseMode::Both,
    }
}

/// ext2, ext3 and ext4 share one magic number.
#[cfg(any(target_os = "linux", test))]
const EXT_MAGIC: u32 = 0xEF53;
#[cfg(any(target_os = "linux", test))]
const F2FS_MAGIC: u32 = 0xF2F5_2010;
/// The flag of a casefolded directory, as `FS_IOC_GETFLAGS` reports it.
#[cfg(any(target_os = "linux", test))]
const FS_CASEFOLD_FL: u32 = 0x4000_0000;

/// `magic` is the filesystem type `fstatfs` gave and `flags` what `FS_IOC_GETFLAGS` gave,
/// each `None` when there was no answer.
#[cfg(any(target_os = "linux", test))]
pub(in crate::sync) fn classify_linux(magic: Option<u32>, flags: Option<u32>) -> CaseMode {
    match (magic, flags) {
        (Some(EXT_MAGIC | F2FS_MAGIC), Some(flags)) => {
            if flags & FS_CASEFOLD_FL == 0 {
                CaseMode::Sensitive
            } else {
                CaseMode::Insensitive
            }
        }
        _ => CaseMode::Both,
    }
}
