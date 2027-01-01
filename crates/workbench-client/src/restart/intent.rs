use workbench_protocol::validation::ValidationError;

/// Why a command was not built. Nothing was sent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IntentError {
    #[error("what was shown is stale: {0} changed")]
    Stale(&'static str),
    #[error(transparent)]
    Invalid(#[from] ValidationError),
}
