//! "Update and restart", core side: build one GUI output for a verified local desktop and
//! describe it. Nothing here stops, starts or replaces anything.
//!
//! The one slot of this core is `Idle`, `Building` or `Prepared`. A build belongs to the
//! service, not to the request that asked for it: dropping the request cancels the build,
//! but the slot stays `Busy` until the resolver child has been killed and reaped.
//! A prepared output belongs to its connection and frees itself with it.
use super::{local::UpdatePlan, resolver};
use crate::backend::error;
use core_launcher::{
    handoff::HandoffTarget,
    update_paths::{self, Entry},
};
use sandbox::SpawnLedger;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
#[cfg(target_os = "linux")]
use std::{
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
};
use tokio::sync::{Notify, oneshot, watch};
use workbench_authority::{IngressContext, VerifiedConnection};
use workbench_protocol::{
    envelope::Surface,
    errors::{ErrorCode, ErrorDetails, WorkbenchError},
    handshake::LocalSurface,
    namespaces::lifecycle::{
        AdminId,
        update::{
            PrepareUpdate, PreparedPath, SchemaUpgrade, UpdatePrepared, UpdateReply, UpdateTarget,
            UpdateTargets,
        },
    },
    wire::InstanceEpoch,
};

use super::local::LocalTargets;

#[cfg(target_os = "linux")]
const LINKS: &str = "update/links";

type LedgerSource = Arc<dyn Fn() -> Option<SpawnLedger> + Send + Sync>;

struct Owner(VerifiedConnection);
impl Owner {
    fn is(&self, connection: &VerifiedConnection) -> bool {
        self.0.epoch() == connection.epoch()
    }
    fn alive(&self) -> bool {
        self.0.matches(self.0.epoch())
    }
}

enum Slot {
    Idle,
    /// The job cancels when the flag turns true and returns to `Idle` only after its
    /// resolver child is gone.
    Building {
        cancel: Arc<watch::Sender<bool>>,
    },
    Prepared {
        owner: Owner,
    },
}

struct Shared {
    closed: std::sync::atomic::AtomicBool,
    slot: Mutex<Slot>,
    changed: Notify,
    #[cfg(test)]
    reap_hold: Mutex<Option<Arc<Notify>>>,
}

enum Failure {
    Cancelled,
    Reason(&'static str),
}

pub struct UpdateService {
    targets: Arc<LocalTargets>,
    epoch: InstanceEpoch,
    ledger: LedgerSource,
    shared: Arc<Shared>,
}

/// Cancels the build of a request that is dropped before its answer was taken.
struct CancelOnDrop(Option<Arc<watch::Sender<bool>>>);
impl CancelOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            cancel.send_replace(true);
        }
    }
}

fn denied() -> WorkbenchError {
    error(
        ErrorCode::PermissionDenied,
        "update requires the local desktop client",
    )
}
fn conflict(reason: &str) -> WorkbenchError {
    error(ErrorCode::Conflict, reason)
}
fn busy() -> WorkbenchError {
    error(ErrorCode::Busy, "another update preparation owns this core")
}
fn unavailable() -> WorkbenchError {
    error(ErrorCode::Internal, "update targets are unavailable")
}

impl UpdateService {
    pub fn new(
        core: crate::restart::RestartCoordinator,
        epoch: InstanceEpoch,
        targets: Arc<LocalTargets>,
    ) -> Self {
        Self::with_ledger(
            epoch,
            targets,
            Arc::new(move || core.0.runtime.spawn_ledger()),
        )
    }
    pub(crate) fn with_ledger(
        epoch: InstanceEpoch,
        targets: Arc<LocalTargets>,
        ledger: LedgerSource,
    ) -> Self {
        Self {
            targets,
            epoch,
            ledger,
            shared: Arc::new(Shared {
                closed: Default::default(),
                slot: Mutex::new(Slot::Idle),
                changed: Notify::new(),
                #[cfg(test)]
                reap_hold: Mutex::new(None),
            }),
        }
    }

    /// Only a verified local connection that said "desktop" in its own hello. Both the
    /// provenance surface and the declared one are checked: an omitted declaration reads as
    /// desktop in the ingress, but never here.
    fn gate(&self, context: &IngressContext) -> Result<VerifiedConnection, WorkbenchError> {
        context.authorize().map_err(|_| denied())?;
        if !context.authority().is_verified_local()
            || context.provenance().surface != Surface::Desktop
            || context.declared_local_surface() != Some(LocalSurface::Desktop)
        {
            return Err(denied());
        }
        context.authority().connection().ok_or_else(denied)
    }

    pub async fn targets(&self, context: &IngressContext) -> Result<UpdateReply, WorkbenchError> {
        self.gate(context)?;
        let ids = self
            .targets
            .update_targets()
            .await
            .map_err(|_| unavailable())?;
        let targets = ids
            .into_iter()
            .map(|id| AdminId::new(id).map(|id| UpdateTarget { id }))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| unavailable())?;
        let reply = UpdateReply::Targets(UpdateTargets {
            core_epoch: self.epoch,
            targets,
        });
        reply.validate().map_err(|_| unavailable())?;
        Ok(reply)
    }

    pub async fn prepare(
        &self,
        context: &IngressContext,
        request: PrepareUpdate,
    ) -> Result<UpdatePrepared, WorkbenchError> {
        let connection = self.gate(context)?;
        if request.expected_core_epoch != self.epoch {
            return Err(
                error(ErrorCode::StaleEpoch, "core epoch changed").with_details(
                    ErrorDetails::Epoch {
                        expected: request.expected_core_epoch,
                        actual: self.epoch,
                    },
                ),
            );
        }
        let plan = self
            .targets
            .update_target(request.target_id.as_str())
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(|| error(ErrorCode::NotFound, "update target is not configured"))?;
        let ledger = (self.ledger)().ok_or_else(unavailable)?;
        let cancel = self.claim(&connection, &ledger)?;
        let mut guard = CancelOnDrop(Some(cancel.clone()));
        let (done, result) = oneshot::channel();
        let job = Job {
            targets: self.targets.clone(),
            epoch: self.epoch,
            target_id: request.target_id,
            plan,
            ledger,
            cancel: cancel.subscribe(),
        };
        let shared = self.shared.clone();
        let owner = Owner(connection);
        tokio::spawn(async move {
            let (outcome, link) = job.run().await;
            let outcome = match outcome {
                Ok(prepared) if !*job.cancel.borrow() => Ok(prepared),
                Ok(_) => Err(Failure::Cancelled),
                Err(failure) => Err(failure),
            };
            if outcome.is_err()
                && let Some(link) = link
            {
                remove_link(&link);
            }
            if outcome.is_err() {
                hold_for_test(&shared).await;
            }
            *shared.slot.lock().unwrap() = if outcome.is_ok() {
                Slot::Prepared { owner }
            } else {
                Slot::Idle
            };
            shared.changed.notify_waiters();
            let _ = done.send(outcome);
        });
        let expired = context.authority().expired();
        let outcome = tokio::select! {
            outcome = result => outcome.map_err(|_| unavailable())?,
            () = expired => return Err(denied()),
        };
        guard.disarm();
        outcome
            .map(|built| built.reply)
            .map_err(|failure| match failure {
                Failure::Cancelled => conflict("update preparation was cancelled"),
                Failure::Reason(reason) => conflict(reason),
            })
    }

    /// Takes the one slot. A prepared output of a connection that is gone is released here;
    /// a build is never taken over, even when its owner is gone, until it has been reaped.
    fn claim(
        &self,
        connection: &VerifiedConnection,
        ledger: &SpawnLedger,
    ) -> Result<Arc<watch::Sender<bool>>, WorkbenchError> {
        let mut slot = self.shared.slot.lock().unwrap();
        if self.shared.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(error(ErrorCode::Draining, "core is shutting down"));
        }
        match &*slot {
            Slot::Idle => {}
            Slot::Prepared { owner } if owner.is(connection) || !owner.alive() => {}
            _ => return Err(busy()),
        }
        if ledger.child_stats().unconfirmed != 0 {
            return Err(busy());
        }
        let cancel = Arc::new(watch::channel(false).0);
        *slot = Slot::Building {
            cancel: cancel.clone(),
        };
        Ok(cancel)
    }

    /// Closes admission and cancels a build in progress. The build still reaps its child before
    /// the slot frees; [`Self::shutdown`] waits for that.
    pub fn cancel(&self) {
        self.shared
            .closed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Slot::Building { cancel } = &*self.shared.slot.lock().unwrap() {
            cancel.send_replace(true);
        }
    }

    /// Cancels a build and returns once its resolver child has been reaped.
    pub async fn shutdown(&self) {
        self.cancel();
        loop {
            let changed = self.shared.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !matches!(&*self.shared.slot.lock().unwrap(), Slot::Building { .. }) {
                return;
            }
            changed.await;
        }
    }
}

// The job and then its requesting task retain both images through the
// Prepare result. The GUI must reacquire and compare both before stopping.
struct Built {
    reply: UpdatePrepared,
    _output: update_paths::Output,
}

struct Job {
    targets: Arc<LocalTargets>,
    epoch: InstanceEpoch,
    target_id: AdminId,
    plan: UpdatePlan,
    ledger: SpawnLedger,
    cancel: watch::Receiver<bool>,
}

impl Job {
    /// The out-link, once chosen, comes back with every outcome so a failed job can remove it.
    async fn run(&self) -> (Result<Built, Failure>, Option<PathBuf>) {
        let wants_link = self
            .plan
            .argv
            .iter()
            .any(|arg| arg == config::UPDATE_OUT_LINK_PLACEHOLDER);
        #[cfg(windows)]
        let link = if wants_link {
            return (
                Err(Failure::Reason(
                    "Windows updates require a durable output directory without {out_link}",
                )),
                None,
            );
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        let link = {
            let directory = self.targets.directory().to_owned();
            let links = match tokio::task::spawn_blocking(move || links_directory(&directory)).await
            {
                Ok(Ok(links)) => links,
                _ => {
                    return (
                        Err(Failure::Reason("update links directory is unusable")),
                        None,
                    );
                }
            };
            wants_link.then(|| {
                links.join(format!(
                    "{}-{}",
                    self.target_id.as_str(),
                    uuid::Uuid::new_v4().simple()
                ))
            })
        };
        let outcome = self.build(link.as_deref()).await;
        (outcome, link)
    }

    async fn build(&self, link: Option<&Path>) -> Result<Built, Failure> {
        let argv = self
            .plan
            .argv
            .iter()
            .map(|arg| match link {
                Some(link) if arg == config::UPDATE_OUT_LINK_PLACEHOLDER => {
                    link.to_str().map(str::to_owned)
                }
                _ => Some(arg.clone()),
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(Failure::Reason("update links directory is not valid UTF-8"))?;
        let output = resolver::resolve(
            &argv,
            self.plan.budget,
            self.ledger.clone(),
            self.cancel.clone(),
        )
        .await
        .map_err(|failure| match failure {
            resolver::ResolveError::Cancelled => Failure::Cancelled,
            other => Failure::Reason(other.reason()),
        })?;
        let (gui_suffix, core_suffix) =
            (self.plan.gui_suffix.clone(), self.plan.core_suffix.clone());
        let output = tokio::task::spawn_blocking(move || {
            update_paths::inspect_output(&output, &gui_suffix, &core_suffix)
        })
        .await
        .map_err(|_| Failure::Reason("update output could not be inspected"))?
        .map_err(|_| Failure::Reason("update output has no safe GUI and core executables"))?;
        if *self.cancel.borrow() {
            return Err(Failure::Cancelled);
        }
        let target = HandoffTarget::probe_update(
            &output,
            self.target_id.as_str(),
            self.targets.limits,
            resolver::cancelled(self.cancel.clone()),
        )
        .await;
        if *self.cancel.borrow() {
            return Err(Failure::Cancelled);
        }
        let target = target.map_err(|_| {
            Failure::Reason("the new core did not describe itself as a usable build")
        })?;
        let described = target.description();
        let running = self.targets.running_schema();
        if described.platform != self.targets.platform() {
            return Err(Failure::Reason(
                "the new core was built for another platform",
            ));
        }
        if !(described.schema.minimum..=described.schema.maximum).contains(&running) {
            return Err(Failure::Reason(
                "the new core cannot open this database: its schema range excludes the current schema",
            ));
        }
        let schema_upgrade = (described.schema.maximum > running).then_some(SchemaUpgrade {
            from: running,
            to: described.schema.maximum,
        });
        let checked = {
            let (root, gui, core) = (output.root.clone(), output.gui.clone(), output.core.clone());
            tokio::task::spawn_blocking(move || {
                update_paths::recheck(&root, &gui).and(update_paths::recheck(&root, &core))
            })
            .await
        };
        if !matches!(checked, Ok(Ok(()))) {
            return Err(Failure::Reason(
                "the update output changed while it was checked",
            ));
        }
        let link = link
            .filter(|link| {
                fs::symlink_metadata(link).is_ok_and(|metadata| metadata.file_type().is_symlink())
            })
            .and_then(|link| link.to_str())
            .map(str::to_owned);
        let text = |path: &Path| path.to_str().map(str::to_owned);
        let entry = |entry: &Entry| {
            Some(PreparedPath {
                path: text(&entry.path)?,
                identity: entry.identity,
            })
        };
        let prepared = (|| {
            Some(UpdatePrepared {
                target_id: self.target_id.clone(),
                core_epoch: self.epoch,
                root: text(&output.root)?,
                gui: entry(&output.gui)?,
                core: entry(&output.core)?,
                link,
                schema_upgrade,
                hold_secs: self.plan.hold_secs,
            })
        })()
        .ok_or(Failure::Reason("update output path is not valid UTF-8"))?;
        prepared
            .validate()
            .map_err(|_| Failure::Reason("the prepared update is not valid"))?;
        Ok(Built {
            reply: prepared,
            _output: output,
        })
    }
}

#[cfg(test)]
async fn hold_for_test(shared: &Shared) {
    let hold = shared.reap_hold.lock().unwrap().take();
    if let Some(hold) = hold {
        hold.notified().await;
    }
}
#[cfg(not(test))]
async fn hold_for_test(_: &Shared) {}

/// `<config>/update/links`, a private directory of this user.
#[cfg(target_os = "linux")]
fn links_directory(config_dir: &Path) -> io::Result<PathBuf> {
    let links = config_dir.join(LINKS);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&links)?;
    let metadata = fs::symlink_metadata(&links)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "update links directory is not private",
        ));
    }
    Ok(links)
}

/// Only a symlink this job named itself, directly in the links directory.
fn remove_link(link: &Path) {
    if fs::symlink_metadata(link).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        let _ = fs::remove_file(link);
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "update/tests.rs"]
mod tests;
