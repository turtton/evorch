//! The single place that publishes management.
//!
//! `MANAGEMENT_PUBLISHED` is the only product switch: there is no environment
//! variable or configuration key. Tests that assemble an in-process host use the
//! test-only `publish_for_test` of `AdminService` instead.
use crate::backend::HostBackend;
use workbench_host::admin::{AdminService, InstalledFacades};

/// `true` since the change that published management. Publication still needs
/// every leaf registered and a platform that runs the effects (`publish_with`):
/// Linux, or aarch64-darwin with the clean stop (ADR 0054 D4). Elsewhere
/// management stays refused and unadvertised. Reverting is this one
/// line plus `expected_published` and the hash in
/// `scripts/check-admin-publish-boundary.sh`.
const MANAGEMENT_PUBLISHED: bool = true;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publication {
    /// The switch is off: management stays refused and unadvertised.
    Off,
    /// The switch is on but a leaf is missing or the platform cannot run the
    /// effects: still refused and unadvertised.
    Blocked(InstalledFacades),
    Published,
}

pub(super) fn publish(admin: &AdminService, backend: &HostBackend) -> Publication {
    publish_with(
        MANAGEMENT_PUBLISHED,
        cfg!(any(
            target_os = "linux",
            all(target_os = "macos", target_arch = "aarch64")
        )),
        admin,
        backend,
    )
}

fn publish_with(
    published: bool,
    effects: bool,
    admin: &AdminService,
    backend: &HostBackend,
) -> Publication {
    if !published {
        return Publication::Off;
    }
    let installed = admin.installed_facades();
    if !effects || !installed.all() {
        return Publication::Blocked(installed);
    }
    admin.enable_management();
    backend.advertise_management();
    Publication::Published
}

#[cfg(test)]
mod tests;
