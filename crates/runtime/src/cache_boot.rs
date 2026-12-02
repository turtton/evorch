//! Identity of one runtime instance, for the prompt-cache observation's restart evidence.

/// A fresh random identity. Two runtimes never share one, so a snapshot written under another
/// identity was written by another process.
pub(crate) fn new_boot_id() -> String {
    let mut bytes = [0_u8; 16];
    // Without OS randomness a restart cannot be told apart: the comparison then reports
    // nothing, which is the safe direction.
    let _ = getrandom::fill(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The identity the observation compares routed members by: profile, resolved model and the
/// attributes the router tells members apart by (speed, Daybreak).
pub(crate) fn member_identity(key: &routing::MemberKey) -> String {
    serde_json::to_string(key).unwrap_or_default()
}
