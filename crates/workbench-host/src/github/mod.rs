//! The host side of the GitHub intake. Nothing enables one yet: the configured intake threads
//! are only reserved, so that they are never used as ordinary conversations.

pub(crate) mod designation;
pub(crate) mod host;
#[cfg(test)]
mod ingress_tests;
