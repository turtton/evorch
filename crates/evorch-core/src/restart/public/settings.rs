//! The local restart settings and the one revision that every reader of them advances: the
//! planned-restart targets and the Update targets read the same file, so a change either of them
//! sees is a change for both.
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};
use workbench_protocol::wire::Revision;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SettingsError {
    Invalid,
    Exhausted,
}

struct Snapshot {
    settings: Option<config::RestartConfig>,
    revision: Revision,
}

pub struct RestartSettings {
    directory: PathBuf,
    snapshot: Mutex<Snapshot>,
}

impl RestartSettings {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            snapshot: Mutex::new(Snapshot {
                settings: None,
                revision: Revision(0),
            }),
        }
    }

    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }

    pub(crate) fn reload(&self) -> Result<(config::RestartConfig, Revision), SettingsError> {
        let settings = config::Config::load_restart_settings(&self.directory)
            .map_err(|_| SettingsError::Invalid)?;
        let mut snapshot = self.snapshot.lock().unwrap();
        if snapshot.settings.as_ref() != Some(&settings) {
            snapshot.revision = Revision(
                snapshot
                    .revision
                    .get()
                    .checked_add(1)
                    .ok_or(SettingsError::Exhausted)?,
            );
            snapshot.settings = Some(settings.clone());
        }
        Ok((settings, snapshot.revision))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn with_last<T>(
        &self,
        f: impl FnOnce(Option<&config::RestartConfig>, Revision) -> T,
    ) -> T {
        let snapshot = self.snapshot.lock().unwrap();
        f(snapshot.settings.as_ref(), snapshot.revision)
    }
}
