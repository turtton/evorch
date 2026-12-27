//! Fly Sprites (ADR 0056): the provider, its REST control plane and exec over WebSocket.

mod ids;
mod ops;
mod provider;
mod rest;
mod wire;
mod workspace;
mod ws;

#[cfg(test)]
mod tests;

#[cfg(feature = "test-support")]
pub use provider::FlyTestEndpoints;
pub use provider::{FlyOptions, FlyProvider};
#[cfg(feature = "test-support")]
pub use ws::{ExecProbe, ProbeEvent, SessionKind, WsConnect, WsStream};
