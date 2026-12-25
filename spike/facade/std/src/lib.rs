//! SPIKE ONLY: the Unix names of this crate as types and signatures for a Windows `cargo check`.
//! Nothing here works; every call panics. It exists so that the errors behind the missing Unix
//! API become visible. See spike/README.md.
#![allow(unused_variables, non_camel_case_types, non_snake_case, clippy::all)]
#![cfg(windows)]
pub use ::std::*;

pub mod os {
    pub use ::std::os::*;

    pub mod fd {
        use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, IntoRawHandle};
        pub type RawFd = i32;
        pub type OwnedFd = std::os::windows::io::OwnedHandle;
        pub type BorrowedFd<'a> = std::os::windows::io::BorrowedHandle<'a>;
        pub trait AsFd {
            fn as_fd(&self) -> BorrowedFd<'_>;
        }
        impl<T: AsFd + ?Sized> AsFd for &T {
            fn as_fd(&self) -> BorrowedFd<'_> {
                unimplemented!()
            }
        }
        impl<T: AsFd> AsFd for std::sync::Arc<T> {
            fn as_fd(&self) -> BorrowedFd<'_> {
                unimplemented!()
            }
        }
        macro_rules! descriptors {
            ($($type:ty),* $(,)?) => { $(impl AsFd for $type {
                fn as_fd(&self) -> BorrowedFd<'_> {
                    self.as_handle()
                }
            })* };
        }
        descriptors!(
            std::fs::File,
            std::os::windows::io::OwnedHandle,
            std::os::windows::io::BorrowedHandle<'_>,
            std::process::ChildStdin,
            std::process::ChildStdout,
            std::process::ChildStderr,
            std::io::PipeReader,
            std::io::PipeWriter,
            std::io::Stdin,
            std::io::Stdout,
            std::io::Stderr,
            super::unix::net::UnixStream,
        );
        pub trait AsRawFd {
            fn as_raw_fd(&self) -> RawFd;
        }
        impl<T: AsRawHandle> AsRawFd for T {
            fn as_raw_fd(&self) -> RawFd {
                unimplemented!()
            }
        }
        pub trait FromRawFd: Sized {
            /// # Safety
            /// Never call it.
            unsafe fn from_raw_fd(fd: RawFd) -> Self {
                unimplemented!()
            }
        }
        impl<T: FromRawHandle> FromRawFd for T {}
        pub trait IntoRawFd: Sized {
            fn into_raw_fd(self) -> RawFd {
                unimplemented!()
            }
        }
        impl<T: IntoRawHandle> IntoRawFd for T {}
        pub trait BorrowRaw<'a> {
            /// # Safety
            /// Never call it.
            unsafe fn borrow_raw(fd: RawFd) -> BorrowedFd<'a> {
                unimplemented!()
            }
        }
    }

    pub mod unix {
        pub mod prelude {
            pub use super::{ffi::*, fs::*, io::*, process::*};
        }
        pub mod io {
            pub use crate::os::fd::*;
        }
        pub mod ffi {
            use std::ffi::{OsStr, OsString};
            pub trait OsStrExt {
                fn from_bytes(slice: &[u8]) -> &Self;
                fn as_bytes(&self) -> &[u8];
            }
            impl OsStrExt for OsStr {
                fn from_bytes(slice: &[u8]) -> &Self {
                    unimplemented!()
                }
                fn as_bytes(&self) -> &[u8] {
                    unimplemented!()
                }
            }
            pub trait OsStringExt {
                fn from_vec(vec: Vec<u8>) -> Self;
                fn into_vec(self) -> Vec<u8>;
            }
            impl OsStringExt for OsString {
                fn from_vec(vec: Vec<u8>) -> Self {
                    unimplemented!()
                }
                fn into_vec(self) -> Vec<u8> {
                    unimplemented!()
                }
            }
        }
        pub mod fs {
            use std::{
                fs::{DirBuilder, DirEntry, File, FileType, Metadata, OpenOptions, Permissions},
                io,
                path::Path,
            };
            macro_rules! numbers {
                ($trait:ident for $type:ty { $($name:ident: $out:ty),* $(,)? }) => {
                    pub trait $trait { $(fn $name(&self) -> $out;)* }
                    impl $trait for $type { $(fn $name(&self) -> $out { unimplemented!() })* }
                };
            }
            numbers!(MetadataExt for Metadata {
                dev: u64, ino: u64, mode: u32, nlink: u64, uid: u32, gid: u32, rdev: u64, size: u64,
                atime: i64, atime_nsec: i64, mtime: i64, mtime_nsec: i64, ctime: i64, ctime_nsec: i64,
                blksize: u64, blocks: u64,
            });
            numbers!(FileTypeExt for FileType {
                is_socket: bool, is_fifo: bool, is_block_device: bool, is_char_device: bool,
            });
            numbers!(DirEntryExt for DirEntry { ino: u64 });
            pub trait PermissionsExt {
                fn mode(&self) -> u32;
                fn set_mode(&mut self, mode: u32);
                fn from_mode(mode: u32) -> Self;
            }
            impl PermissionsExt for Permissions {
                fn mode(&self) -> u32 {
                    unimplemented!()
                }
                fn set_mode(&mut self, mode: u32) {
                    unimplemented!()
                }
                fn from_mode(mode: u32) -> Self {
                    unimplemented!()
                }
            }
            pub trait OpenOptionsExt {
                fn mode(&mut self, mode: u32) -> &mut Self;
                fn custom_flags(&mut self, flags: i32) -> &mut Self;
            }
            impl OpenOptionsExt for OpenOptions {
                fn mode(&mut self, mode: u32) -> &mut Self {
                    unimplemented!()
                }
                fn custom_flags(&mut self, flags: i32) -> &mut Self {
                    unimplemented!()
                }
            }
            pub trait DirBuilderExt {
                fn mode(&mut self, mode: u32) -> &mut Self;
            }
            impl DirBuilderExt for DirBuilder {
                fn mode(&mut self, mode: u32) -> &mut Self {
                    unimplemented!()
                }
            }
            pub trait FileExt {
                fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
                fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
                fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize>;
                fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;
            }
            impl FileExt for File {
                fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
                    unimplemented!()
                }
                fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
                    unimplemented!()
                }
                fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
                    unimplemented!()
                }
                fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
                    unimplemented!()
                }
            }
            pub fn symlink<P: AsRef<Path>, Q: AsRef<Path>>(original: P, link: Q) -> io::Result<()> {
                unimplemented!()
            }
            pub fn chown<P: AsRef<Path>>(dir: P, uid: Option<u32>, gid: Option<u32>) -> io::Result<()> {
                unimplemented!()
            }
        }
        pub mod process {
            use std::{
                ffi::OsStr,
                io,
                process::{Command, ExitStatus},
            };
            pub trait CommandExt {
                fn uid(&mut self, id: u32) -> &mut Command;
                fn gid(&mut self, id: u32) -> &mut Command;
                /// # Safety
                /// Never call it.
                unsafe fn pre_exec<F: FnMut() -> io::Result<()> + Send + Sync + 'static>(
                    &mut self,
                    f: F,
                ) -> &mut Command;
                fn exec(&mut self) -> io::Error;
                fn arg0<S: AsRef<OsStr>>(&mut self, arg: S) -> &mut Command;
                fn process_group(&mut self, pgroup: i32) -> &mut Command;
            }
            impl CommandExt for Command {
                fn uid(&mut self, id: u32) -> &mut Command {
                    unimplemented!()
                }
                fn gid(&mut self, id: u32) -> &mut Command {
                    unimplemented!()
                }
                unsafe fn pre_exec<F: FnMut() -> io::Result<()> + Send + Sync + 'static>(
                    &mut self,
                    f: F,
                ) -> &mut Command {
                    unimplemented!()
                }
                fn exec(&mut self) -> io::Error {
                    unimplemented!()
                }
                fn arg0<S: AsRef<OsStr>>(&mut self, arg: S) -> &mut Command {
                    unimplemented!()
                }
                fn process_group(&mut self, pgroup: i32) -> &mut Command {
                    unimplemented!()
                }
            }
            pub trait ExitStatusExt: Sized {
                fn from_raw(raw: i32) -> Self;
                fn signal(&self) -> Option<i32>;
                fn core_dumped(&self) -> bool;
                fn into_raw(self) -> i32;
            }
            impl ExitStatusExt for ExitStatus {
                fn from_raw(raw: i32) -> Self {
                    unimplemented!()
                }
                fn signal(&self) -> Option<i32> {
                    unimplemented!()
                }
                fn core_dumped(&self) -> bool {
                    unimplemented!()
                }
                fn into_raw(self) -> i32 {
                    unimplemented!()
                }
            }
            pub fn parent_id() -> u32 {
                unimplemented!()
            }
        }
        pub mod net {
            use crate::os::fd::OwnedFd;
            use std::{
                io::{self, Read, Write},
                net::Shutdown,
                path::Path,
                time::Duration,
            };
            #[derive(Debug)]
            pub struct SocketAddr(());
            impl SocketAddr {
                pub fn as_pathname(&self) -> Option<&Path> {
                    unimplemented!()
                }
            }
            #[derive(Debug)]
            pub struct UnixStream(OwnedFd);
            impl std::os::windows::io::AsHandle for UnixStream {
                fn as_handle(&self) -> std::os::windows::io::BorrowedHandle<'_> {
                    self.0.as_handle()
                }
            }
            impl std::os::windows::io::AsRawHandle for UnixStream {
                fn as_raw_handle(&self) -> std::os::windows::io::RawHandle {
                    self.0.as_raw_handle()
                }
            }
            impl From<UnixStream> for OwnedFd {
                fn from(stream: UnixStream) -> Self {
                    stream.0
                }
            }
            impl From<OwnedFd> for UnixStream {
                fn from(fd: OwnedFd) -> Self {
                    Self(fd)
                }
            }
            impl UnixStream {
                pub fn connect<P: AsRef<Path>>(path: P) -> io::Result<Self> {
                    unimplemented!()
                }
                pub fn pair() -> io::Result<(Self, Self)> {
                    unimplemented!()
                }
                pub fn try_clone(&self) -> io::Result<Self> {
                    unimplemented!()
                }
                pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
                    unimplemented!()
                }
                pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
                    unimplemented!()
                }
                pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
                    unimplemented!()
                }
                pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
                    unimplemented!()
                }
            }
            macro_rules! streams {
                ($($type:ty),*) => { $(
                    impl Read for $type {
                        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> { unimplemented!() }
                    }
                    impl Write for $type {
                        fn write(&mut self, buf: &[u8]) -> io::Result<usize> { unimplemented!() }
                        fn flush(&mut self) -> io::Result<()> { unimplemented!() }
                    }
                )* };
            }
            streams!(UnixStream, &UnixStream);
            #[derive(Debug)]
            pub struct UnixListener(OwnedFd);
            impl UnixListener {
                pub fn bind<P: AsRef<Path>>(path: P) -> io::Result<Self> {
                    unimplemented!()
                }
                pub fn accept(&self) -> io::Result<(UnixStream, SocketAddr)> {
                    unimplemented!()
                }
                pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
                    unimplemented!()
                }
                pub fn incoming(&self) -> impl Iterator<Item = io::Result<UnixStream>> + '_ {
                    std::iter::empty()
                }
            }
        }
    }
}
