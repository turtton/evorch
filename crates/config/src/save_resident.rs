//! Saving the core-wide limit on resident Claude Agent SDK sessions.
//!
//! The limit is one value for the whole core, but it is written as `max_resident_sessions` of an
//! `agent-sdk` backend, and every profile that writes it must write the same value. The save sets
//! the key in every profile of the file that already holds it (or, when none does, in one profile),
//! and touches nothing else: the file is edited as it is, so comments, unknown keys, `version` and
//! the launch material of every backend stay as written.

use std::num::NonZeroU32;
use std::path::Path;

use toml_edit::{DocumentMut, InlineTable, Item, TableLike, Value};

use crate::save::{
    check_file_structure, checked_text_beside_previous, invalid_field, set_integer_key,
};
use crate::save_context::SaveScope;
use crate::types::provider::ProviderProfileConfig;
use crate::{Config, ConfigError, ProviderBackendConfig, SubscriptionBackend};

const KEY: &str = "max_resident_sessions";

/// Sets `max_resident_sessions` to `limit` and writes the file, or refuses without writing.
pub(crate) fn save_resident_session_limit_in_scope(
    path: &Path,
    limit: NonZeroU32,
    scope: SaveScope<'_>,
) -> Result<(), ConfigError> {
    let file = path.file_name().map_or_else(
        || "the configuration file".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );

    // The file as it is: nothing is normalized (no `version` is added, no migration runs).
    let previous = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let mut doc = previous.parse::<DocumentMut>().map_err(|_| {
        invalid_field(
            &path.display().to_string(),
            "file is not valid TOML; fix it before saving",
        )
    })?;
    // An edit re-outputs the whole document; when even an unedited re-output differs from the
    // file, the save would change more than the limit.
    if doc.to_string() != previous {
        return Err(invalid_field(
            "providers",
            &format!(
                "{file} cannot be saved from the settings screen without rewriting parts other than the limit (for example its line endings or the order of its dotted keys); set max_resident_sessions by hand"
            ),
        ));
    }

    // The file by itself must already pass the check every save makes on it.
    check_file_structure(&previous).map_err(|error| {
        invalid_field(
            "providers",
            &format!(
                "{file} does not pass the check a settings save makes on the file by itself ({error}); fix it by hand before saving the session limit"
            ),
        )
    })?;
    let before = scope.compose(path, &previous)?;

    let holders = holders_in(&doc);
    for name in &holders {
        check_holder(&doc, &before, name, &file)?;
    }

    // Any other holder of the key, once the file's own are removed, is another layer's.
    let mut without = doc.clone();
    for name in &holders {
        if let Some(backend) = backend_mut(&mut without, name) {
            backend.remove(KEY);
        }
    }
    let without_text = without.to_string();
    let others = scope.compose(path, &without_text)?;
    if others.providers.values().any(sets_limit) {
        let included = included_files_setting_limit(scope, &without_text);
        let places = if included.is_empty() {
            "another configuration layer (an environment or command-line override)".to_owned()
        } else {
            format!("the included file {}", included.join(", "))
        };
        return Err(invalid_field(
            "providers",
            &format!(
                "max_resident_sessions is also set in {places}, so it cannot be changed from the settings screen without leaving that definition behind; edit it by hand in {file} and in the other place"
            ),
        ));
    }

    let value = i64::from(limit.get());
    if holders.is_empty() {
        let name = first_target(&doc, &before).ok_or_else(|| {
            invalid_field(
                "providers",
                &format!(
                    "no Claude subscription profile on the Agent SDK is defined in {file}, so there is no place for the limit; set max_resident_sessions by hand"
                ),
            )
        })?;
        let profile = doc
            .get_mut("providers")
            .and_then(Item::as_table_like_mut)
            .and_then(|providers| providers.get_mut(&name))
            .and_then(Item::as_table_like_mut);
        let Some(profile) = profile else {
            return Err(invalid_field(
                &format!("providers.{name}"),
                "this profile is not a table of the configuration file itself",
            ));
        };
        if let Some(backend) = profile.get_mut("backend").and_then(Item::as_table_like_mut) {
            set_integer_key(backend, KEY, Some(value));
        } else {
            let mut backend = InlineTable::new();
            backend.insert("type", "agent-sdk".into());
            backend.insert(KEY, value.into());
            profile.insert("backend", Item::Value(Value::InlineTable(backend)));
        }
    } else {
        for name in &holders {
            if let Some(backend) = backend_mut(&mut doc, name) {
                set_integer_key(backend, KEY, Some(value));
            }
        }
    }

    let checked = checked_text_beside_previous(path, &previous, doc.to_string(), scope)?;
    let after = checked.config();
    if after.resident_session_limit()? != limit.get() {
        return Err(invalid_field(
            "providers",
            "the saved file would not give the requested limit; nothing was written",
        ));
    }
    if !same_but_for_the_limit(&before, after) {
        return Err(invalid_field(
            "providers",
            &format!(
                "saving the limit would change more than max_resident_sessions in {file}; nothing was written, set it by hand"
            ),
        ));
    }
    if checked.text() == previous {
        return Ok(());
    }
    checked.write()
}

/// Names of the profiles whose `backend` carries `max_resident_sessions` in the file.
fn holders_in(doc: &DocumentMut) -> Vec<String> {
    let Some(providers) = doc.get("providers").and_then(Item::as_table_like) else {
        return Vec::new();
    };
    providers
        .iter()
        .filter(|(_, profile)| {
            profile
                .as_table_like()
                .and_then(|profile| profile.get("backend"))
                .and_then(Item::as_table_like)
                .is_some_and(|backend| backend.contains_key(KEY))
        })
        .map(|(name, _)| name.to_owned())
        .collect()
}

fn backend_mut<'a>(doc: &'a mut DocumentMut, name: &str) -> Option<&'a mut dyn TableLike> {
    doc.get_mut("providers")?
        .as_table_like_mut()?
        .get_mut(name)?
        .as_table_like_mut()?
        .get_mut("backend")?
        .as_table_like_mut()
}

/// Whether the file's `type` and the composed backend of the holder `name` both say `agent-sdk`.
/// Another backend's key is never rewritten: it is not read there, and a change to it would not
/// show in the check that follows the edit.
fn check_holder(
    doc: &DocumentMut,
    before: &Config,
    name: &str,
    file: &str,
) -> Result<(), ConfigError> {
    let file_type = doc
        .get("providers")
        .and_then(Item::as_table_like)
        .and_then(|providers| providers.get(name))
        .and_then(Item::as_table_like)
        .and_then(|profile| profile.get("backend"))
        .and_then(Item::as_table_like)
        .and_then(|backend| backend.get("type"));
    let Some(file_type) = file_type else {
        return Err(invalid_field(
            &format!("providers.{name}.backend"),
            &format!(
                "the type of this backend comes from another configuration layer, so the settings screen cannot save the limit here without {file} failing the check it makes on the file alone; write type = \"agent-sdk\" here or edit the limit by hand"
            ),
        ));
    };
    let composed_is_sdk = before.providers.get(name).is_some_and(|profile| {
        matches!(
            profile.backend,
            Some(ProviderBackendConfig::AgentSdk { .. })
        )
    });
    if file_type.as_str() != Some("agent-sdk") || !composed_is_sdk {
        return Err(invalid_field(
            &format!("providers.{name}.backend.{KEY}"),
            "this key is read only from an agent-sdk backend, and this profile's backend is not agent-sdk, so the settings screen does not change it; remove it by hand",
        ));
    }
    Ok(())
}

/// The first profile by name that runs on the Agent SDK and that the file can hold the key for.
fn first_target(doc: &DocumentMut, before: &Config) -> Option<String> {
    let providers = doc.get("providers").and_then(Item::as_table_like)?;
    before
        .providers
        .iter()
        .filter(|(_, profile)| profile.new_run_backend() == Some(SubscriptionBackend::AgentSdk))
        .map(|(name, _)| name)
        .find(|name| {
            let Some(profile) = providers.get(name).and_then(Item::as_table_like) else {
                return false;
            };
            profile.get("backend").is_none_or(|backend| {
                backend
                    .as_table_like()
                    .and_then(|backend| backend.get("type"))
                    .and_then(Item::as_str)
                    == Some("agent-sdk")
            })
        })
        .cloned()
}

fn sets_limit(profile: &ProviderProfileConfig) -> bool {
    matches!(
        profile.backend,
        Some(ProviderBackendConfig::AgentSdk {
            max_resident_sessions: Some(_),
            ..
        })
    )
}

/// The files the main file `text` includes that set the key on some profile's backend.
fn included_files_setting_limit(scope: SaveScope<'_>, text: &str) -> Vec<String> {
    let SaveScope::Layered(options) = scope else {
        return Vec::new();
    };
    let Ok(report) = crate::load::inspect_includes(options, Some(text)) else {
        return Vec::new();
    };
    report
        .files
        .iter()
        .filter(|file| {
            std::fs::read_to_string(file)
                .ok()
                .and_then(|text| text.parse::<toml::Table>().ok())
                .is_some_and(|table| {
                    table
                        .get("providers")
                        .and_then(toml::Value::as_table)
                        .is_some_and(|providers| {
                            providers.values().any(|profile| {
                                profile
                                    .get("backend")
                                    .and_then(toml::Value::as_table)
                                    .is_some_and(|backend| backend.contains_key(KEY))
                            })
                        })
                })
        })
        .filter_map(|file| Some(file.file_name()?.to_string_lossy().into_owned()))
        .collect()
}

/// Whether `after` differs from `before` in nothing but the limit key and an added backend that
/// names no launch material (which changes neither the backend choice nor its setup).
fn same_but_for_the_limit(before: &Config, after: &Config) -> bool {
    fn normalized(profile: &ProviderProfileConfig) -> ProviderProfileConfig {
        let mut profile = profile.clone();
        profile.backend = match profile.backend.take() {
            Some(ProviderBackendConfig::AgentSdk {
                offline_mock: None,
                live: None,
                ..
            }) => None,
            Some(ProviderBackendConfig::AgentSdk {
                offline_mock, live, ..
            }) => Some(ProviderBackendConfig::AgentSdk {
                offline_mock,
                live,
                max_resident_sessions: None,
            }),
            other => other,
        };
        profile
    }
    before.providers.len() == after.providers.len()
        && before.providers.iter().all(|(name, profile)| {
            after
                .providers
                .get(name)
                .is_some_and(|other| normalized(profile) == normalized(other))
        })
}
