//! The window's own settings file, `ui.toml` in the configuration directory: the theme
//! preset and the keybinds. The GUI reads it on start and writes only the theme preset
//! back (`core_client::theme`), keeping every other key of the file as it is.
//!
//! The keybinds of `config.toml`'s `[panel.keybinds]`, those of the files its `include` list names, and
//! the `EVORCH_PANEL__KEYBINDS__<ACTION>` environment variables are laid over those of
//! `ui.toml` by [`configured_panel_keybinds`], in that order (the environment last); they
//! are read here as plain TOML, so the GUI needs no configuration type of the core.
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::theme::style::ThemePreset;

pub const UI_SETTINGS_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    #[error("invalid key chord '{0}'")]
    InvalidKeyChord(String),
    #[error("settings serialization failed: {0}")]
    Serialization(String),
    #[error("settings I/O failed: {0}")]
    Io(String),
    #[error("unsupported settings version {found}; supported version is {supported}")]
    UnsupportedVersion { found: u32, supported: u32 },
}

/// What a chord of keys can be bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyAction {
    FocusAgentPane,
    FocusTerminalPane,
    SaveLayout,
    ResetLayout,
    CycleAgentRole,
}

impl KeyAction {
    /// The action a key of `[panel.keybinds]` names.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "focus_agent_pane" => Self::FocusAgentPane,
            "focus_terminal_pane" => Self::FocusTerminalPane,
            "save_layout" => Self::SaveLayout,
            "reset_layout" => Self::ResetLayout,
            "cycle_agent_role" => Self::CycleAgentRole,
            _ => return None,
        })
    }
}

/// A key with its modifiers, written `Ctrl+Shift+S`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct KeyChord {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub key: String,
}

impl FromStr for KeyChord {
    type Err = SettingsError;

    fn from_str(source: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = source.split('+').collect();
        let Some((key, modifiers)) = parts.split_last() else {
            return Err(SettingsError::InvalidKeyChord(source.to_owned()));
        };
        if key.trim().is_empty() {
            return Err(SettingsError::InvalidKeyChord(source.to_owned()));
        }

        let mut chord = Self {
            ctrl: false,
            shift: false,
            alt: false,
            key: key.trim().to_owned(),
        };
        for modifier in modifiers {
            if modifier.eq_ignore_ascii_case("ctrl") && !chord.ctrl {
                chord.ctrl = true;
            } else if modifier.eq_ignore_ascii_case("shift") && !chord.shift {
                chord.shift = true;
            } else if modifier.eq_ignore_ascii_case("alt") && !chord.alt {
                chord.alt = true;
            } else {
                return Err(SettingsError::InvalidKeyChord(source.to_owned()));
            }
        }
        Ok(chord)
    }
}

impl fmt::Display for KeyChord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ctrl {
            formatter.write_str("Ctrl+")?;
        }
        if self.shift {
            formatter.write_str("Shift+")?;
        }
        if self.alt {
            formatter.write_str("Alt+")?;
        }
        formatter.write_str(&self.key)
    }
}

impl From<KeyChord> for String {
    fn from(chord: KeyChord) -> Self {
        chord.to_string()
    }
}

impl TryFrom<String> for KeyChord {
    type Error = SettingsError;

    fn try_from(source: String) -> Result<Self, Self::Error> {
        Self::from_str(&source)
    }
}

/// The chord of each action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeybindSettings {
    pub bindings: BTreeMap<KeyAction, KeyChord>,
}

impl Default for KeybindSettings {
    fn default() -> Self {
        let chord = |ctrl, shift, key: &str| KeyChord {
            ctrl,
            shift,
            alt: false,
            key: key.to_owned(),
        };
        let bindings = [
            (KeyAction::FocusAgentPane, chord(true, false, "1")),
            (KeyAction::FocusTerminalPane, chord(true, false, "2")),
            (KeyAction::SaveLayout, chord(true, false, "S")),
            (KeyAction::ResetLayout, chord(true, true, "R")),
        ]
        .into_iter()
        .collect();
        Self { bindings }
    }
}

/// The root of `ui.toml`. Keys this build does not know are ignored on load and kept on
/// a theme save.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub version: u32,
    pub keybinds: KeybindSettings,
    pub theme_preset: ThemePreset,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            version: UI_SETTINGS_VERSION,
            keybinds: KeybindSettings::default(),
            theme_preset: ThemePreset::Graphite,
        }
    }
}

fn read_table(path: &Path) -> Result<toml::Table, SettingsError> {
    let document =
        std::fs::read_to_string(path).map_err(|error| SettingsError::Io(error.to_string()))?;
    let table: toml::Table = toml::from_str(&document)
        .map_err(|error| SettingsError::Serialization(error.to_string()))?;
    let version = match table.get("version") {
        None => UI_SETTINGS_VERSION,
        Some(value) => value
            .as_integer()
            .and_then(|version| u32::try_from(version).ok())
            .ok_or_else(|| SettingsError::Serialization("version must be a number".into()))?,
    };
    if version != UI_SETTINGS_VERSION {
        return Err(SettingsError::UnsupportedVersion {
            found: version,
            supported: UI_SETTINGS_VERSION,
        });
    }
    Ok(table)
}

/// Reads `path`.
///
/// # Errors
/// The file cannot be read, is not TOML this build understands, or is of another version.
pub fn load_settings(path: &Path) -> Result<UiSettings, SettingsError> {
    toml::Value::Table(read_table(path)?)
        .try_into()
        .map_err(|error: toml::de::Error| SettingsError::Serialization(error.to_string()))
}

/// Sets the theme preset of `path` (created when missing), keeping every other key. A file
/// that exists but does not load is left as it is: it may be a newer version's.
///
/// # Errors
/// The existing file does not load, or the write fails.
pub fn save_theme_preset(path: &Path, preset: ThemePreset) -> Result<(), SettingsError> {
    let mut table = if path.exists() {
        read_table(path)?
    } else {
        toml::Table::new()
    };
    table.insert(
        "version".into(),
        toml::Value::Integer(i64::from(UI_SETTINGS_VERSION)),
    );
    let preset = toml::Value::try_from(preset)
        .map_err(|error| SettingsError::Serialization(error.to_string()))?;
    table.insert("theme_preset".into(), preset);
    let document = toml::to_string_pretty(&table)
        .map_err(|error| SettingsError::Serialization(error.to_string()))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| SettingsError::Io(error.to_string()))?;
    }
    std::fs::write(path, document).map_err(|error| SettingsError::Io(error.to_string()))
}

/// The directory of the user's configuration: `$XDG_CONFIG_HOME/evorch`, else
/// `$HOME/.config/evorch`.
#[must_use]
pub fn user_config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(base) = std::env::var_os("LOCALAPPDATA").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(base).join("evorch").join("config"));
    }
    config_dir_from(
        std::env::var("XDG_CONFIG_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

fn config_dir_from(xdg: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(xdg) = xdg.filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(xdg).join("evorch"));
    }
    let home = home.filter(|dir| !dir.is_empty())?;
    Some(PathBuf::from(home).join(".config").join("evorch"))
}

#[derive(Debug, thiserror::Error)]
pub enum PanelKeybindError {
    /// A key of `[panel.keybinds]` is no action. The key is not shown: it comes from a file that
    /// may be an included one, and what it holds is not the window's to repeat.
    #[error("a panel.keybinds key names no known action")]
    Action,
    /// The chord of a known action does not read. The chord itself is not shown.
    #[error("the chord given for the panel key action {0:?} is not valid")]
    Chord(KeyAction),
}

/// `base` with the `[panel.keybinds]` chords laid over it.
///
/// # Errors
/// A name is no action, or a value no chord of a key egui knows.
pub fn panel_keybinds(
    base: &KeybindSettings,
    panel: &BTreeMap<String, String>,
) -> Result<KeybindSettings, PanelKeybindError> {
    let mut settings = base.clone();
    for (name, value) in panel {
        let action = KeyAction::from_name(name).ok_or(PanelKeybindError::Action)?;
        let chord: KeyChord = value
            .parse()
            .map_err(|_| PanelKeybindError::Chord(action))?;
        if egui::Key::from_name(&chord.key).is_none() {
            return Err(PanelKeybindError::Chord(action));
        }
        settings.bindings.insert(action, chord);
    }
    Ok(settings)
}

const ENV_PREFIX: &str = "EVORCH_";
const ENV_KEYBINDS: &str = "panel__keybinds__";

/// The `EVORCH_PANEL__KEYBINDS__<ACTION>` variables of `vars`, as the configuration
/// layer of the environment reads them: the prefix goes, the rest is lower-cased, and the
/// value is a TOML string, written with or without its quotes.
fn env_keybinds(
    vars: impl IntoIterator<Item = (String, String)>,
) -> Result<BTreeMap<String, String>, String> {
    let mut keybinds = BTreeMap::new();
    for (key, raw) in vars {
        let Some(rest) = key.strip_prefix(ENV_PREFIX) else {
            continue;
        };
        let Some(name) = rest
            .to_lowercase()
            .strip_prefix(ENV_KEYBINDS)
            .map(str::to_owned)
        else {
            continue;
        };
        let value = match raw.parse::<toml::Value>() {
            Ok(toml::Value::String(value)) => value,
            Ok(_) => return Err(format!("{key} must be a string")),
            Err(_) => raw,
        };
        keybinds.insert(name, value);
    }
    Ok(keybinds)
}

fn directory_has_pattern(directory: &Path) -> bool {
    directory.components().any(|part| {
        !matches!(part, std::path::Component::Prefix(p)
                if matches!(p.kind(), std::path::Prefix::VerbatimDisk(_)))
            && part.as_os_str().to_string_lossy().contains(['*', '?'])
    })
}

/// The files of the `include` list in the root of `main`, in the order the core merges them.
/// The same rules as the core's loader (relative to `config_dir`, `~/`, a pattern only in the
/// last component, each real file once, a missing direct file skipped), kept here because the
/// GUI has no configuration type; the fixture of both is `config/tests/fixtures/include_parity.toml`.
fn include_paths(
    config_dir: &Path,
    main: &toml::Table,
    home: Option<&Path>,
) -> Result<Vec<PathBuf>, String> {
    use std::collections::BTreeSet;
    let Some(list) = main.get("include") else {
        return Ok(Vec::new());
    };
    let entries = list
        .as_array()
        .ok_or("include must be a list of file paths")?;
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let mut seen = BTreeSet::from([real(&config_dir.join("config.toml"))]);
    let mut files = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let unsupported = || format!("unsupported include entry at index {index}");
        let inaccessible = |error: std::io::Error| {
            format!(
                "cannot read include entry at index {index} ({})",
                error.kind()
            )
        };
        let entry = entry
            .as_str()
            .filter(|entry| !entry.trim().is_empty())
            .ok_or("include entries must be non-empty strings")?;
        if entry.ends_with(std::path::is_separator)
            || entry.contains("**")
            || entry.contains(['[', '{'])
        {
            return Err(unsupported());
        }
        let relative = entry.strip_prefix("~/");
        let path = Path::new(relative.unwrap_or(entry));
        // Joining to a verbatim Windows base can erase a wildcard before ..
        if path.parent().is_some_and(directory_has_pattern) {
            return Err(unsupported());
        }
        #[cfg(windows)]
        if (relative.is_some() || !path.is_absolute())
            && matches!(
                path.components().next(),
                Some(std::path::Component::Prefix(_) | std::path::Component::RootDir)
            )
        {
            return Err(unsupported());
        }
        let path = if let Some(rest) = relative {
            home.filter(|dir| !dir.as_os_str().is_empty())
                .ok_or("include uses ~/ but the home directory is not set")?
                .join(rest)
        } else if entry.starts_with('~') {
            return Err(unsupported());
        } else if path.is_absolute() {
            path.to_owned()
        } else {
            config_dir.join(path)
        };
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(unsupported)?
            .to_owned();
        let directory = path.parent().unwrap_or_else(|| Path::new("."));
        if directory_has_pattern(directory) {
            return Err(unsupported());
        }
        let direct = !name.contains(['*', '?']);
        let candidates = if direct {
            if real(&path) == real(&config_dir.join("config.toml")) {
                return Err("include refers to the main file itself".into());
            }
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_file() => vec![path],
                Ok(_) => {
                    return Err(format!(
                        "include entry at index {index} is not a regular file"
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(inaccessible(error)),
            }
        } else {
            let entries = match std::fs::read_dir(directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(inaccessible(error)),
            };
            let mut found = Vec::new();
            for entry in entries {
                let entry = entry.map_err(inaccessible)?;
                let file = entry.file_name().to_string_lossy().into_owned();
                if glob_matches(&name, &file) {
                    match std::fs::metadata(entry.path()) {
                        Ok(metadata) if metadata.is_file() => found.push((file, entry.path())),
                        Ok(_) => (),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                        Err(error) => return Err(inaccessible(error)),
                    }
                }
            }
            found.sort();
            found.into_iter().map(|(_, path)| path).collect()
        };
        for candidate in candidates {
            if seen.insert(real(&candidate)) {
                files.push(candidate);
            }
        }
    }
    Ok(files)
}

/// `*` matches any run of characters (also none), `?` exactly one.
fn glob_matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                backtrack = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match backtrack {
                Some((star, matched)) => {
                    backtrack = Some((star, matched + 1));
                    p = star + 1;
                    n = matched + 1;
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// The 1-based line and column of byte offset `offset` of `text`. A parse failure is reported
/// by position alone: the parser's own text quotes the offending line.
fn line_and_column(text: &str, offset: usize) -> (usize, usize) {
    let mut end = offset.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let before = &text[..end];
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(0, |row| row.chars().count())
        + 1;
    (line, column)
}

/// `[panel.keybinds]` of the main file, then of the files its `include` list names, then of
/// `env`, a later layer winning per action. A file that does not read is an error:
/// nothing is applied.
fn panel_table(
    config_dir: &Path,
    env: impl IntoIterator<Item = (String, String)>,
) -> Result<BTreeMap<String, String>, String> {
    let main = config_dir.join("config.toml");
    let read = |path: &Path| -> Result<Option<toml::Table>, String> {
        match std::fs::read_to_string(path) {
            Ok(document) => toml::from_str(&document).map(Some).map_err(|error| {
                let (line, column) = error
                    .span()
                    .map_or((1, 1), |span| line_and_column(&document, span.start));
                format!(
                    "{}: invalid TOML at line {line}, column {column}",
                    path.display()
                )
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    };
    let mut layers = Vec::new();
    let main_table = read(&main)?;
    let included = match &main_table {
        Some(table) => {
            let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(PathBuf::from);
            include_paths(config_dir, table, home.as_deref())?
        }
        None => Vec::new(),
    };
    layers.extend(main_table.map(|table| (main.clone(), table)));
    for path in included {
        if let Some(table) = read(&path)? {
            if table.contains_key("include") {
                return Err(format!(
                    "{}: an included file cannot have an include list",
                    path.display()
                ));
            }
            layers.push((path, table));
        }
    }
    let mut keybinds = BTreeMap::new();
    for (path, table) in layers {
        let Some(layer) = table
            .get("panel")
            .and_then(toml::Value::as_table)
            .and_then(|panel| panel.get("keybinds"))
            .and_then(toml::Value::as_table)
        else {
            continue;
        };
        for (name, value) in layer {
            let value = value.as_str().ok_or_else(|| {
                format!("{}: a panel.keybinds value is not a string", path.display())
            })?;
            keybinds.insert(name.clone(), value.to_owned());
        }
    }
    keybinds.extend(env_keybinds(env)?);
    Ok(keybinds)
}

/// `base` with the `[panel.keybinds]` of the configuration in `config_dir` and of the
/// process environment over it. A configuration that does not read leaves `base`, and so
/// does a binding that does not resolve, each with a warning.
#[must_use]
pub fn configured_panel_keybinds(base: &KeybindSettings, config_dir: &Path) -> KeybindSettings {
    configured_panel_keybinds_with(base, config_dir, std::env::vars())
}

fn configured_panel_keybinds_with(
    base: &KeybindSettings,
    config_dir: &Path,
    env: impl IntoIterator<Item = (String, String)>,
) -> KeybindSettings {
    let panel = match panel_table(config_dir, env) {
        Ok(panel) => panel,
        Err(error) => {
            tracing::warn!(%error, "configuration load failed; panel keybinds not applied");
            return base.clone();
        }
    };
    panel_keybinds(base, &panel).unwrap_or_else(|error| {
        tracing::warn!(%error, "panel keybinds not applied");
        base.clone()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycle_role_is_unbound_by_default_but_parses_from_config() {
        let source = "[keybinds.bindings]\ncycle_agent_role = 'Alt+R'";
        let settings: UiSettings = toml::from_str(source).expect("role config");
        let expected: KeyChord = "Alt+R".parse().expect("Alt+R chord");
        assert_eq!(
            settings.keybinds.bindings[&KeyAction::CycleAgentRole],
            expected
        );
        assert!(
            !KeybindSettings::default()
                .bindings
                .contains_key(&KeyAction::CycleAgentRole)
        );
    }

    #[test]
    fn chords_round_trip_and_reject_what_they_cannot_read() {
        for source in ["Ctrl+S", "Ctrl+Shift+R", "Alt+F9", "1"] {
            let parsed = KeyChord::from_str(source).expect("valid chord must parse");
            assert_eq!(KeyChord::from_str(&parsed.to_string()), Ok(parsed));
        }
        for source in ["Ctrl+", "Meta+S", "Ctrl+Ctrl+S", ""] {
            assert_eq!(
                KeyChord::from_str(source),
                Err(SettingsError::InvalidKeyChord(source.to_owned()))
            );
        }
    }

    #[test]
    fn a_theme_save_keeps_the_rest_of_the_file_and_creates_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("ui.toml");
        save_theme_preset(&path, ThemePreset::TokyoNight).unwrap();
        assert_eq!(
            load_settings(&path).unwrap().theme_preset,
            ThemePreset::TokyoNight
        );

        std::fs::write(
            &path,
            "version = 1\n[keybinds.bindings]\nsave_layout = 'Alt+S'\n[sidebar_view]\nproject_sort = 'name'\n",
        )
        .unwrap();
        save_theme_preset(&path, ThemePreset::HighContrast).unwrap();
        let settings = load_settings(&path).unwrap();
        assert_eq!(settings.theme_preset, ThemePreset::HighContrast);
        assert_eq!(
            settings.keybinds.bindings[&KeyAction::SaveLayout].to_string(),
            "Alt+S"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("project_sort"),
            "unknown keys survive: {text}"
        );
    }

    #[test]
    fn a_file_of_another_version_is_neither_loaded_nor_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui.toml");
        std::fs::write(&path, "version = 2\n").unwrap();
        assert_eq!(
            load_settings(&path),
            Err(SettingsError::UnsupportedVersion {
                found: 2,
                supported: 1
            })
        );
        assert!(save_theme_preset(&path, ThemePreset::TokyoNight).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "version = 2\n");
    }

    #[test]
    fn panel_keybinds_of_the_main_file_and_included_files_override_ui_toml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "include = [\"config.d/*.toml\"]\n[panel.keybinds]\nsave_layout = 'Alt+S'\nreset_layout = 'Alt+R'\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("config.d")).unwrap();
        std::fs::write(
            dir.path().join("config.d").join("10-keys.toml"),
            "[panel.keybinds]\nreset_layout = 'Alt+Shift+R'\n",
        )
        .unwrap();
        let settings = configured_panel_keybinds_with(&KeybindSettings::default(), dir.path(), []);
        assert_eq!(
            settings.bindings[&KeyAction::SaveLayout].to_string(),
            "Alt+S"
        );
        assert_eq!(
            settings.bindings[&KeyAction::ResetLayout].to_string(),
            "Shift+Alt+R"
        );
    }

    #[test]
    fn a_binding_that_does_not_resolve_leaves_the_base() {
        let base = KeybindSettings::default();
        for table in [
            [("unknown_action", "Alt+S")],
            [("save_layout", "Meta+S")],
            [("save_layout", "Alt+NoSuchKey")],
        ] {
            let panel = table
                .into_iter()
                .map(|(name, chord)| (name.to_owned(), chord.to_owned()))
                .collect();
            assert!(panel_keybinds(&base, &panel).is_err());
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[panel.keybinds]\nsave_layout = 'Alt+NoSuchKey'\n",
        )
        .unwrap();
        assert_eq!(configured_panel_keybinds_with(&base, dir.path(), []), base);
    }

    #[test]
    fn a_binding_that_does_not_resolve_is_reported_without_its_text() {
        const DUMMY: &str = "dummy-secret-value-42";
        let base = KeybindSettings::default();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "include = [\"inc.toml\"]\n").unwrap();
        for (included, shown) in [
            (
                format!("[panel.keybinds]\nsave_layout = \"{DUMMY}\"\n"),
                "SaveLayout",
            ),
            (
                format!("[panel.keybinds]\nsave_layout = \"Alt+`{DUMMY}`\"\n"),
                "SaveLayout",
            ),
            (
                format!("[panel.keybinds]\n{DUMMY} = \"Alt+S\"\n"),
                "no known action",
            ),
            (
                format!("[panel.keybinds]\nsave_layout = 7\n{DUMMY} = 1\n"),
                "not a string",
            ),
        ] {
            std::fs::write(dir.path().join("inc.toml"), &included).unwrap();
            let table = panel_table(dir.path(), []);
            let error = match table {
                Ok(panel) => panel_keybinds(&base, &panel)
                    .expect_err("the binding must not resolve")
                    .to_string(),
                Err(error) => error,
            };
            assert!(!error.contains(DUMMY), "{error}");
            assert!(error.contains(shown), "{error}");
            assert_eq!(
                configured_panel_keybinds_with(&base, dir.path(), []),
                base,
                "{error}"
            );
        }
    }

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn the_environment_overrides_the_files_and_ui_toml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "include = [\"config.d/*.toml\"]\n[panel.keybinds]\nsave_layout = 'Alt+S'\nreset_layout = 'Alt+R'\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("config.d")).unwrap();
        std::fs::write(
            dir.path().join("config.d").join("10-keys.toml"),
            "[panel.keybinds]\nreset_layout = 'Alt+Shift+R'\n",
        )
        .unwrap();
        let settings = configured_panel_keybinds_with(
            &KeybindSettings::default(),
            dir.path(),
            env(&[
                ("EVORCH_PANEL__KEYBINDS__RESET_LAYOUT", "Alt+T"),
                ("EVORCH_PANEL__KEYBINDS__FOCUS_TERMINAL_PANE", "\"Alt+Y\""),
                ("OTHER_PANEL__KEYBINDS__SAVE_LAYOUT", "Alt+Q"),
                ("EVORCH_THEME", "x"),
            ]),
        );
        let chord = |action: KeyAction| settings.bindings[&action].to_string();
        assert_eq!(
            chord(KeyAction::ResetLayout),
            "Alt+T",
            "env beats the included file"
        );
        assert_eq!(chord(KeyAction::FocusTerminalPane), "Alt+Y", "quoted value");
        assert_eq!(
            chord(KeyAction::SaveLayout),
            "Alt+S",
            "file kept when env is silent"
        );
    }

    #[test]
    fn a_custom_ui_toml_stays_under_the_files_and_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[panel.keybinds]\nsave_layout = 'Alt+S'\n",
        )
        .unwrap();
        let mut base = KeybindSettings::default();
        let custom = |text: &str| text.parse::<KeyChord>().unwrap();
        base.bindings.insert(KeyAction::SaveLayout, custom("Alt+1"));
        base.bindings
            .insert(KeyAction::ResetLayout, custom("Alt+2"));
        base.bindings
            .insert(KeyAction::FocusAgentPane, custom("Alt+3"));
        let settings = configured_panel_keybinds_with(
            &base,
            dir.path(),
            env(&[("EVORCH_PANEL__KEYBINDS__RESET_LAYOUT", "Alt+T")]),
        );
        let chord = |action: KeyAction| settings.bindings[&action].to_string();
        assert_eq!(
            chord(KeyAction::SaveLayout),
            "Alt+S",
            "the file beats ui.toml"
        );
        assert_eq!(
            chord(KeyAction::ResetLayout),
            "Alt+T",
            "the environment beats ui.toml"
        );
        assert_eq!(
            chord(KeyAction::FocusAgentPane),
            "Alt+3",
            "ui.toml stays where nothing overrides it"
        );
    }

    #[test]
    fn an_environment_binding_that_does_not_resolve_leaves_the_base() {
        let dir = tempfile::tempdir().unwrap();
        let base = KeybindSettings::default();
        for bad in [
            env(&[("EVORCH_PANEL__KEYBINDS__SAVE_LAYOUT", "Alt+NoSuchKey")]),
            env(&[("EVORCH_PANEL__KEYBINDS__SAVE_LAYOUT", "3")]),
            env(&[("EVORCH_PANEL__KEYBINDS__NOT_AN_ACTION", "Alt+S")]),
        ] {
            assert_eq!(configured_panel_keybinds_with(&base, dir.path(), bad), base);
        }
    }

    #[test]
    fn a_broken_included_file_is_reported_by_place_and_never_by_text() {
        const DUMMY: &str = "dummy-secret-value-42";
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "include = [\"inc.toml\"]\n").unwrap();
        std::fs::write(
            dir.path().join("inc.toml"),
            format!("token = \"{DUMMY}\"\n{DUMMY} = [\n"),
        )
        .unwrap();
        let error = panel_table(dir.path(), []).expect_err("the file is not TOML");
        assert!(!error.contains(DUMMY), "{error}");
        assert!(
            error.contains("inc.toml") && error.contains("line"),
            "{error}"
        );
    }

    #[test]
    fn a_directory_named_like_a_dropin_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "include = [\"config.d/*.toml\"]\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("config.d").join("00-dir.toml")).unwrap();
        std::fs::write(
            dir.path().join("config.d").join("10-keys.toml"),
            "[panel.keybinds]\nsave_layout = 'Alt+S'\n",
        )
        .unwrap();
        let settings = configured_panel_keybinds_with(&KeybindSettings::default(), dir.path(), []);
        assert_eq!(
            settings.bindings[&KeyAction::SaveLayout].to_string(),
            "Alt+S"
        );
    }

    #[test]
    fn the_config_directory_follows_xdg_then_home() {
        assert_eq!(
            config_dir_from(Some("/x"), Some("/h")),
            Some(PathBuf::from("/x/evorch"))
        );
        assert_eq!(
            config_dir_from(Some(""), Some("/h")),
            Some(PathBuf::from("/h/.config/evorch"))
        );
        assert_eq!(config_dir_from(None, None), None);
    }

    #[test]
    fn empty_home_cannot_turn_an_include_into_a_cwd_lookup() {
        let table = toml::from_str("include = ['~/missing.toml']").unwrap();
        for home in [None, Some(Path::new(""))] {
            assert!(include_paths(Path::new("."), &table, home).is_err());
        }
    }

    /// The cases the core loader (`config` load_suite) runs as well: same files, same result.
    #[test]
    fn the_shared_parity_cases_hold_for_the_window_reader() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../config/tests/fixtures/include_parity.toml");
        let cases: toml::Table = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        for case in cases["case"].as_array().unwrap() {
            if !cfg!(windows)
                && case.get("windows_only").and_then(toml::Value::as_bool) == Some(true)
            {
                continue;
            }
            let name = case["name"].as_str().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let canonical = dir.path().canonicalize().unwrap();
            let literal = |base: &Path| {
                toml::Value::String(base.join("abs/a.toml").display().to_string()).to_string()
            };
            for (file, text) in case["files"].as_table().unwrap() {
                let text = text
                    .as_str()
                    .unwrap()
                    .replace("{absolute}", &literal(dir.path()))
                    .replace("{canonical}", &literal(&canonical));
                let target = dir.path().join(file);
                std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                std::fs::write(target, text).unwrap();
            }
            let read = panel_table(&canonical, []);
            if case["error"].as_bool().unwrap() {
                let error = read.expect_err(name);
                assert!(!error.contains("private-value"), "{name}");
            } else {
                let expected: BTreeMap<String, String> = case["expect"].clone().try_into().unwrap();
                assert_eq!(read.expect(name), expected, "{name}");
            }
        }
    }
}
