//! The environment-wide execution gate: one durable record naming the call that holds the
//! right to run.
//!
//! A new call starts only when there is no holder or the holder's state is final. Nothing
//! else releases it: not time, not an executor that died, not a proof that failed. A gate
//! that cannot be read, or that is missing beside other records, blocks new calls.

use serde::{Deserialize, Deserializer, Serialize};

use crate::protocol::is_call_id;

pub(crate) const GATE_FILE: &str = "gate";
pub(crate) const MAX_GATE: usize = 1024;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct GateRecord {
    pub v: u32,
    /// A record without this key is unreadable: absence is not "no holder".
    #[serde(deserialize_with = "present")]
    pub holder: Option<String>,
    pub instance: String,
    pub at: u64,
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Option::deserialize(deserializer)
}

impl GateRecord {
    /// `None` when the bytes are not a gate record this version trusts.
    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        // serde also reads a struct from an array of its fields in order, which has no
        // `holder` key to be missing.
        if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return None;
        }
        let record: Self = serde_json::from_slice(bytes).ok()?;
        let holder_ok = record.holder.as_deref().is_none_or(is_call_id);
        (record.v == crate::protocol::VERSION && holder_ok).then_some(record)
    }
}

/// The gate as read.
#[derive(Debug)]
pub(crate) enum Gate {
    Holder(Option<String>),
    Unreadable,
    Missing,
}
