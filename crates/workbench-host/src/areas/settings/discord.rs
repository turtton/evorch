//! Project settings' Discord form: its view and the two commands that write it (ADR 0047 §5,
//! issue #1413).
//!
//! The commands run in the order that keeps a slow keyring or a slow Discord from holding up any
//! other save:
//!
//! 1. the target (the project's binding, its keyring account, the files that define it) is read
//!    from the files, with no lock;
//! 2. a first save names the bot by asking the stored token's owner, which waits for the keyring
//!    and for Discord, again with no lock;
//! 3. only then the writer lock is taken: the target is read again, and a target that moved while
//!    waiting ends the save as stale without a write. What is written is the text of the main
//!    file edited at the binding's own keys by [`ConfigStore::save_edited`], which keeps every
//!    check of a settings save (revision, strict load, `guard_discord`, the proof recheck right
//!    before the rename). No keyring and no Discord is asked under the lock.
//!
//! A binding an included file defines, even in part, is not written here.

use std::path::{Path, PathBuf};

use config::{DiscordBindingChange, DiscordId, discord_binding_text};
use workbench_protocol::namespaces::settings::{
    DiscordBindingSettings, DiscordDefinition, ProjectDiscordSettingsView,
    SaveProjectDiscordSettings, SetProjectDiscordEnabled,
};

use super::store::SaveError;
use super::*;
use crate::discord::editor::{DiscordEditor, EditorError};
use crate::discord::target::Target;

impl From<EditorError> for Failure {
    fn from(error: EditorError) -> Self {
        Self {
            code: error.code(),
            message: error.message().into(),
        }
    }
}

fn refuse(message: &str) -> Failure {
    Failure {
        code: ErrorCode::InvalidRequest,
        message: message.into(),
    }
}

fn read_only(target: &Target) -> Failure {
    let files: Vec<String> = target
        .defining_files
        .iter()
        .map(|file| file.display().to_string())
        .collect();
    Failure {
        code: ErrorCode::InvalidRequest,
        message: sanitize(&format!(
            "this Discord binding is defined in an included file and is read-only here; edit it in {}",
            files.join(", ")
        )),
    }
}

impl SettingsArea {
    /// Give the Discord form what it needs to name targets and bots. Without it the form has no
    /// view and both commands are refused.
    pub fn set_discord_editor(&self, editor: Arc<DiscordEditor>) {
        if let Some(inner) = &self.inner {
            let _ = inner.discord_editor.set(editor);
        }
    }

    /// The Discord form of the project at `root`, or `None` when the configuration cannot be read
    /// strictly or this core has no editor. One read of the files; no keyring and no network.
    pub(crate) fn project_discord_settings(
        &self,
        root: &Path,
    ) -> Option<ProjectDiscordSettingsView> {
        let inner = self.inner.as_ref()?;
        let editor = inner.discord_editor.get()?;
        // The revision is read first: a file that changes in between makes a later save stale,
        // never a save that overwrites what the form did not show.
        let revision = inner.store.revision().ok()?;
        let target = editor.target(root).ok()?;
        let definition = match (&target.existing, target.included()) {
            (None, _) => DiscordDefinition::None,
            (Some(_), false) => DiscordDefinition::MainFile,
            (Some(_), true) => DiscordDefinition::IncludedFiles {
                files: target
                    .defining_files
                    .iter()
                    .map(|file| file.display().to_string())
                    .collect(),
            },
        };
        let binding = target
            .existing
            .as_ref()
            .map(|binding| DiscordBindingSettings {
                enabled: binding.enabled,
                guild_id: binding.guild_id.to_string(),
                channel_id: binding.channel_id.to_string(),
                bot_user_id: binding.bot_user_id.to_string(),
                intake_thread: binding.intake_thread.clone(),
                content_disclosure_confirmed: binding.content_disclosure_confirmed,
                auto_reply: binding.auto_reply,
                users: u32::try_from(binding.users.len()).unwrap_or(u32::MAX),
                roles: u32::try_from(binding.roles.len()).unwrap_or(u32::MAX),
            });
        Some(ProjectDiscordSettingsView {
            revision,
            definition,
            binding,
            account: target.account.clone(),
            account_shared: target.account_shared || editor.foreign(&target),
        })
    }
}

impl Inner {
    fn editor(&self) -> Result<Arc<DiscordEditor>, Failure> {
        self.discord_editor.get().cloned().ok_or(Failure {
            code: ErrorCode::UnsupportedCapability,
            message: "this core cannot edit Discord settings".into(),
        })
    }

    async fn read_target(editor: &Arc<DiscordEditor>, root: &Path) -> Result<Target, Failure> {
        let (editor, root) = (editor.clone(), root.to_path_buf());
        Self::blocking(move || editor.target(&root))
            .await?
            .map_err(Failure::from)
    }

    /// Save the fields of the project's binding, adding the binding (turned off, automatic
    /// replies off) when the project has none.
    pub(super) async fn save_project_discord(
        &self,
        save: SaveProjectDiscordSettings,
        root: PathBuf,
        verified: Option<crate::issue_submission::VerifiedLocal>,
    ) -> Result<Done, Failure> {
        let proof = verified
            .filter(crate::issue_submission::VerifiedLocal::is_live)
            .ok_or_else(|| Failure::from(EditorError::NotLive))?;
        let editor = self.editor()?;
        let target = Self::read_target(&editor, &root).await?;
        if target.included() {
            return Err(read_only(&target));
        }
        let bot = match &target.existing {
            Some(existing) => existing.bot_user_id.clone(),
            None => {
                if save.auto_reply {
                    return Err(refuse(
                        "automatic replies can be turned on once the binding is saved",
                    ));
                }
                editor
                    .resolve_bot(&target, &proof)
                    .await
                    .map_err(Failure::from)?
            }
        };
        let ids =
            |text: &str| DiscordId::try_from(text).map_err(|_| refuse("that is not a Discord ID"));
        let (guild_id, channel_id) = (ids(&save.guild_id)?, ids(&save.channel_id)?);
        let change = match &target.existing {
            None => DiscordBindingChange::Create {
                name: target.name.clone(),
                project_root: target.root.clone(),
                guild_id: guild_id.clone(),
                channel_id: channel_id.clone(),
                bot_user_id: bot,
                intake_thread: save.intake_thread.clone(),
                account: target.account.clone(),
                content_disclosure_confirmed: save.content_disclosure_confirmed,
            },
            Some(_) => DiscordBindingChange::Update {
                name: target.name.clone(),
                enabled: None,
                guild_id: Some(guild_id.clone()),
                channel_id: Some(channel_id.clone()),
                intake_thread: Some(save.intake_thread.clone()),
                content_disclosure_confirmed: Some(save.content_disclosure_confirmed),
                auto_reply: Some(save.auto_reply),
            },
        };
        let wanted = (
            guild_id,
            channel_id,
            save.intake_thread.clone(),
            save.content_disclosure_confirmed,
        );
        let name = target.name.clone();
        let auto_reply = target.existing.as_ref().map(|_| save.auto_reply);
        self.write_discord(
            (editor, root),
            target,
            save.expected_revision,
            proof,
            change,
            move |effective| {
                let binding = effective.discord.bindings.get(&name).ok_or_else(|| {
                    SaveError::Invalid("the binding is not in the saved configuration".into())
                })?;
                let same = (
                    binding.guild_id.clone(),
                    binding.channel_id.clone(),
                    binding.intake_thread.clone(),
                    binding.content_disclosure_confirmed,
                ) == wanted
                    && auto_reply.is_none_or(|auto| binding.auto_reply == auto);
                if same {
                    Ok(())
                } else {
                    Err(SaveError::Invalid(
                        "another layer of the configuration overrides these settings".into(),
                    ))
                }
            },
        )
        .await
    }

    /// Turn the project's binding on or off.
    pub(super) async fn set_project_discord_enabled(
        &self,
        set: SetProjectDiscordEnabled,
        root: PathBuf,
        verified: Option<crate::issue_submission::VerifiedLocal>,
    ) -> Result<Done, Failure> {
        let proof = verified
            .filter(crate::issue_submission::VerifiedLocal::is_live)
            .ok_or_else(|| Failure::from(EditorError::NotLive))?;
        let editor = self.editor()?;
        let target = Self::read_target(&editor, &root).await?;
        if target.included() {
            return Err(read_only(&target));
        }
        let Some(existing) = &target.existing else {
            return Err(refuse(
                "this project has no Discord binding to turn on or off",
            ));
        };
        if set.enabled && !existing.content_disclosure_confirmed {
            return Err(refuse(
                "confirm the disclosure and save the settings before turning the binding on",
            ));
        }
        let change = DiscordBindingChange::Update {
            name: target.name.clone(),
            enabled: Some(set.enabled),
            guild_id: None,
            channel_id: None,
            intake_thread: None,
            content_disclosure_confirmed: None,
            auto_reply: None,
        };
        let name = target.name.clone();
        let enabled = set.enabled;
        self.write_discord(
            (editor, root),
            target,
            set.expected_revision,
            proof,
            change,
            move |effective| match effective.discord.bindings.get(&name) {
                Some(binding) if binding.enabled == enabled => Ok(()),
                _ => Err(SaveError::Invalid(
                    "another layer of the configuration overrides this setting".into(),
                )),
            },
        )
        .await
    }

    /// The writer lock, the second reading of the target and the typed save: nothing here waits
    /// for the keyring or for Discord.
    async fn write_discord(
        &self,
        (editor, root): (Arc<DiscordEditor>, PathBuf),
        target: Target,
        expected: SettingsRevision,
        proof: crate::issue_submission::VerifiedLocal,
        change: DiscordBindingChange,
        verify: impl FnOnce(&config::Config) -> Result<(), SaveError> + Send + 'static,
    ) -> Result<Done, Failure> {
        let store = self.store.clone();
        let guard = self.writer.clone().lock_owned().await;
        let before = target.key();
        let revision = Self::blocking(move || {
            let _writer = guard;
            let now = editor.target(&root).map_err(Failure::from)?;
            if now.key() != before {
                return Err(Failure::from(EditorError::Stale));
            }
            store
                .save_edited(
                    &expected,
                    Some(&proof),
                    |text, _| discord_binding_text(text, &change).map_err(SaveError::from),
                    verify,
                )
                .map_err(Failure::from)
        })
        .await??;
        self.reread().await?;
        Ok(Done {
            revision: Some(revision),
            message: None,
        })
    }
}
