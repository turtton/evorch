//! What can be seen of a running product from outside, on macOS: the kernel's process table
//! (`proc_listpids`, `proc_pidinfo` through `sandbox::group`), since there is no `/proc`.
use sandbox::group::{Kernel, Source};
use std::{
    collections::BTreeSet,
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProcInfo {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    /// The start time in microseconds: with the pid, names one process incarnation.
    pub start_ticks: u64,
    /// `Z` for a zombie, `R` otherwise (the table tells no more apart).
    pub state: char,
    pub exe: Option<PathBuf>,
}

/// The executable a process was started from (`proc_pidpath`).
pub fn exe(pid: i32) -> Option<PathBuf> {
    let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the kernel writes at most `buffer.len()` bytes of the path into `buffer`.
    let written =
        unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if written <= 0 {
        return None;
    }
    buffer.truncate(written as usize);
    Some(PathBuf::from(std::ffi::OsString::from_vec(buffer)))
}

pub fn process(pid: i32) -> Option<ProcInfo> {
    let found = Kernel.process(u32::try_from(pid).ok()?).ok()??;
    Some(ProcInfo {
        pid,
        ppid: found.ppid as i32,
        pgid: found.pgid as i32,
        start_ticks: found.start,
        state: if found.zombie { 'Z' } else { 'R' },
        exe: exe(pid),
    })
}

pub fn group(pgid: i32) -> Vec<ProcInfo> {
    let Ok(pgid) = u32::try_from(pgid) else {
        return Vec::new();
    };
    Kernel
        .members(pgid)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|pid| process(pid as i32))
        .collect()
}

/// Every descendant of `root` by parent links (not including `root`), whatever process group it
/// moved to.
pub fn descendants(root: i32) -> Vec<ProcInfo> {
    let all: Vec<ProcInfo> = sandbox::group::all_pids()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|pid| process(pid as i32))
        .collect();
    let mut found: BTreeSet<i32> = BTreeSet::from([root]);
    loop {
        let before = found.len();
        for p in &all {
            if found.contains(&p.ppid) {
                found.insert(p.pid);
            }
        }
        if found.len() == before {
            break;
        }
    }
    all.into_iter()
        .filter(|p| p.pid != root && found.contains(&p.pid))
        .collect()
}

/// A process is gone only when its pid no longer names the same incarnation.
pub fn is_gone(p: &ProcInfo) -> bool {
    process(p.pid).is_none_or(|now| now.start_ticks != p.start_ticks)
}

/// Same file, by device and inode (never by path text).
pub fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}
