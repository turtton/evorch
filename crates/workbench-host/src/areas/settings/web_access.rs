//! The running core's Web access (`[web]`) as the Features screen follows it.
//!
//! The settings area never owns the listener: the core does, and lets the area read what it
//! serves and ask it to follow a saved `[web]` at once. The area only decides *what* to ask
//! (see `feature_options`): it hands over the `[web]` it verified when it saved, and only when
//! the file still holds that after the save.
use super::*;
use std::{future::Future, pin::Pin};

/// What the core serves and what it could not.
#[derive(Debug, Clone, PartialEq)]
pub struct WebRunning {
    /// The `[web]` the core follows now. `enabled` tells whether it serves.
    pub applied: config::types::WebConfig,
    /// The loopback port the core listens on, if it listens.
    pub listening_port: Option<u16>,
    /// The `[web]` the core tried to follow last, and why it could not. At most one.
    pub failure: Option<(config::types::WebConfig, String)>,
    /// The core was started with `--web`, which wins over `[web].enabled` at all times.
    pub forced: bool,
}

/// Why a `[web]` could not be followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebApplyError {
    pub reason: String,
    /// The port the core still listens on, if it does.
    pub listening_port: Option<u16>,
}

/// The core side of the Web access card.
pub trait WebAccessRuntime: Send + Sync {
    fn running(&self) -> WebRunning;

    /// # Errors
    /// The first host name that is not one the core would serve; nothing is written for it.
    fn check_hosts(&self, hosts: &[String]) -> Result<(), String>;

    /// Follow `target` (the `[web]` the save verified): bind the new port before the old one is
    /// let go, or stop listening. `Ok` only once that is done.
    fn apply(
        &self,
        target: config::types::WebConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(), WebApplyError>> + Send>>;
}

impl SettingsArea {
    /// Where the running core's Web access comes from. Set once, by the core; without it a save
    /// of the Web access only writes the file and the section waits for a core restart.
    pub fn set_web_access(&self, runtime: Arc<dyn WebAccessRuntime>) {
        if let Some(inner) = &self.inner {
            let _ = inner.web_access.set(runtime);
        }
    }

    /// Runs `hook` after a Features save wrote the file and before it reads it back, for a test
    /// that changes the file in between.
    #[cfg(feature = "test-support")]
    pub fn after_feature_write(&self, hook: Box<dyn Fn() + Send + Sync>) {
        if let Some(inner) = &self.inner {
            *inner
                .after_feature_write
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(hook);
        }
    }
}

impl crate::CommandHost {
    /// See [`SettingsArea::set_web_access`].
    pub fn set_web_access(&self, runtime: Arc<dyn WebAccessRuntime>) {
        self.areas.settings.set_web_access(runtime);
    }
}
