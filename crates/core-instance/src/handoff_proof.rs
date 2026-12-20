//! Physical handoff evidence, not reconstructible from durable state.
/// Verified inheritance of a lifetime lock and sealed handoff ticket.
/// No serialization or public production constructor: only the adopting
/// process may authorize planned recovery (D10).
///
/// Durable JSON cannot manufacture execution authority:
/// ```compile_fail
/// let _: core_instance::InheritedHandoffProof = serde_json::from_str("{}").unwrap();
/// ```
/// The physical-evidence constructor is crate-private:
/// ```compile_fail
/// let _ = core_instance::InheritedHandoffProof::new("tx".into(),"config".into(),2,"nonce".into(),"build".into());
/// ```
#[derive(Debug)]
pub struct InheritedHandoffProof {
    restart_id: String,
    config_identity: String,
    successor_epoch: u64,
    nonce_hash: String,
    successor_build: String,
    predecessor_build: Option<String>,
}
impl InheritedHandoffProof {
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    // 07b-4a calls this only after validating the inherited descriptors.
    pub(crate) fn new(
        restart_id: String,
        config_identity: String,
        successor_epoch: u64,
        nonce_hash: String,
        successor_build: String,
    ) -> Self {
        Self {
            restart_id,
            config_identity,
            successor_epoch,
            nonce_hash,
            successor_build,
            predecessor_build: None,
        }
    }
    #[cfg(any(windows, feature = "recovery-test-support"))]
    pub(crate) fn with_predecessor(mut self, measured: String) -> Self {
        self.predecessor_build = Some(measured);
        self
    }
    /// A Windows successor can measure its live predecessor. On exec-based
    /// systems there is no distinct predecessor process after the transfer.
    pub fn matches_predecessor(&self, recorded: &str) -> bool {
        self.predecessor_build
            .as_deref()
            .is_none_or(|value| value == recorded)
    }
    pub fn restart_id(&self) -> &str {
        &self.restart_id
    }
    pub fn config_identity(&self) -> &str {
        &self.config_identity
    }
    pub fn successor_epoch(&self) -> u64 {
        self.successor_epoch
    }
    pub fn nonce_hash(&self) -> &str {
        &self.nonce_hash
    }
    pub fn successor_build(&self) -> &str {
        &self.successor_build
    }
}
