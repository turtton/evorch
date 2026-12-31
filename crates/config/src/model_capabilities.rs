//! Model capabilities decided by a model's ID, its models.dev metadata and explicit settings.
//!
//! Every such decision goes through [`resolve`]: the built-in rows, then models.dev, then the
//! configuration. A later layer that knows the answer wins, and a capability no layer knows is
//! [`Support::Unknown`]. What Unknown means is the caller's choice. Nothing here does I/O.

use crate::types::{ModelKind, ReasoningReplay};

/// A capability the host decides per model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    /// The model generates images instead of holding a conversation.
    ImageGeneration,
    /// The model's own `reasoning_content` is resent to it (Chat Completions).
    ReasoningReplay,
    /// The model accepts image input.
    ImageInput,
    /// The model reads video natively.
    NativeVideoRead,
}

/// Whether a model has a capability.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Support {
    /// No layer knows.
    #[default]
    Unknown,
    Unsupported,
    Supported,
}

impl From<bool> for Support {
    fn from(supported: bool) -> Self {
        if supported {
            Self::Supported
        } else {
            Self::Unsupported
        }
    }
}

/// The layer that decided a capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    BuiltIn,
    ModelsDev,
    Config,
}

/// The answer for one capability of one model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Resolved {
    pub support: Support,
    /// `None` when the support is Unknown.
    pub source: Option<Source>,
}

/// What the models.dev entry of a model says.
#[derive(Debug, Clone, Copy, Default)]
pub struct ModelsDevFacts {
    /// Whether the input modalities include images; `None` when none are listed.
    pub image_input: Option<bool>,
}

/// The explicit settings of a model entry.
#[derive(Debug, Clone, Copy, Default)]
pub struct Overrides {
    pub kind: Option<ModelKind>,
    pub reasoning_replay: Option<ReasoningReplay>,
    pub image_input: Option<bool>,
}

/// ID prefixes (case-insensitive) of the image generation models.
pub const IMAGE_GENERATION_PREFIXES: &[&str] = &["gpt-image-", "chatgpt-image-", "dall-e-"];

#[derive(Clone, Copy)]
enum Matcher {
    /// Case-insensitive prefix of the whole ID without surrounding space.
    IdPrefix(&'static str),
    /// Case-insensitive prefix of the last `/` segment of the ID.
    LastSegmentPrefix(&'static str),
    /// The wire model ID, byte for byte.
    Exact(&'static str),
}

impl Matcher {
    fn matches(self, model_id: &str) -> bool {
        let starts_with = |id: &str, prefix: &str| {
            id.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        };
        match self {
            Self::IdPrefix(prefix) => starts_with(model_id.trim(), prefix),
            Self::LastSegmentPrefix(prefix) => {
                starts_with(model_id.rsplit('/').next().unwrap_or_default(), prefix)
            }
            Self::Exact(id) => model_id == id,
        }
    }
}

/// A built-in rule: the models the matcher accepts have the capability.
struct Row {
    capability: Capability,
    matcher: Matcher,
    /// Part of the reasoning replay rule for reasoning of unknown or foreign origin. Rows
    /// added later must not set this: it is the cross-model compatibility rule.
    legacy: bool,
}

const fn row(capability: Capability, matcher: Matcher) -> Row {
    Row {
        capability,
        matcher,
        legacy: false,
    }
}

const fn legacy_replay(matcher: Matcher) -> Row {
    Row {
        capability: Capability::ReasoningReplay,
        matcher,
        legacy: true,
    }
}

/// Every built-in rule. Adding a model is one row.
const BUILT_IN: &[Row] = &[
    row(
        Capability::ImageGeneration,
        Matcher::IdPrefix(IMAGE_GENERATION_PREFIXES[0]),
    ),
    row(
        Capability::ImageGeneration,
        Matcher::IdPrefix(IMAGE_GENERATION_PREFIXES[1]),
    ),
    row(
        Capability::ImageGeneration,
        Matcher::IdPrefix(IMAGE_GENERATION_PREFIXES[2]),
    ),
    legacy_replay(Matcher::LastSegmentPrefix("kimi")),
    legacy_replay(Matcher::LastSegmentPrefix("moonshot")),
    row(
        Capability::ReasoningReplay,
        Matcher::LastSegmentPrefix("deepseek"),
    ),
    row(Capability::NativeVideoRead, Matcher::Exact("gpt-6.3-astra")),
];

fn built_in_row(capability: Capability, model_id: &str) -> Option<&'static Row> {
    BUILT_IN
        .iter()
        .find(|row| row.capability == capability && row.matcher.matches(model_id))
}

/// Resolves `capability` of `model_id`. `facts` is the model's models.dev entry, when the
/// caller has one.
pub fn resolve(
    capability: Capability,
    model_id: &str,
    facts: Option<&ModelsDevFacts>,
    overrides: &Overrides,
) -> Resolved {
    let built_in = built_in_row(capability, model_id).map(|_| Support::Supported);
    let (models_dev, config) = match capability {
        Capability::ImageGeneration => (
            None,
            overrides
                .kind
                .map(|kind| Support::from(kind == ModelKind::ImageGeneration)),
        ),
        Capability::ReasoningReplay => (
            None,
            overrides
                .reasoning_replay
                .map(|replay| Support::from(replay == ReasoningReplay::Preserve)),
        ),
        Capability::ImageInput => (
            facts.and_then(|facts| facts.image_input).map(Support::from),
            overrides.image_input.map(Support::from),
        ),
        Capability::NativeVideoRead => (None, None),
    };
    combine(built_in, models_dev, config)
}

/// Whether `model_id` receives reasoning of unknown or foreign origin. This is a compatibility
/// rule of the destination, outside the layers: no setting overrides it.
pub fn reasoning_replay_legacy(model_id: &str) -> bool {
    built_in_row(Capability::ReasoningReplay, model_id).is_some_and(|row| row.legacy)
}

/// The only place that orders the layers: config over models.dev over built-in.
fn combine(
    built_in: Option<Support>,
    models_dev: Option<Support>,
    config: Option<Support>,
) -> Resolved {
    [
        (config, Source::Config),
        (models_dev, Source::ModelsDev),
        (built_in, Source::BuiltIn),
    ]
    .into_iter()
    .find_map(|(support, source)| match support {
        None | Some(Support::Unknown) => None,
        Some(support) => Some(Resolved {
            support,
            source: Some(source),
        }),
    })
    .unwrap_or_default()
}

#[cfg(test)]
mod tests;
