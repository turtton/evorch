//! Reading `[github]` from the main `config.toml`, keeping "observed" apart from "cannot be
//! observed": only an observation may grant anything or count as the owner removing a binding.
//!
//! Included files are not read: a missing include cannot be told apart from an explicit removal.

use std::io::ErrorKind;
use std::path::Path;

use crate::types::github::{self, GithubSettings};

/// What the main file says about the GitHub intake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubRead {
    /// The file was read. Without a `[github]` section these are the empty settings.
    Observed(GithubSettings),
    /// The settings are unknown.
    Unobservable(GithubUnobservable),
}

/// Why the settings are unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubUnobservable {
    MainFileMissing,
    Unreadable,
    NotToml,
    SectionNotTable,
}

/// Reads `<config_dir>/config.toml`.
pub fn read_github(config_dir: &Path) -> GithubRead {
    let unobservable = GithubRead::Unobservable;
    match std::fs::read(config_dir.join(crate::load::USER_MAIN_FILE)) {
        Ok(bytes) => std::str::from_utf8(&bytes).map_or_else(
            |_| unobservable(GithubUnobservable::Unreadable),
            parse_github_text,
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            unobservable(GithubUnobservable::MainFileMissing)
        }
        Err(_) => unobservable(GithubUnobservable::Unreadable),
    }
}

/// [`read_github`] on a text of the main file.
pub fn parse_github_text(text: &str) -> GithubRead {
    let Ok(document) = toml::from_str::<toml::Table>(text) else {
        return GithubRead::Unobservable(GithubUnobservable::NotToml);
    };
    match document.get(github::KEY) {
        None => GithubRead::Observed(GithubSettings::default()),
        Some(toml::Value::Table(section)) => GithubRead::Observed(github::parse(section)),
        Some(_) => GithubRead::Unobservable(GithubUnobservable::SectionNotTable),
    }
}
