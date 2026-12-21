//! Which binding, keyring account and files a project's Discord settings are about.
//!
//! Everything the client must not choose is decided here from the registered project's
//! canonical root and the configuration as it stands:
//!
//! * the binding is the one whose canonical `project_root` is the project's root, whatever name
//!   the owner gave it; a new binding gets a name and a keyring account made from a hash of the
//!   root, so a rename of the project never moves them;
//! * the keyring account is the binding's own; an account that another binding or a provider
//!   also names is *shared*, and Project settings stores and removes no token under it;
//! * a binding that an included file defines, even in part, belongs to that file.
//!
//! A [`Target`] is read without any lock and kept only as a [`TargetKey`] to compare with a
//! second reading: whatever waited in between (the keyring, Discord) must find the same target
//! again before it writes.

use std::path::{Path, PathBuf};

use config::{Config, DiscordFile, DiscordId, DiscordIntakeFile, LoadOptions};
use sha2::{Digest, Sha256};

use crate::discord_binding::canonical;

/// Why no target could be named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetError {
    /// The user configuration cannot be read strictly, so nothing is judged on it.
    Unreadable,
    /// The project's root cannot be resolved on disk.
    RootUnavailable,
    /// More than one binding names this root (two spellings of one path).
    Ambiguous,
    /// A binding of another project already has the name a new binding would get.
    NameTaken,
    /// The binding's keyring account is reserved for another use (an OpenRouter Management key).
    ReservedAccount,
}

/// What a reading of the target says, for comparing with another reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TargetKey {
    root: PathBuf,
    name: String,
    account: String,
    bot_user_id: Option<DiscordId>,
    defining_files: Vec<PathBuf>,
    shared_with: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Target {
    pub root: PathBuf,
    /// The binding's name: the owner's own, or the one a new binding gets.
    pub name: String,
    /// The keyring account of the token: the binding's own, or the one a new binding gets.
    pub account: String,
    /// The binding of this project, when the configuration has one: its guilds and channels as the
    /// owner's text has them.
    pub existing: Option<DiscordIntakeFile>,
    /// A binding of the Phase 1 text names this project and stays closed.
    pub closed: bool,
    /// The included files that define the binding, in whole or in part.
    pub defining_files: Vec<PathBuf>,
    /// The other bindings (`binding <name>`) and providers (`provider <name>`) that name the same
    /// keyring account, sorted. Changing the token changes it for them too.
    pub shared_with: Vec<String>,
}

fn options(dir: &Path) -> LoadOptions {
    LoadOptions {
        user_config_dir: Some(dir.to_path_buf()),
        read_env: false,
        ..Default::default()
    }
}

/// A short stable name of a root, so the same project always gets the same names.
fn root_hash(root: &Path) -> String {
    let digest = Sha256::digest(root.as_os_str().as_encoded_bytes());
    digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The binding name and the keyring account a new binding of the project at `root` gets.
pub(crate) fn planned_names(root: &Path) -> (String, String) {
    let hash = root_hash(root);
    (format!("p-{hash}"), format!("discord-{hash}"))
}

impl Target {
    /// Read the target of the project at `root` from the files in `dir` as they are now. File
    /// I/O only; no lock, no keyring and no network.
    pub(crate) fn read(dir: &Path, root: &Path) -> Result<Self, TargetError> {
        let effective = Config::load_strict(&options(dir)).map_err(|_| TargetError::Unreadable)?;
        let text = match std::fs::read_to_string(dir.join("config.toml")) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(_) => return Err(TargetError::Unreadable),
        };
        Self::from_parts(dir, &text, &effective, root)
    }

    /// The target from a configuration already loaded and the text of the main file it was
    /// loaded with.
    pub(crate) fn from_parts(
        dir: &Path,
        main_text: &str,
        effective: &Config,
        root: &Path,
    ) -> Result<Self, TargetError> {
        let root = canonical(root).ok_or(TargetError::RootUnavailable)?;
        let file = DiscordFile::from(effective.discord.clone());
        let mut matching = file
            .bindings
            .iter()
            .filter(|(_, binding)| canonical(&binding.project_root).as_ref() == Some(&root));
        let found = matching.next();
        if matching.next().is_some() {
            return Err(TargetError::Ambiguous);
        }
        let (name, account, existing) = match found {
            Some((name, binding)) => (
                name.clone(),
                binding.credential.account.clone(),
                Some(binding.clone()),
            ),
            None => {
                let (name, account) = planned_names(&root);
                if file.bindings.contains_key(&name) {
                    return Err(TargetError::NameTaken);
                }
                (name, account, None)
            }
        };
        if config::types::provider::is_management_account(&account) {
            return Err(TargetError::ReservedAccount);
        }
        let defining_files = if existing.is_some() {
            config::discord_binding_defining_files(&options(dir), main_text, &name)
                .map_err(|_| TargetError::Unreadable)?
        } else {
            Vec::new()
        };
        let mut shared_with: Vec<String> = file
            .bindings
            .iter()
            .filter(|(other, binding)| *other != &name && binding.credential.account == account)
            .map(|(other, _)| format!("binding {other}"))
            .chain(
                effective
                    .providers
                    .iter()
                    .filter(|(_, provider)| {
                        matches!(
                            &provider.credential,
                            config::CredentialRefConfig::Keyring { account: used, .. } if used == &account
                        )
                    })
                    .map(|(other, _)| format!("provider {other}")),
            )
            .collect();
        shared_with.sort();
        shared_with.dedup();
        let closed = effective.discord_closed.iter().any(|closed| {
            closed.project_root.as_deref().and_then(canonical).as_ref() == Some(&root)
        });
        Ok(Self {
            root,
            name,
            account,
            existing,
            closed,
            defining_files,
            shared_with,
        })
    }

    pub(crate) fn key(&self) -> TargetKey {
        TargetKey {
            root: self.root.clone(),
            name: self.name.clone(),
            account: self.account.clone(),
            bot_user_id: self.existing.as_ref().map(|b| b.bot_user_id.clone()),
            defining_files: self.defining_files.clone(),
            shared_with: self.shared_with.clone(),
        }
    }

    /// A provider (not only another binding) names the same keyring account.
    pub(crate) fn used_by_provider(&self) -> bool {
        self.shared_with
            .iter()
            .any(|user| user.starts_with("provider "))
    }

    /// An included file defines the binding, so it is edited there.
    pub(crate) fn included(&self) -> bool {
        !self.defining_files.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
    }

    fn binding(root: &Path, thread: &str, channel: &str, account: &str) -> String {
        format!(
            "[discord.bindings.{thread}]\nproject_root = \"{}\"\nbot_user_id = \"3\"\nintake_thread = \"{thread}\"\n[discord.bindings.{thread}.credential]\ntype = \"keyring\"\nservice = \"evorch\"\naccount = \"{account}\"\n[discord.bindings.{thread}.guilds.1.channels.{channel}]\n",
            root.display()
        )
    }

    // Given: a project root and a configuration directory with no binding
    // When: the target is read
    // Then: the names are the hash-based ones, and they do not depend on anything but the root
    #[test]
    fn a_project_without_a_binding_gets_names_made_from_its_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let target = Target::read(dir.path(), root.path()).unwrap();
        let (name, account) = planned_names(&canonical(root.path()).unwrap());
        assert_eq!(
            (target.name.as_str(), target.account.as_str()),
            (name.as_str(), account.as_str())
        );
        assert!(target.existing.is_none() && !target.included() && target.shared_with.is_empty());
    }

    // Given: a hand-written binding for the root, spelled with a trailing slash and a symlink
    // When: the target is read
    // Then: the owner's own name and account are kept
    #[test]
    fn a_hand_written_binding_keeps_its_name_and_account_whatever_the_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        test_support::files::symlink_dir(root.path(), &link).unwrap();
        write(
            &dir.path().join("config.toml"),
            &binding(&link, "mine", "2", "my-bot"),
        );
        let target = Target::read(dir.path(), root.path()).unwrap();
        assert_eq!(target.name, "mine");
        assert_eq!(target.account, "my-bot");
        assert!(target.existing.is_some());
    }

    // Given: another binding and a provider that name the same keyring account
    // When: the target of the first binding is read
    // Then: the account is shared
    #[test]
    fn an_account_another_binding_or_provider_names_is_shared() {
        let dir = tempfile::tempdir().unwrap();
        let (mine, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let text = format!(
            "{}{}",
            binding(mine.path(), "mine", "2", "shared"),
            binding(other.path(), "other", "4", "shared")
        );
        write(&dir.path().join("config.toml"), &text);
        assert_eq!(
            Target::read(dir.path(), mine.path()).unwrap().shared_with,
            ["binding other"]
        );
    }

    // Given: a binding of another project that already has the name a new binding would get
    // When: the target of this project is read
    // Then: it is refused rather than written over
    #[test]
    fn a_name_taken_by_another_project_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (mine, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (name, _) = planned_names(&canonical(mine.path()).unwrap());
        write(
            &dir.path().join("config.toml"),
            &binding(other.path(), &name, "2", "acct"),
        );
        assert_eq!(
            Target::read(dir.path(), mine.path()).unwrap_err(),
            TargetError::NameTaken
        );
    }

    // Given: a binding an included file defines in part
    // When: the target is read
    // Then: the file is named and the target is not editable in the main file
    #[test]
    fn a_binding_an_included_file_defines_belongs_to_that_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("config.toml"),
            &format!(
                "include = [\"discord.toml\"]\n{}",
                binding(root.path(), "mine", "2", "acct")
            ),
        );
        write(
            &dir.path().join("discord.toml"),
            "[discord.bindings.mine]\nenabled = false\n",
        );
        let target = Target::read(dir.path(), root.path()).unwrap();
        assert!(target.included());
        assert_eq!(target.defining_files, [dir.path().join("discord.toml")]);
    }

    #[test]
    fn a_configuration_that_does_not_load_names_no_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        write(&dir.path().join("config.toml"), "this is = not [ toml");
        assert_eq!(
            Target::read(dir.path(), root.path()).unwrap_err(),
            TargetError::Unreadable
        );
    }
}
