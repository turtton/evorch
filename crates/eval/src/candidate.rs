//! The `[eval_candidate]` table of a candidate overlay: what an evaluation
//! tries beyond what the configuration file can say (ADR 0036). This build
//! replaces prompt bodies of existing roles and categories, given inline.

use std::collections::BTreeMap;
use std::sync::Arc;

use config::agent_categories::CategoryId;
use config::{EvalCandidate, PROMPT_ROLE_KEYS, PromptBody, PromptOverrides, PromptSource};

/// The table's key in a candidate overlay.
pub(crate) const SECTION: &str = "eval_candidate";

/// What the `[eval_candidate]` table asks for.
///
/// # Errors
/// It names a role or category that does not exist, holds a key this build does
/// not support, or a prompt is missing or too large.
pub(crate) fn resolve(section: &toml::Value) -> Result<EvalCandidate, String> {
    let mut prompts = PromptOverrides::default();
    for (key, value) in table(section, SECTION)? {
        match key.as_str() {
            "roles" => {
                prompts.roles = bodies(value, "roles", "role", |name| {
                    PROMPT_ROLE_KEYS
                        .contains(&name)
                        .then_some(())
                        .ok_or_else(|| PROMPT_ROLE_KEYS.join(", "))
                })?;
            }
            "categories" => {
                prompts.categories = bodies(value, "categories", "category", |name| {
                    CategoryId::parse(name).map(|_| ()).ok_or_else(|| {
                        CategoryId::ALL
                            .iter()
                            .map(|category| category.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                })?;
            }
            _ => return Err(unsupported(&format!("{SECTION}.{key}"))),
        }
    }
    prompts.validate().map_err(|error| error.to_string())?;
    Ok(EvalCandidate { prompts })
}

/// [`resolve`] off the async workers: what an entry point of an evaluation
/// resolves once and then holds.
///
/// # Errors
/// As [`resolve`].
pub(crate) async fn resolve_blocking(section: toml::Value) -> Result<Arc<EvalCandidate>, String> {
    tokio::task::spawn_blocking(move || resolve(&section).map(Arc::new))
        .await
        .unwrap_or_else(|error| Err(error.to_string()))
}

fn table<'a>(value: &'a toml::Value, path: &str) -> Result<&'a toml::Table, String> {
    value
        .as_table()
        .ok_or_else(|| format!("`{path}` must be a table"))
}

fn unsupported(path: &str) -> String {
    format!(
        "`{path}` is not supported by this build yet; this build can replace prompt bodies of \
         existing roles and categories only"
    )
}

/// The entries of `roles` or `categories`. `known` gives the existing names when
/// the one asked for is not among them.
fn bodies(
    value: &toml::Value,
    section: &str,
    kind: &str,
    known: impl Fn(&str) -> Result<(), String>,
) -> Result<BTreeMap<String, PromptBody>, String> {
    let section = format!("{SECTION}.{section}");
    let mut found = BTreeMap::new();
    for (name, entry) in table(value, &section)? {
        if let Err(existing) = known(name) {
            let (all, adding) = match kind {
                "role" => ("existing roles are", "adding roles"),
                _ => ("registered categories are", "adding categories"),
            };
            return Err(format!(
                "unknown {kind} `{name}`; {all} {existing}; {adding} is not supported by this \
                 build yet"
            ));
        }
        found.insert(name.clone(), body(entry, &format!("{section}.{name}"))?);
    }
    Ok(found)
}

fn body(entry: &toml::Value, path: &str) -> Result<PromptBody, String> {
    let entry = table(entry, path)?;
    if let Some(key) = entry
        .keys()
        .find(|key| !matches!(key.as_str(), "prompt" | "prompt_file"))
    {
        return Err(unsupported(&format!("{path}.{key}")));
    }
    match (entry.get("prompt"), entry.get("prompt_file")) {
        (Some(_), Some(_)) => Err(format!(
            "`{path}` sets both `prompt` and `prompt_file`; set one"
        )),
        (None, Some(_)) => Err(unsupported(&format!("{path}.prompt_file"))),
        (Some(prompt), None) => prompt
            .as_str()
            .map(|text| PromptBody::new(text.to_owned(), PromptSource::Inline))
            .ok_or_else(|| format!("`{path}.prompt` must be a string")),
        (None, None) => Err(format!("`{path}` needs `prompt`")),
    }
}

#[cfg(test)]
mod tests;
