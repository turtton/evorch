//! `[github]`: the GitHub intake settings of the main `config.toml`.
//!
//! The section is not part of [`crate::Config`]. The loader and the typed saves take the key out
//! of the parsed copies they validate (see [`take_key`]), so a mistake in it never fails a load
//! or a save, and the saved text keeps it byte for byte. [`crate::read_github`] is the only
//! reader, and it reads the main file alone.
//!
//! The reading is lenient: a binding that cannot be used is closed by itself, with the reason.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use schemars::JsonSchema;

/// The root key of the section.
pub(crate) const KEY: &str = "github";

const DEFAULT_COMMENTS_PER_HOUR: u8 = 5;
const MAX_COMMENTS_PER_HOUR: u8 = 5;
const DEFAULT_POLL_INTERVAL_MINUTES: u8 = 5;
const MAX_POLL_INTERVAL_MINUTES: u8 = 60;
const DEFAULT_INTAKE_WAKES_PER_HOUR: u8 = 6;
const MAX_INTAKE_WAKES_PER_HOUR: u8 = 6;
const MAX_REPOS: usize = 20;
const MAX_THREAD_ID_CHARS: usize = 128;
const BINDING_KEYS: [&str; 9] = [
    "enabled",
    "project_root",
    "intake_thread",
    "conversation_thread",
    "repos",
    "poll_interval_minutes",
    "intake_wakes_per_hour",
    "ignore",
    "blocked",
];

/// Takes `github` out of the root table of a parsed copy of a configuration file, and says
/// whether it was there.
pub(crate) fn take_key(layer: &mut toml::Value) -> bool {
    layer
        .as_table_mut()
        .is_some_and(|table| table.remove(KEY).is_some())
}

/// The `[github]` section as the host may use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubSettings {
    /// Comments of all bindings together, per hour. An invalid value reads as 0.
    pub comments_per_hour: u8,
    /// The bindings that can be used.
    pub bindings: BTreeMap<String, GithubBinding>,
    /// The bindings that cannot, with what could still be read of them.
    pub closed: BTreeMap<String, ClosedGithubBinding>,
    /// `false` when some entry may name an intake thread that cannot be read, so the threads
    /// listed here are not all there are.
    pub designation_complete: bool,
    /// The names of all bindings can be listed: `bindings` is a table or absent. A binding
    /// that is not listed then was removed, whether or not every listed entry can be used.
    pub bindings_enumerable: bool,
}

impl Default for GithubSettings {
    fn default() -> Self {
        Self {
            comments_per_hour: DEFAULT_COMMENTS_PER_HOUR,
            bindings: BTreeMap::new(),
            closed: BTreeMap::new(),
            designation_complete: true,
            bindings_enumerable: true,
        }
    }
}

impl GithubSettings {
    /// The intake thread of every binding, usable or closed, where it can be read.
    pub fn designated_threads(&self) -> impl Iterator<Item = &str> {
        self.bindings
            .values()
            .filter_map(|binding| binding.intake_thread.as_deref())
            .chain(
                self.closed
                    .values()
                    .filter_map(|binding| binding.intake_thread.as_deref()),
            )
    }
}

/// One binding: a project's connection to GitHub repositories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubBinding {
    pub enabled: bool,
    pub project_root: PathBuf,
    pub intake_thread: Option<String>,
    pub conversation_thread: Option<String>,
    /// `owner/name` on github.com, as written; compare without case.
    pub repos: Vec<String>,
    pub poll_interval_minutes: u8,
    pub intake_wakes_per_hour: u8,
    pub ignore: Vec<String>,
    pub blocked: Vec<String>,
}

/// A binding that cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedGithubBinding {
    pub intake_thread: Option<String>,
    pub project_root: Option<PathBuf>,
    pub reason: GithubClosedReason,
}

/// Why a binding is closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubClosedReason {
    NotATable,
    UnknownKey(String),
    /// The key is missing although required, or its value cannot be used.
    InvalidValue(&'static str),
    /// Another binding has the same project root.
    SharedProjectRoot,
    /// Another binding has the same intake thread.
    SharedIntakeThread,
    /// Another binding names one of the same repositories.
    SharedRepository,
    /// An intake thread is also a conversation thread.
    IntakeIsConversation,
}

/// Reads the section leniently.
pub(crate) fn parse(section: &toml::Table) -> GithubSettings {
    let mut settings = GithubSettings {
        comments_per_hour: section
            .get("comments_per_hour")
            .map_or(DEFAULT_COMMENTS_PER_HOUR, |value| {
                integer_in(value, 0, MAX_COMMENTS_PER_HOUR).unwrap_or(0)
            }),
        ..GithubSettings::default()
    };
    let entries = match section.get("bindings") {
        None => return settings,
        Some(toml::Value::Table(entries)) => entries,
        Some(_) => {
            settings.designation_complete = false;
            settings.bindings_enumerable = false;
            return settings;
        }
    };
    for (name, entry) in entries {
        let Some(table) = entry.as_table() else {
            settings.designation_complete = false;
            settings.closed.insert(
                name.clone(),
                ClosedGithubBinding {
                    intake_thread: None,
                    project_root: None,
                    reason: GithubClosedReason::NotATable,
                },
            );
            continue;
        };
        let intake_thread = table.get("intake_thread").and_then(thread_id);
        if intake_thread.is_none() && table.contains_key("intake_thread") {
            settings.designation_complete = false;
        }
        match parse_binding(table) {
            Ok(binding) => {
                settings.bindings.insert(name.clone(), binding);
            }
            Err(reason) => {
                settings.closed.insert(
                    name.clone(),
                    ClosedGithubBinding {
                        intake_thread,
                        project_root: table.get("project_root").and_then(absolute_path),
                        reason,
                    },
                );
            }
        }
    }
    close_conflicts(&mut settings);
    settings
}

fn parse_binding(table: &toml::Table) -> Result<GithubBinding, GithubClosedReason> {
    use GithubClosedReason::InvalidValue;
    if let Some(key) = table
        .keys()
        .find(|key| !BINDING_KEYS.contains(&key.as_str()))
    {
        return Err(GithubClosedReason::UnknownKey(key.clone()));
    }
    let optional_thread = |key: &'static str| {
        table
            .get(key)
            .map(|value| thread_id(value).ok_or(InvalidValue(key)))
            .transpose()
    };
    let limited = |key: &'static str, default: u8, max: u8| {
        table.get(key).map_or(Ok(default), |value| {
            integer_in(value, 1, max).ok_or(InvalidValue(key))
        })
    };
    let logins = |key: &'static str| {
        table.get(key).map_or(Ok(Vec::new()), |value| {
            strings(value, is_login).ok_or(InvalidValue(key))
        })
    };
    Ok(GithubBinding {
        enabled: table.get("enabled").map_or(Ok(false), |value| {
            value.as_bool().ok_or(InvalidValue("enabled"))
        })?,
        project_root: table
            .get("project_root")
            .and_then(absolute_path)
            .ok_or(InvalidValue("project_root"))?,
        intake_thread: optional_thread("intake_thread")?,
        conversation_thread: optional_thread("conversation_thread")?,
        repos: table
            .get("repos")
            .and_then(|value| strings(value, is_repository))
            .filter(|repos| (1..=MAX_REPOS).contains(&repos.len()))
            .ok_or(InvalidValue("repos"))?,
        poll_interval_minutes: limited(
            "poll_interval_minutes",
            DEFAULT_POLL_INTERVAL_MINUTES,
            MAX_POLL_INTERVAL_MINUTES,
        )?,
        intake_wakes_per_hour: limited(
            "intake_wakes_per_hour",
            DEFAULT_INTAKE_WAKES_PER_HOUR,
            MAX_INTAKE_WAKES_PER_HOUR,
        )?,
        ignore: logins("ignore")?,
        blocked: logins("blocked")?,
    })
}

/// Closes every binding involved in a conflict inside the section.
fn close_conflicts(settings: &mut GithubSettings) {
    let mut conflicts = BTreeMap::new();
    for (name, binding) in &settings.bindings {
        for (other_name, other) in &settings.bindings {
            let same = name == other_name;
            let reason = if !same
                && binding
                    .project_root
                    .components()
                    .eq(other.project_root.components())
            {
                GithubClosedReason::SharedProjectRoot
            } else if !same
                && binding.intake_thread.is_some()
                && binding.intake_thread == other.intake_thread
            {
                GithubClosedReason::SharedIntakeThread
            } else if !same && !lowercase(&binding.repos).is_disjoint(&lowercase(&other.repos)) {
                GithubClosedReason::SharedRepository
            } else if binding.intake_thread.is_some()
                && binding.intake_thread == other.conversation_thread
            {
                GithubClosedReason::IntakeIsConversation
            } else {
                continue;
            };
            for involved in [name, other_name] {
                conflicts
                    .entry(involved.clone())
                    .or_insert_with(|| reason.clone());
            }
        }
    }
    for (name, reason) in conflicts {
        if let Some(binding) = settings.bindings.remove(&name) {
            settings.closed.insert(
                name,
                ClosedGithubBinding {
                    intake_thread: binding.intake_thread,
                    project_root: Some(binding.project_root),
                    reason,
                },
            );
        }
    }
}

fn lowercase(repos: &[String]) -> BTreeSet<String> {
    repos.iter().map(|repo| repo.to_ascii_lowercase()).collect()
}

fn integer_in(value: &toml::Value, min: u8, max: u8) -> Option<u8> {
    u8::try_from(value.as_integer()?)
        .ok()
        .filter(|number| (min..=max).contains(number))
}

fn absolute_path(value: &toml::Value) -> Option<PathBuf> {
    value
        .as_str()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn thread_id(value: &toml::Value) -> Option<String> {
    value
        .as_str()
        .filter(|id| {
            !id.is_empty()
                && id.chars().count() <= MAX_THREAD_ID_CHARS
                && !id.chars().any(char::is_control)
        })
        .map(str::to_owned)
}

fn strings(value: &toml::Value, valid: fn(&str) -> bool) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|item| item.as_str().filter(|text| valid(text)).map(str::to_owned))
        .collect()
}

fn is_name(text: &str, max: usize, extra: &[u8]) -> bool {
    (1..=max).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || extra.contains(&byte))
}

fn is_account(text: &str) -> bool {
    is_name(text, 39, b"-_") && !text.starts_with('-')
}

fn is_login(text: &str) -> bool {
    text == "@me" || is_account(text.strip_suffix("[bot]").unwrap_or(text))
}

fn is_repository(text: &str) -> bool {
    text.split_once('/').is_some_and(|(owner, name)| {
        is_account(owner) && is_name(name, 100, b"-_.") && name != "." && name != ".."
    })
}

/// The GitHub intake settings. They are read only from the main config.toml; a `[github]` table
/// in an included file or in a project's configuration is ignored.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[allow(dead_code, reason = "only the JSON Schema is taken from this type")]
pub(crate) struct GithubFileSchema {
    /// Comments of all bindings together, per hour. An invalid value reads as 0.
    #[serde(default = "default_comments_per_hour")]
    #[schemars(range(min = 0, max = 5))]
    comments_per_hour: u8,
    /// Bindings by name. A binding with an invalid value or an unknown key is closed.
    #[serde(default)]
    bindings: BTreeMap<String, GithubBindingFileSchema>,
}

/// One binding: a project's connection to GitHub repositories.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[allow(dead_code, reason = "only the JSON Schema is taken from this type")]
struct GithubBindingFileSchema {
    /// Off until the owner turns it on.
    #[serde(default)]
    enabled: bool,
    /// Absolute path of the registered project's repository root.
    project_root: PathBuf,
    /// The dedicated evorch thread of the intake. It is reserved: it takes no ordinary input.
    #[schemars(length(min = 1, max = 128))]
    intake_thread: Option<String>,
    /// The evorch conversation that is offered the proposed work.
    #[schemars(length(min = 1, max = 128))]
    conversation_thread: Option<String>,
    /// Repositories of github.com as owner/name, compared without case.
    #[schemars(length(min = 1, max = 20))]
    repos: Vec<String>,
    #[serde(default = "default_poll_interval_minutes")]
    #[schemars(range(min = 1, max = 60))]
    poll_interval_minutes: u8,
    #[serde(default = "default_intake_wakes_per_hour")]
    #[schemars(range(min = 1, max = 6))]
    intake_wakes_per_hour: u8,
    /// Logins, `name[bot]` or `@me`.
    #[serde(default)]
    ignore: Vec<String>,
    /// Logins, `name[bot]` or `@me`.
    #[serde(default)]
    blocked: Vec<String>,
}

fn default_comments_per_hour() -> u8 {
    DEFAULT_COMMENTS_PER_HOUR
}

fn default_poll_interval_minutes() -> u8 {
    DEFAULT_POLL_INTERVAL_MINUTES
}

fn default_intake_wakes_per_hour() -> u8 {
    DEFAULT_INTAKE_WAKES_PER_HOUR
}
