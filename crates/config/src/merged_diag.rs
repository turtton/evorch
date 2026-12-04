//! Diagnostics for a configuration that a file named by `include` contributes to.
//!
//! An included file is not the main file: what it holds (a pasted credential, a path, a
//! name) is not the main file's to repeat. Once such a file has been merged, a failure of the
//! merged configuration cannot be traced to one file, and the text of a failure (a parser's
//! `invalid type: string "<value>"`, a validator's `unknown idle delay `<value>``) cannot be
//! trusted not to quote it. Nothing here tries to cut values out of a message. The error is
//! built again from what is safe: the kind of failure and the key that fails, where the key is
//! one the configuration schema fixes. Below a key whose names are the user's (a provider, a
//! route, an unknown key) only the parent key is given.

use crate::error::ConfigError;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::cell::OnceCell;

const NOT_ACCEPTED: &str = "a key or value here is not accepted; its text is not shown because a file named by include contributes to the merged configuration";
const MERGED_NOT_VALID: &str = "the merged configuration is not valid; the details are not shown because a file named by include contributes to it";
const ROOT: &str = "(configuration root)";
const HIDDEN: &str = "(hidden)";
const NAME: &str = "<name>";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Key(String),
    Index(usize),
}

/// How to report a failure after the user layer was read: as the files said it, or, once an
/// included file was merged, from safe information only.
pub(crate) struct Diag {
    mixed: bool,
    schema: OnceCell<Value>,
}

impl Diag {
    pub(crate) fn new(included_file_merged: bool) -> Self {
        Self {
            mixed: included_file_merged,
            schema: OnceCell::new(),
        }
    }

    /// `result` with its error rebuilt from safe information if an included file contributes.
    pub(crate) fn check<T>(&self, result: Result<T, ConfigError>) -> Result<T, ConfigError> {
        result.map_err(|error| self.confine(error))
    }

    /// The error rebuilt from safe information if an included file contributes.
    pub(crate) fn confine(&self, error: ConfigError) -> ConfigError {
        if !self.mixed {
            return error;
        }
        match error {
            ConfigError::InvalidField { path, message } => ConfigError::InvalidField {
                path: self.field(&path),
                message: safe_message(&message),
            },
            ConfigError::Migration(_)
            | ConfigError::UnknownAgentRole { .. }
            | ConfigError::UnknownCategory { .. }
            | ConfigError::CategoryNotAllowedForRole { .. } => {
                ConfigError::Migration(MERGED_NOT_VALID.to_owned())
            }
            other => other,
        }
    }

    /// A dotted key path as far as the schema fixes its names.
    pub(crate) fn field(&self, path: &str) -> String {
        if !self.mixed {
            return path.to_owned();
        }
        self.safe_path(&parse_path(path))
    }

    /// A name from the configuration (a route, a category), hidden if it may come from an
    /// included file.
    pub(crate) fn name<'a>(&self, name: &'a str) -> &'a str {
        if self.mixed { HIDDEN } else { name }
    }

    /// Checks that `value` has the shape of `T` where that cannot be left to the plain
    /// conversion that follows: an included file contributes, and the conversion's message would
    /// quote the offending value. The error names the key that fails, nothing of its content.
    /// `prefix` is the dotted path of `value` in the whole configuration.
    pub(crate) fn shape<T: DeserializeOwned>(
        &self,
        value: &toml::Value,
        prefix: &str,
    ) -> Result<(), ConfigError> {
        if !self.mixed {
            return Ok(());
        }
        let Err(failure) = serde_path_to_error::deserialize::<_, T>(value.clone()) else {
            return Ok(());
        };
        let mut segments = parse_path(prefix);
        for segment in failure.path() {
            match segment {
                serde_path_to_error::Segment::Map { key } => {
                    segments.push(Segment::Key(key.clone()));
                }
                serde_path_to_error::Segment::Seq { index } => {
                    segments.push(Segment::Index(*index))
                }
                _ => break,
            }
        }
        Err(ConfigError::InvalidField {
            path: self.safe_path(&segments),
            message: NOT_ACCEPTED.to_owned(),
        })
    }

    fn safe_path(&self, segments: &[Segment]) -> String {
        let schema = self.schema.get_or_init(|| {
            serde_json::to_value(schemars::schema_for!(crate::Config)).unwrap_or(Value::Null)
        });
        let mut node = Some(schema);
        let mut out = String::new();
        for segment in segments {
            let Some(current) = node else { break };
            match segment {
                Segment::Key(key) => {
                    if !out.is_empty() {
                        out.push('.');
                    }
                    if let Some(next) = property(schema, current, key, 0) {
                        out.push_str(key);
                        node = Some(next);
                    } else if let Some(next) = additional(schema, current, 0) {
                        // A name of the user's (a provider, a route): the keys below it are
                        // the schema's again.
                        out.push_str(NAME);
                        node = Some(next);
                    } else {
                        out.pop();
                        break;
                    }
                }
                Segment::Index(index) => {
                    let Some(next) = items(schema, current, 0) else {
                        break;
                    };
                    out.push_str(&format!("[{index}]"));
                    node = Some(next);
                }
            }
        }
        if out.is_empty() { ROOT.to_owned() } else { out }
    }
}

/// The kinds of refusal that are worth keeping: a fixed text of this crate each. A message that
/// begins with one is told as that kind and nothing else of it is repeated.
const KINDS: [&str; 3] = ["unknown route", "unknown field", "unknown category"];

/// What of a refusal may be shown: the fixed credential guidance, or its kind, or only that a
/// key or value is not accepted. The message itself is never passed on.
fn safe_message(message: &str) -> String {
    if message == crate::strict::CREDENTIAL_MESSAGE {
        return message.to_owned();
    }
    match KINDS.iter().find(|kind| message.starts_with(**kind)) {
        Some(kind) => format!("{kind}; {NOT_ACCEPTED}"),
        None => NOT_ACCEPTED.to_owned(),
    }
}

fn parse_path(path: &str) -> Vec<Segment> {
    let mut segments = Vec::new();
    for part in path.split('.') {
        let (name, mut rest) = part.find('[').map_or((part, ""), |at| part.split_at(at));
        if !name.is_empty() {
            segments.push(Segment::Key(name.to_owned()));
        }
        while let Some(inner) = rest.strip_prefix('[') {
            let Some(end) = inner.find(']') else { break };
            if let Ok(index) = inner[..end].parse() {
                segments.push(Segment::Index(index));
            }
            rest = &inner[end + 1..];
        }
    }
    segments
}

fn resolve<'a>(root: &'a Value, mut node: &'a Value) -> &'a Value {
    for _ in 0..8 {
        let Some(reference) = node.get("$ref").and_then(Value::as_str) else {
            break;
        };
        let Some(target) = reference
            .strip_prefix("#/")
            .and_then(|pointer| root.pointer(&format!("/{pointer}")))
        else {
            break;
        };
        node = target;
    }
    node
}

const ALTERNATIVES: [&str; 3] = ["allOf", "anyOf", "oneOf"];

/// The schema of the fixed property `key` of `node`, if the schema names it.
fn property<'a>(root: &'a Value, node: &'a Value, key: &str, depth: usize) -> Option<&'a Value> {
    if depth > 6 {
        return None;
    }
    let node = resolve(root, node);
    if let Some(found) = node.get("properties").and_then(|props| props.get(key)) {
        return Some(found);
    }
    ALTERNATIVES
        .iter()
        .filter_map(|name| node.get(name).and_then(Value::as_array))
        .flatten()
        .find_map(|alternative| property(root, alternative, key, depth + 1))
}

/// The schema of the values of the map `node`, whose keys are the user's.
fn additional<'a>(root: &'a Value, node: &'a Value, depth: usize) -> Option<&'a Value> {
    if depth > 6 {
        return None;
    }
    let node = resolve(root, node);
    if let Some(found) = node
        .get("additionalProperties")
        .filter(|found| found.is_object())
    {
        return Some(found);
    }
    ALTERNATIVES
        .iter()
        .filter_map(|name| node.get(name).and_then(Value::as_array))
        .flatten()
        .find_map(|alternative| additional(root, alternative, depth + 1))
}

/// The schema of the elements of the array `node`.
fn items<'a>(root: &'a Value, node: &'a Value, depth: usize) -> Option<&'a Value> {
    if depth > 6 {
        return None;
    }
    let node = resolve(root, node);
    if let Some(found) = node.get("items").filter(|found| found.is_object()) {
        return Some(found);
    }
    ALTERNATIVES
        .iter()
        .filter_map(|name| node.get(name).and_then(Value::as_array))
        .flatten()
        .find_map(|alternative| items(root, alternative, depth + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_kept_as_far_as_the_schema_fixes_the_names() {
        let diag = Diag::new(true);
        for (path, expected) in [
            ("metrics.retention_days", "metrics.retention_days"),
            ("providers.dummy-name.api_key", "providers.<name>"),
            (
                "providers.dummy-name.models[2].id",
                "providers.<name>.models[2].id",
            ),
            (
                "core.restart.targets.dummy-id.no_such_key",
                "core.restart.targets.<name>",
            ),
            ("no_such_key.inner", ROOT),
            ("", ROOT),
        ] {
            assert_eq!(diag.field(path), expected, "{path}");
        }
        // Unmixed: the path is as given.
        assert_eq!(
            Diag::new(false).field("providers.dummy-name.api_key"),
            "providers.dummy-name.api_key"
        );
    }

    #[test]
    fn a_refusal_keeps_its_kind_and_nothing_else_of_its_message() {
        const DUMMY: &str = "dummy-secret-value-42";
        let diag = Diag::new(true);
        for (message, kept) in [
            (
                format!("unknown route `{DUMMY}`; define [[x]]"),
                Some("unknown route"),
            ),
            (
                format!("unknown field, expected one of: {DUMMY}"),
                Some("unknown field"),
            ),
            (format!("default_model `{DUMMY}` is not valid"), None),
        ] {
            let error = diag.confine(ConfigError::InvalidField {
                path: "agents.reviewer.models".into(),
                message,
            });
            let shown = error.to_string();
            assert!(!shown.contains(DUMMY), "{shown}");
            assert!(shown.contains("agents.reviewer.models"), "{shown}");
            if let Some(kind) = kept {
                assert!(shown.contains(kind), "{shown}");
            }
        }
    }

    #[test]
    fn an_array_index_is_kept_and_the_fixed_keys_below_it_too() {
        let diag = Diag::new(true);
        assert_eq!(
            diag.field("tools.run_js.scopes[3]"),
            "tools.run_js.scopes[3]"
        );
    }

    #[test]
    fn a_wrong_shape_names_the_key_and_never_the_value() {
        const DUMMY: &str = "dummy-secret-value-42";
        let diag = Diag::new(true);
        let value: toml::Value = toml::from_str(&format!("retention_days = \"{DUMMY}\"")).unwrap();
        let error = diag
            .shape::<crate::MetricsConfig>(&value, "metrics")
            .expect_err("a string is no number of days");
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains(DUMMY), "{shown}");
        assert!(shown.contains("metrics.retention_days"), "{shown}");
        // Not mixed: the plain conversion reports, so nothing is checked here.
        assert!(
            Diag::new(false)
                .shape::<crate::MetricsConfig>(&value, "metrics")
                .is_ok()
        );
    }
}
