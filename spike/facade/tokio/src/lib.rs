//! SPIKE ONLY: the Unix names of this crate as types and signatures for a Windows `cargo check`.
//! Nothing here works; every call panics. It exists so that the errors behind the missing Unix
//! API become visible. See spike/README.md.
#![allow(unused_variables, non_camel_case_types, non_snake_case, clippy::all)]
#![cfg(windows)]
pub use ::tokio::*;

pub mod signal {
    pub use ::tokio::signal::*;
    pub mod unix {
        use std::{io, task::{Context, Poll}};
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub struct SignalKind(i32);
        impl SignalKind {
            pub const fn from_raw(raw: i32) -> Self {
                Self(raw)
            }
            pub const fn hangup() -> Self {
                Self(1)
            }
            pub const fn interrupt() -> Self {
                Self(2)
            }
            pub const fn terminate() -> Self {
                Self(15)
            }
            pub const fn child() -> Self {
                Self(17)
            }
        }
        #[derive(Debug)]
        pub struct Signal(());
        impl Signal {
            pub async fn recv(&mut self) -> Option<()> {
                unimplemented!()
            }
            pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<()>> {
                unimplemented!()
            }
        }
        pub fn signal(kind: SignalKind) -> io::Result<Signal> {
            unimplemented!()
        }
    }
}

pub mod net {
    pub use ::tokio::net::*;
    use ::tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use spike_std::os::unix::net as sync;
    use std::{
        io,
        path::Path,
        pin::Pin,
        task::{Context, Poll},
    };

    #[derive(Debug)]
    pub struct UnixStream(());
    #[derive(Debug)]
    pub struct UnixListener(());
    impl UnixStream {
        pub async fn connect<P: AsRef<Path>>(path: P) -> io::Result<Self> {
            unimplemented!()
        }
        pub fn pair() -> io::Result<(Self, Self)> {
            unimplemented!()
        }
        pub fn from_std(stream: sync::UnixStream) -> io::Result<Self> {
            unimplemented!()
        }
        pub fn into_std(self) -> io::Result<sync::UnixStream> {
            unimplemented!()
        }
        pub fn into_split(self) -> (unix::OwnedReadHalf, unix::OwnedWriteHalf) {
            unimplemented!()
        }
        pub fn peer_cred(&self) -> io::Result<unix::UCred> {
            unimplemented!()
        }
    }
    impl UnixListener {
        pub fn bind<P: AsRef<Path>>(path: P) -> io::Result<Self> {
            unimplemented!()
        }
        pub fn from_std(listener: sync::UnixListener) -> io::Result<Self> {
            unimplemented!()
        }
        pub async fn accept(&self) -> io::Result<(UnixStream, unix::SocketAddr)> {
            unimplemented!()
        }
    }
    macro_rules! read {
        ($($type:ty),*) => { $(impl AsyncRead for $type {
            fn poll_read(self: Pin<&mut Self>, _: &mut Context<'_>, _: &mut ReadBuf<'_>) -> Poll<io::Result<()>> { unimplemented!() }
        })* };
    }
    macro_rules! write {
        ($($type:ty),*) => { $(impl AsyncWrite for $type {
            fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> { unimplemented!() }
            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> { unimplemented!() }
            fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> { unimplemented!() }
        })* };
    }
    read!(UnixStream, unix::OwnedReadHalf);
    write!(UnixStream, unix::OwnedWriteHalf);
    pub mod unix {
        #[derive(Debug)]
        pub struct OwnedReadHalf(());
        #[derive(Debug)]
        pub struct OwnedWriteHalf(());
        #[derive(Debug)]
        pub struct SocketAddr(());
        #[derive(Debug, Clone, Copy)]
        pub struct UCred(());
        impl UCred {
            pub fn uid(&self) -> u32 {
                unimplemented!()
            }
            pub fn gid(&self) -> u32 {
                unimplemented!()
            }
            pub fn pid(&self) -> Option<i32> {
                unimplemented!()
            }
        }
    }
}
