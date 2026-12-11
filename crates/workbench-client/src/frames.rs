//! The frames a data connection delivers. They are plain data; the sockets that carry them are in
//! [`crate::renderer`], which a build without Unix sockets (wasm32) does not have.

use workbench_protocol::namespaces::browser::data::FrameStart;
use workbench_protocol::namespaces::browser::observation::data::AgentFrameStart;

/// One raw frame: `width * height` pixels of BGRA8 in `stride`-byte rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub start: FrameStart,
    pub bgra: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentFrame {
    pub start: AgentFrameStart,
    pub rgba: Vec<u8>,
}
