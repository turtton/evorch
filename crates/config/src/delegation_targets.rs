//! Delegation targets that are only of use when their model has a capability (issue #1956).

use crate::agent_categories::CategoryId;

/// What the model serving a delegation target must accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetRequirement {
    ImageInput,
}

/// The requirement of delegating to the role `role_key` with `category`; `None` when the
/// target has none.
pub fn requirement(role_key: &str, category: Option<&str>) -> Option<TargetRequirement> {
    match (role_key, category) {
        ("multimodal_looker", _) => Some(TargetRequirement::ImageInput),
        ("worker", Some(name)) if name == CategoryId::Visual.as_str() => {
            Some(TargetRequirement::ImageInput)
        }
        _ => None,
    }
}
