//! SPIKE ONLY: the Unix names of this crate as types and signatures for a Windows `cargo check`.
//! Nothing here works; every call panics. It exists so that the errors behind the missing Unix
//! API become visible. See spike/README.md.
#![allow(unused_variables, non_camel_case_types, non_snake_case, clippy::all)]
#![cfg(windows)]
pub mod fd {
    pub use spike_std::os::fd::*;
}

pub mod io {
    use crate::fd::{AsFd, OwnedFd};
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct Errno(i32);
    macro_rules! errno { ($($name:ident = $value:literal),* $(,)?) => { impl Errno { $(pub const $name: Self = Self($value);)* } }; }
    errno!(PERM = 1, NOENT = 2, SRCH = 3, INTR = 4, IO = 5, BADF = 9, CHILD = 10, AGAIN = 11, WOULDBLOCK = 11,
        ACCESS = 13, BUSY = 16, EXIST = 17, XDEV = 18, NOTDIR = 20, ISDIR = 21, INVAL = 22, NOSPC = 28, PIPE = 32,
        NAMETOOLONG = 36, NOSYS = 38, NOTEMPTY = 39, LOOP = 40, OPNOTSUPP = 95, NOTSUP = 95);
    impl Errno {
        pub fn raw_os_error(self) -> i32 {
            self.0
        }
        pub fn from_raw_os_error(raw: i32) -> Self {
            Self(raw)
        }
        pub fn kind(self) -> std::io::ErrorKind {
            unimplemented!()
        }
        pub fn from_io_error(error: &std::io::Error) -> Option<Self> {
            unimplemented!()
        }
    }
    impl std::fmt::Display for Errno {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            unimplemented!()
        }
    }
    impl std::error::Error for Errno {}
    impl From<Errno> for std::io::Error {
        fn from(error: Errno) -> Self {
            unimplemented!()
        }
    }
    pub type Result<T> = std::result::Result<T, Errno>;
    bitflags::bitflags! {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct FdFlags: u32 { const CLOEXEC = 1; }
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct DupFlags: u32 { const CLOEXEC = 1; }
    }
    pub fn fcntl_getfd<F: AsFd>(fd: F) -> Result<FdFlags> {
        unimplemented!()
    }
    pub fn fcntl_setfd<F: AsFd>(fd: F, flags: FdFlags) -> Result<()> {
        unimplemented!()
    }
    pub fn fcntl_dupfd_cloexec<F: AsFd>(fd: F, min: i32) -> Result<OwnedFd> {
        unimplemented!()
    }
    pub fn dup<F: AsFd>(fd: F) -> Result<OwnedFd> {
        unimplemented!()
    }
    pub fn read<F: AsFd>(fd: F, buf: &mut [u8]) -> Result<usize> {
        unimplemented!()
    }
    pub fn write<F: AsFd>(fd: F, buf: &[u8]) -> Result<usize> {
        unimplemented!()
    }
}

pub mod path {
    use std::{ffi::{CStr, CString, OsStr, OsString}, path::{Path, PathBuf}};
    pub trait Arg {}
    macro_rules! args { ($($type:ty),*) => { $(impl Arg for $type {})* }; }
    args!(&str, String, &String, &Path, PathBuf, &PathBuf, &OsStr, OsString, &OsString, &CStr, CString, &CString, &[u8], Vec<u8>, &Vec<u8>);
}

pub mod fs {
    use crate::{fd::{AsFd, BorrowedFd, OwnedFd}, io::Result, path::Arg};
    use std::ffi::{CStr, CString};
    pub type RawMode = u32;
    bitflags::bitflags! {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub struct OFlags: u32 {
            const RDONLY = 0; const WRONLY = 1; const RDWR = 2; const CREATE = 0o100; const EXCL = 0o200;
            const TRUNC = 0o1000; const APPEND = 0o2000; const NONBLOCK = 0o4000; const DIRECTORY = 0o200000;
            const NOFOLLOW = 0o400000; const CLOEXEC = 0o2000000; const NOCTTY = 0o400; const ACCMODE = 3;
            #[cfg(any())] const PATH = 0;
        }
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub struct Mode: u32 {
            const RWXU = 0o700; const RUSR = 0o400; const WUSR = 0o200; const XUSR = 0o100;
            const RWXG = 0o70; const RGRP = 0o40; const WGRP = 0o20; const XGRP = 0o10; const RWXO = 0o7; const ROTH = 4; const WOTH = 2; const XOTH = 1;
        }
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub struct AtFlags: u32 {
            const SYMLINK_NOFOLLOW = 0x100; const REMOVEDIR = 0x200; const SYMLINK_FOLLOW = 0x400;
        }
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub struct RenameFlags: u32 { const NOREPLACE = 1; const EXCHANGE = 2; }
    }
    impl Mode {
        pub fn from_raw_mode(mode: RawMode) -> Self {
            unimplemented!()
        }
        pub fn as_raw_mode(self) -> RawMode {
            unimplemented!()
        }
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum FileType { RegularFile, Directory, Symlink, Fifo, Socket, CharacterDevice, BlockDevice, Unknown }
    impl FileType {
        pub fn from_raw_mode(mode: RawMode) -> Self {
            unimplemented!()
        }
        pub fn is_dir(self) -> bool {
            unimplemented!()
        }
        pub fn is_file(self) -> bool {
            unimplemented!()
        }
        pub fn is_symlink(self) -> bool {
            unimplemented!()
        }
    }
    #[derive(Debug, Clone, Copy)]
    pub struct Stat {
        pub st_dev: u64, pub st_ino: u64, pub st_nlink: u64, pub st_mode: u32, pub st_uid: u32, pub st_gid: u32,
        pub st_rdev: u64, pub st_size: i64, pub st_blksize: i64, pub st_blocks: i64, pub st_atime: i64,
        pub st_atime_nsec: u64, pub st_mtime: i64, pub st_mtime_nsec: u64, pub st_ctime: i64, pub st_ctime_nsec: u64,
    }
    #[derive(Debug, Clone, Copy)]
    pub struct StatVfs {
        pub f_bsize: u64, pub f_frsize: u64, pub f_blocks: u64, pub f_bfree: u64, pub f_bavail: u64,
        pub f_files: u64, pub f_ffree: u64, pub f_favail: u64, pub f_fsid: u64, pub f_namemax: u64,
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FlockOperation { LockShared, LockExclusive, Unlock, NonBlockingLockShared, NonBlockingLockExclusive, NonBlockingUnlock }
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct Dev(u64);
    pub const CWD: BorrowedFd<'static> = unsafe { BorrowedFd::borrow_raw(-1isize as *mut _) };

    #[derive(Debug)]
    pub struct Dir(OwnedFd);
    #[derive(Debug)]
    pub struct DirEntry(());
    impl Dir {
        pub fn read_from<F: AsFd>(fd: F) -> Result<Self> {
            unimplemented!()
        }
        pub fn new<F: Into<OwnedFd>>(fd: F) -> Result<Self> {
            unimplemented!()
        }
        pub fn read(&mut self) -> Option<Result<DirEntry>> {
            unimplemented!()
        }
        pub fn rewind(&mut self) {
            unimplemented!()
        }
        pub fn fd(&self) -> Result<BorrowedFd<'_>> {
            unimplemented!()
        }
    }
    impl Iterator for Dir {
        type Item = Result<DirEntry>;
        fn next(&mut self) -> Option<Self::Item> {
            unimplemented!()
        }
    }
    impl DirEntry {
        pub fn file_name(&self) -> &CStr {
            unimplemented!()
        }
        pub fn file_type(&self) -> FileType {
            unimplemented!()
        }
        pub fn ino(&self) -> u64 {
            unimplemented!()
        }
    }
    pub fn open<P: Arg>(path: P, flags: OFlags, mode: Mode) -> Result<OwnedFd> {
        unimplemented!()
    }
    pub fn openat<P: Arg, F: AsFd>(dir: F, path: P, flags: OFlags, mode: Mode) -> Result<OwnedFd> {
        unimplemented!()
    }
    pub fn unlinkat<P: Arg, F: AsFd>(dir: F, path: P, flags: AtFlags) -> Result<()> {
        unimplemented!()
    }
    pub fn mkdirat<P: Arg, F: AsFd>(dir: F, path: P, mode: Mode) -> Result<()> {
        unimplemented!()
    }
    pub fn mknodat<P: Arg, F: AsFd>(dir: F, path: P, kind: FileType, mode: Mode, dev: u64) -> Result<()> {
        unimplemented!()
    }
    pub fn statat<P: Arg, F: AsFd>(dir: F, path: P, flags: AtFlags) -> Result<Stat> {
        unimplemented!()
    }
    pub fn readlinkat<P: Arg, F: AsFd, B: Into<Vec<u8>>>(dir: F, path: P, reuse: B) -> Result<CString> {
        unimplemented!()
    }
    pub fn renameat<P: Arg, Q: Arg, F: AsFd, G: AsFd>(from: F, old: P, to: G, new: Q) -> Result<()> {
        unimplemented!()
    }
    pub fn renameat_with<P: Arg, Q: Arg, F: AsFd, G: AsFd>(from: F, old: P, to: G, new: Q, flags: RenameFlags) -> Result<()> {
        unimplemented!()
    }
    pub fn linkat<P: Arg, Q: Arg, F: AsFd, G: AsFd>(from: F, old: P, to: G, new: Q, flags: AtFlags) -> Result<()> {
        unimplemented!()
    }
    pub fn fstat<F: AsFd>(fd: F) -> Result<Stat> {
        unimplemented!()
    }
    pub fn stat<P: Arg>(path: P) -> Result<Stat> {
        unimplemented!()
    }
    pub fn lstat<P: Arg>(path: P) -> Result<Stat> {
        unimplemented!()
    }
    pub fn statvfs<P: Arg>(path: P) -> Result<StatVfs> {
        unimplemented!()
    }
    pub fn fstatvfs<F: AsFd>(fd: F) -> Result<StatVfs> {
        unimplemented!()
    }
    pub fn fchmod<F: AsFd>(fd: F, mode: Mode) -> Result<()> {
        unimplemented!()
    }
    pub fn fsync<F: AsFd>(fd: F) -> Result<()> {
        unimplemented!()
    }
    pub fn ftruncate<F: AsFd>(fd: F, len: u64) -> Result<()> {
        unimplemented!()
    }
    pub fn flock<F: AsFd>(fd: F, operation: FlockOperation) -> Result<()> {
        unimplemented!()
    }
    pub fn fcntl_getfl<F: AsFd>(fd: F) -> Result<OFlags> {
        unimplemented!()
    }
    pub fn fcntl_setfl<F: AsFd>(fd: F, flags: OFlags) -> Result<()> {
        unimplemented!()
    }
}

pub mod process {
    use crate::io::Result;
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct Pid(std::num::NonZeroI32);
    impl Pid {
        pub fn from_raw(raw: i32) -> Option<Self> {
            unimplemented!()
        }
        pub fn from_child(child: &std::process::Child) -> Self {
            unimplemented!()
        }
        pub fn as_raw_nonzero(self) -> std::num::NonZeroI32 {
            self.0
        }
        pub fn as_raw_pid(self) -> i32 {
            unimplemented!()
        }
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct Uid(u32);
    impl Uid {
        pub const ROOT: Self = Self(0);
        pub fn as_raw(self) -> u32 {
            self.0
        }
        pub fn is_root(self) -> bool {
            unimplemented!()
        }
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct Signal(i32);
    impl Signal {
        pub const INT: Self = Self(2);
        pub const KILL: Self = Self(9);
        pub const TERM: Self = Self(15);
        pub const STOP: Self = Self(19);
        pub const CONT: Self = Self(18);
        pub fn as_raw(self) -> i32 {
            self.0
        }
    }
    bitflags::bitflags! {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct WaitIdOptions: u32 { const EXITED = 4; const NOHANG = 1; const NOWAIT = 0x01000000; }
    }
    #[derive(Debug, Clone, Copy)]
    pub enum WaitId { All, Pid(Pid), Pgid(Option<Pid>) }
    #[derive(Debug, Clone, Copy)]
    pub struct WaitIdStatus(());
    impl WaitIdStatus {
        pub fn exited(&self) -> bool {
            unimplemented!()
        }
        pub fn exit_status(&self) -> Option<i32> {
            unimplemented!()
        }
        pub fn terminating_signal(&self) -> Option<i32> {
            unimplemented!()
        }
    }
    pub fn waitid(id: WaitId, options: WaitIdOptions) -> Result<Option<WaitIdStatus>> {
        unimplemented!()
    }
    pub fn geteuid() -> Uid {
        unimplemented!()
    }
    pub fn getuid() -> Uid {
        unimplemented!()
    }
    pub fn getpid() -> Pid {
        unimplemented!()
    }
    pub fn setsid() -> Result<Pid> {
        unimplemented!()
    }
    pub fn kill_process(pid: Pid, signal: Signal) -> Result<()> {
        unimplemented!()
    }
    pub fn kill_process_group(pid: Pid, signal: Signal) -> Result<()> {
        unimplemented!()
    }
    pub fn test_kill_process(pid: Pid) -> Result<()> {
        unimplemented!()
    }
    pub fn test_kill_process_group(pid: Pid) -> Result<()> {
        unimplemented!()
    }
}
