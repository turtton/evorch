//! The host side of the GitHub intake. No product build enables one: the configured intake
//! threads are only reserved, so that they are never used as ordinary conversations.

pub(crate) mod authority;
#[cfg_attr(not(test), allow(dead_code))]
mod candidates;
#[cfg_attr(not(test), allow(dead_code))]
mod comment;
#[cfg_attr(not(test), allow(dead_code))]
mod delivery;
pub(crate) mod designation;
#[cfg_attr(not(test), allow(dead_code))]
mod evidence;
#[cfg_attr(not(test), allow(dead_code))]
mod gh;
#[cfg(test)]
mod gh_tests;
pub(crate) mod host;
#[cfg(test)]
mod host_tests;
#[cfg(test)]
mod ingress_tests;
mod observe;
#[cfg_attr(not(test), allow(dead_code))]
mod poll;
#[cfg_attr(not(test), allow(dead_code))]
mod read;
