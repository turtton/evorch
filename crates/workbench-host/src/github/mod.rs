//! The host side of the GitHub intake. No product build enables one: the configured intake
//! threads are only reserved, so that they are never used as ordinary conversations.

pub(crate) mod authority;
pub(crate) mod designation;
pub(crate) mod host;
#[cfg(test)]
mod host_tests;
#[cfg(test)]
mod ingress_tests;
mod observe;
