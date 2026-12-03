//! Preparation and approved persistence of role binding edits.
use crate::{
    Config, ConfigError, LayeredSaveContext, LoadOptions, RoleProfileBindings,
    RouteCandidateConfig, save::ValidatedSave,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub const INITIAL_ROLES: [&str; 9] = [
    "orchestrator",
    "explorer",
    "worker",
    "reviewer",
    "web_researcher",
    "planner",
    "advisor",
    "multimodal_looker",
    "evaluator",
];
const SECTIONS: [&str; 2] = ["agents", "routing"];

pub struct PreparedBindingChange {
    before: String,
    save: ValidatedSave,
    path: PathBuf,
}

impl PreparedBindingChange {
    pub fn before(&self) -> &str {
        &self.before
    }
    pub fn text(&self) -> &str {
        self.save.text()
    }
    pub fn config(&self) -> &Config {
        self.save.config()
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Revalidate the exact previewed bytes and hand them to the caller's persistence policy.
    /// # Errors
    /// The source changed, revalidation failed, or persistence failed.
    pub fn commit_approved<R, E>(
        self,
        context: &LayeredSaveContext<'_>,
        current: &str,
        stale: impl FnOnce(&Path) -> E,
        invalid: impl FnOnce(ConfigError) -> E,
        persist: impl FnOnce(ValidatedSave) -> Result<R, E>,
    ) -> Result<R, E> {
        if self.before != current {
            return Err(stale(&self.path));
        }
        persist(context.revalidate(self.save).map_err(invalid)?)
    }
}

impl LayeredSaveContext<'_> {
    /// # Errors
    /// The original document cannot safely accept these additions, or the composed result is invalid.
    pub fn prepare_route_additions(
        &self,
        path: &Path,
        before: String,
        additions: &BTreeMap<String, RouteCandidateConfig>,
    ) -> Result<PreparedBindingChange, ConfigError> {
        let text = crate::save_routing::append_initial_routes(&before, additions)?;
        let save = crate::save::checked_text_for_save_text(path, text, self.scope())?;
        Ok(PreparedBindingChange {
            before,
            save,
            path: path.to_owned(),
        })
    }
}

/// Where the overlay writes: `None` for the top level or a role profile's name,
/// with the sections it replaces.
type Targets = Vec<(Option<String>, Vec<&'static str>)>;

fn targets(
    overlay: &toml::Value,
    current: &Config,
    quote: impl Fn(&str) -> String,
) -> Result<Targets, String> {
    let refuse = |key: &str| {
        format!(
            "`{key}` cannot be applied: only agents, routing and role_profiles.<name>.agents / routing can, through the settings savers"
        )
    };
    let sections = |table: &toml::Table, prefix: &str| {
        table
            .keys()
            .map(|key| {
                SECTIONS
                    .iter()
                    .copied()
                    .find(|section| section == key)
                    .ok_or_else(|| refuse(&format!("{prefix}{key}")))
            })
            .collect::<Result<Vec<_>, _>>()
    };
    let Some(table) = overlay.as_table() else {
        return Err("the overlay must be a TOML table".into());
    };
    let mut top = toml::Table::new();
    let mut targets = Vec::new();
    for (key, value) in table {
        if key == "role_profiles" {
            let profiles = value.as_table().ok_or_else(|| refuse(key))?;
            for (name, profile) in profiles {
                if !current.role_profiles.contains_key(name) {
                    return Err(format!(
                        "role profile {} does not exist in the user configuration",
                        quote(name)
                    ));
                }
                let profile = profile
                    .as_table()
                    .ok_or_else(|| refuse(&format!("role_profiles.{name}")))?;
                targets.push((
                    Some(name.clone()),
                    sections(profile, &format!("role_profiles.{name}."))?,
                ));
            }
        } else {
            top.insert(key.clone(), value.clone());
        }
    }
    if !top.is_empty() {
        targets.insert(0, (None, sections(&top, "")?));
    }
    Ok(targets)
}

fn bindings<'a>(config: &'a Config, targets: &'a Targets) -> Vec<RoleProfileBindings<'a>> {
    targets
        .iter()
        .map(|(profile, sections)| {
            let (agents, routing) = match profile {
                None => (&config.agents, &config.routing),
                Some(name) => {
                    let profile = &config.role_profiles[name];
                    (&profile.agents, &profile.routing)
                }
            };
            RoleProfileBindings {
                profile: profile.as_deref(),
                agents: sections.contains(&"agents").then_some(agents),
                routing: sections.contains(&"routing").then_some(routing),
            }
        })
        .collect()
}

fn section_names(targets: &Targets) -> Vec<String> {
    targets
        .iter()
        .flat_map(|(profile, sections)| {
            sections.iter().map(move |section| match profile {
                None => (*section).to_owned(),
                Some(name) => format!("role_profiles.{name}.{section}"),
            })
        })
        .collect()
}

fn options(user: &Path) -> LoadOptions {
    LoadOptions {
        user_config_dir: Some(user.to_path_buf()),
        read_env: false,
        ..LoadOptions::default()
    }
}

/// Sections whose saved value a later file in `config.d` still overrides.
fn overridden(effective: &Config, wanted: &Config, targets: &Targets) -> Vec<String> {
    let section = |config: &Config, profile: &Option<String>, section: &str| {
        let (agents, routing) = match profile {
            None => (Some(&config.agents), Some(&config.routing)),
            Some(name) => config
                .role_profiles
                .get(name)
                .map_or((None, None), |profile| {
                    (Some(&profile.agents), Some(&profile.routing))
                }),
        };
        match section {
            "agents" => serde_json::to_value(agents).unwrap_or_default(),
            _ => serde_json::to_value(routing).unwrap_or_default(),
        }
    };
    targets
        .iter()
        .flat_map(|(profile, sections)| {
            sections
                .iter()
                .filter(|name| section(effective, profile, name) != section(wanted, profile, name))
                .map(move |name| match profile {
                    None => (*name).to_owned(),
                    Some(profile) => format!("role_profiles.{profile}.{name}"),
                })
        })
        .collect()
}

pub struct PreparedOverlay {
    pub prepared: PreparedBindingChange,
    wanted: Config,
    targets: Targets,
}

impl PreparedOverlay {
    pub fn sections(&self) -> Vec<String> {
        section_names(&self.targets)
    }
    pub fn overridden(&self) -> Vec<String> {
        overridden(self.prepared.config(), &self.wanted, &self.targets)
    }
    /// # Errors
    /// The file changed, no longer composes, or could not be written.
    pub fn commit_approved(self, user: &Path) -> Result<Vec<String>, String> {
        let now = std::fs::read_to_string(self.prepared.path()).unwrap_or_default();
        self.prepared.commit_approved(
            &LayeredSaveContext::new(&options(user)),
            &now,
            |path| format!("{} changed while waiting for the approval; nothing was written, so propose the change again", path.display()),
            |error| error.to_string(),
            |prepared| {
                let overrides = overridden(prepared.config(), &self.wanted, &self.targets);
                prepared.write().map_err(|error| error.to_string())?;
                Ok(overrides)
            },
        )
    }
}

/// # Errors
/// The overlay is outside the permitted binding sections or does not compose.
pub fn prepare_overlay(
    user: &Path,
    overlay: &toml::Value,
    quote: impl Fn(&str) -> String,
) -> Result<Option<PreparedOverlay>, String> {
    let current = Config::load_unresolved(&options(user)).map_err(|error| error.to_string())?;
    let targets = targets(overlay, &current, quote)?;
    let wanted = Config::load_unresolved(&LoadOptions {
        cli_overrides: Some(overlay.clone()),
        ..options(user)
    })
    .map_err(|error| error.to_string())?;
    let path = user.join("config.toml");
    let before = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let save = LayeredSaveContext::new(&options(user))
        .prepare_role_profiles_bindings(&path, &bindings(&wanted, &targets))
        .map_err(|error| error.to_string())?;
    if save.text() == before {
        return Ok(None);
    }
    Ok(Some(PreparedOverlay {
        prepared: PreparedBindingChange { before, save, path },
        wanted,
        targets,
    }))
}
