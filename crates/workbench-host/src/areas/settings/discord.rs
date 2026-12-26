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

use config::{
    DiscordBindingChange, DiscordChannelChange, DiscordGuildChange, DiscordId, DiscordIntakeFile,
    discord_binding_text,
};
use workbench_protocol::namespaces::settings::{
    DiscordBindingSettings, DiscordChannelSettings, DiscordClosedReason, DiscordDefinition,
    DiscordGuildSettings, ProjectDiscordSettingsView, ResumeProjectDiscordWrites,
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

fn guild_settings(binding: &DiscordIntakeFile) -> Vec<DiscordGuildSettings> {
    binding
        .guilds
        .iter()
        .map(|(guild, file)| DiscordGuildSettings {
            guild_id: guild.to_string(),
            quarantine_role_id: file.quarantine_role_id.as_ref().map(ToString::to_string),
            channels: file
                .channels
                .iter()
                .map(|(channel, file)| DiscordChannelSettings {
                    channel_id: channel.to_string(),
                    content_disclosure_confirmed: file.content_disclosure_confirmed,
                    auto_reply: file.auto_reply,
                    discover_public_threads: file.discover_public_threads,
                    thread_auto_reply: file.thread_auto_reply,
                })
                .collect(),
        })
        .collect()
}

/// The guilds and their channels in the order the configuration keeps them (by Discord ID), the
/// order `guild_settings` reports, so that what was asked and what was saved compare as sets.
fn in_saved_order(mut guilds: Vec<DiscordGuildSettings>) -> Vec<DiscordGuildSettings> {
    for guild in &mut guilds {
        guild
            .channels
            .sort_by_key(|channel| DiscordId::try_from(channel.channel_id.as_str()).ok());
    }
    guilds.sort_by_key(|guild| DiscordId::try_from(guild.guild_id.as_str()).ok());
    guilds
}

fn guild_changes(guilds: &[DiscordGuildSettings]) -> Result<Vec<DiscordGuildChange>, Failure> {
    let id = |text: &str| DiscordId::try_from(text).map_err(|_| refuse("that is not a Discord ID"));
    guilds
        .iter()
        .map(|guild| {
            Ok(DiscordGuildChange {
                guild_id: id(&guild.guild_id)?,
                quarantine_role_id: guild.quarantine_role_id.as_deref().map(id).transpose()?,
                channels: guild
                    .channels
                    .iter()
                    .map(|channel| {
                        Ok(DiscordChannelChange {
                            channel_id: id(&channel.channel_id)?,
                            content_disclosure_confirmed: channel.content_disclosure_confirmed,
                            auto_reply: channel.auto_reply,
                            discover_public_threads: channel.discover_public_threads,
                            thread_auto_reply: channel.thread_auto_reply,
                        })
                    })
                    .collect::<Result<_, Failure>>()?,
            })
        })
        .collect()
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
                bot_user_id: binding.bot_user_id.to_string(),
                intake_thread: binding.intake_thread.clone(),
                lead_thread: binding.lead_thread.clone(),
                guilds: guild_settings(binding),
                users: u32::try_from(binding.users.len()).unwrap_or(u32::MAX),
                roles: u32::try_from(
                    binding
                        .guilds
                        .values()
                        .map(|guild| guild.roles.len())
                        .sum::<usize>(),
                )
                .unwrap_or(u32::MAX),
            });
        // Only what the core judges able to take a hand-off is offered; a save is judged again.
        let hand_off_candidates = match inner.discord_status.get() {
            Some(source) if !target.included() => {
                let intake = target
                    .existing
                    .as_ref()
                    .map_or("", |binding| binding.intake_thread.as_str());
                let mut found = source.hand_off_candidates(root, intake);
                found.truncate(workbench_protocol::namespaces::settings::MAX_HAND_OFF_CANDIDATES);
                found
            }
            _ => Vec::new(),
        };
        let guild_hints = match inner.discord_status.get() {
            Some(source) if !target.included() => source.guild_hints(root),
            _ => Vec::new(),
        };
        Some(ProjectDiscordSettingsView {
            revision,
            definition,
            binding,
            closed: (target.existing.is_none() && target.closed)
                .then_some(DiscordClosedReason::PhaseOneFormat),
            account: target.account.clone(),
            shared_with: target.shared_with.clone(),
            hand_off_candidates,
            guild_hints,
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
            None => editor
                .resolve_bot(&target, &proof)
                .await
                .map_err(Failure::from)?,
        };
        let guilds = guild_changes(&save.guilds)?;
        // An intake, or a conversation to hand off to, that the core would not accept is refused
        // here, before anything is written: a saved binding would otherwise show as saved and then
        // not connect, or never receive what it is handed. What did not change is not judged again.
        if let Some(source) = self.discord_status.get().cloned() {
            let existing = target.existing.as_ref();
            let intake_changed = existing.map(|binding| binding.intake_thread.as_str())
                != Some(save.intake_thread.as_str());
            let hand_off_changed = existing.and_then(|binding| binding.lead_thread.as_deref())
                != save.lead_thread.as_deref();
            if intake_changed || (hand_off_changed && save.lead_thread.is_some()) {
                let (intake, hand_off, root) = (
                    save.intake_thread.clone(),
                    save.lead_thread.clone(),
                    root.clone(),
                );
                let judged = Self::blocking(move || {
                    source.check_threads(
                        &root,
                        intake_changed.then_some(intake.as_str()),
                        hand_off.as_deref().map(|lead| (lead, intake.as_str())),
                    )
                })
                .await?;
                judged.map_err(|reason| refuse(&sanitize(&reason)))?;
            }
        }
        let change = match &target.existing {
            None => DiscordBindingChange::Create {
                name: target.name.clone(),
                project_root: target.root.clone(),
                bot_user_id: bot,
                intake_thread: save.intake_thread.clone(),
                lead_thread: save.lead_thread.clone(),
                account: target.account.clone(),
                guilds,
            },
            Some(_) => DiscordBindingChange::Update {
                name: target.name.clone(),
                enabled: None,
                intake_thread: Some(save.intake_thread.clone()),
                lead_thread: Some(save.lead_thread.clone()),
                guilds: Some(guilds),
            },
        };
        let name = target.name.clone();
        let wanted = (
            save.intake_thread.clone(),
            save.lead_thread.clone(),
            in_saved_order(save.guilds.clone()),
        );
        self.write_discord(
            (editor, root),
            target,
            save.expected_revision,
            proof,
            change,
            move |effective| {
                let file = config::DiscordFile::from(effective.discord.clone());
                let binding = file.bindings.get(&name).ok_or_else(|| {
                    SaveError::Invalid("the binding is not in the saved configuration".into())
                })?;
                if (
                    binding.intake_thread.clone(),
                    binding.lead_thread.clone(),
                    guild_settings(binding),
                ) == wanted
                {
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

    /// Lift one stop of one parent channel of the project's binding (the owner looked at Discord).
    /// It writes no configuration. A channel the project's binding does not hold lifts nothing.
    pub(super) fn resume_project_discord_writes(
        &self,
        resume: &ResumeProjectDiscordWrites,
        verified: Option<crate::issue_submission::VerifiedLocal>,
    ) -> Result<Done, Failure> {
        verified
            .filter(crate::issue_submission::VerifiedLocal::is_live)
            .ok_or_else(|| Failure::from(EditorError::NotLive))?;
        let source = self.discord_status.get().ok_or(Failure {
            code: ErrorCode::UnsupportedCapability,
            message: "this core has no Discord connection".into(),
        })?;
        match source.resume_writes(&resume.project, &resume.channel_id, resume.scope) {
            Ok(true) => Ok(Done {
                revision: None,
                message: None,
            }),
            Ok(false) => Err(refuse(
                "nothing is stopped there now (the stop may already have been lifted); nothing was changed",
            )),
            Err(()) => Err(refuse(
                "this project's Discord binding has no such channel, or the stop could not be lifted",
            )),
        }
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
        if set.enabled
            && !existing
                .guilds
                .values()
                .flat_map(|guild| guild.channels.values())
                .all(|channel| channel.content_disclosure_confirmed)
        {
            return Err(refuse(
                "confirm the disclosure and save the settings before turning the binding on",
            ));
        }
        let change = DiscordBindingChange::Update {
            name: target.name.clone(),
            enabled: Some(set.enabled),
            intake_thread: None,
            lead_thread: None,
            guilds: None,
        };
        let name = target.name.clone();
        let enabled = set.enabled;
        self.write_discord(
            (editor, root),
            target,
            set.expected_revision,
            proof,
            change,
            move |effective| match effective
                .discord
                .bindings
                .iter()
                .find(|(source, _)| config::binding_of_source(source) == name)
            {
                Some((_, binding)) if binding.enabled == enabled => Ok(()),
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
        // Held through the re-read (#1750): no other save of this core lands between this write
        // and the advance, so a file that was applied stays applied. The keyring and Discord
        // were asked before.
        let _writer = self.writer.clone().lock_owned().await;
        let before = target.key();
        let quoted = expected.clone();
        let revision = Self::blocking(move || {
            let now = editor.target(&root).map_err(Failure::from)?;
            if now.key() != before {
                return Err(Failure::from(EditorError::Stale));
            }
            store
                .save_edited(
                    &quoted,
                    Some(&proof),
                    |text, _| discord_binding_text(text, &change).map_err(SaveError::from),
                    verify,
                )
                .map_err(Failure::from)
        })
        .await??;
        // A Discord binding is not part of what the reload composes (as a features save).
        self.reread_applying(Some((expected, revision.clone())))
            .await?;
        Ok(Done {
            revision: Some(revision),
            message: None,
        })
    }
}
