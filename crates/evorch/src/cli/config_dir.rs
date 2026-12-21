//! The user configuration directory a command line names, without loading
//! anything from it.
//!
//! The online commands only need the *name* of the directory: it identifies the
//! core to connect to (or start) and is where the core keeps its evaluations.
//! Reading the configuration is the core's job, so this module neither opens
//! the directory nor depends on the configuration crate. The rule is the one
//! of `config::user_config_dir`; the tests below pin each of its cases.

use std::path::PathBuf;

/// `<XDG_CONFIG_HOME>/evorch` when `XDG_CONFIG_HOME` is set and not empty,
/// otherwise `<HOME>/.config/evorch`; `None` when neither is usable. A value that is
/// not valid UTF-8 counts as unset.
pub fn user_config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(base) = std::env::var_os("LOCALAPPDATA").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(base).join("evorch").join("config"));
    }
    user_config_dir_from(
        std::env::var("XDG_CONFIG_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

fn user_config_dir_from(xdg: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(xdg) = xdg.filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(xdg).join("evorch"));
    }
    let home = home.filter(|dir| !dir.is_empty())?;
    Some(PathBuf::from(home).join(".config").join("evorch"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_non_empty_xdg_config_home_wins_over_home() {
        assert_eq!(
            user_config_dir_from(Some("/x"), Some("/h")),
            Some(PathBuf::from("/x/evorch"))
        );
        assert_eq!(
            user_config_dir_from(Some("/x"), None),
            Some(PathBuf::from("/x/evorch"))
        );
    }

    #[test]
    fn home_is_used_when_xdg_config_home_is_unset_or_empty() {
        let expected = Some(PathBuf::from("/h/.config/evorch"));
        assert_eq!(user_config_dir_from(None, Some("/h")), expected);
        assert_eq!(user_config_dir_from(Some(""), Some("/h")), expected);
    }

    #[test]
    fn nothing_resolves_without_a_usable_base_directory() {
        assert_eq!(user_config_dir_from(None, None), None);
        assert_eq!(user_config_dir_from(Some(""), None), None);
        assert_eq!(user_config_dir_from(None, Some("")), None);
        assert_eq!(user_config_dir_from(Some(""), Some("")), None);
    }
}
