//! The REST control plane of Fly Sprites (ADR 0056), private to this crate.
//!
//! It classifies every control operation; the provider over it (with exec and upload) is
//! the next step (#2109).
#![cfg_attr(
    not(test),
    expect(dead_code, reason = "FlyProvider wires this in PR2b (#2109)")
)]

mod ids;
mod ops;
mod rest;
mod wire;

#[cfg(test)]
mod tests;
