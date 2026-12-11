//! What the connection actor does for the Update tab.
//!
//! Nothing here waits for a Prepare on the actor itself: a build runs on its own task, which
//! belongs to the connection it was asked on and is ended with it (the core then cancels the
//! build). Reserving the launch guard and handing the rest to [`Flow`] is the one place an
//! update becomes something that outlives the connection.
use super::{
    Counts, Prepared, Targets, UpdateAction, View, current_name,
    flow::{End, Flow, Real, Timing},
    preset::{self, NixFlake, Preset},
    record,
};
use crate::core_client::{Shared, connection};
use core_instance::LaunchGuard;
use core_launcher::{Launcher, update_paths};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::task::JoinHandle;
use workbench_client::{ClientError, WorkbenchClient};
use workbench_protocol::{
    commands::{Command, CommandResult},
    handshake::ActivityCounts,
    namespaces::lifecycle::{
        AdminId, LifecycleCommand, LifecycleQuery, LifecycleReply, LifecycleResult,
        update::{PrepareUpdate, UpdateCommand, UpdateQuery, UpdateReply},
    },
    queries::{Query, QueryReply},
};
use workbench_protocol::{
    errors::ErrorCode,
    ids::OperationId,
    namespaces::settings::{
        SaveDocument, SettingsCommand, SettingsOperationView, SettingsProblem, SettingsQuery,
        SettingsReply, SettingsResult,
    },
    operation::OperationState,
};

const CHANGED: &str = "The core changed. Build again.";
const WORK_CHANGED: &str = "What is running changed. Review it and confirm again.";

/// What belongs to one connection.
#[derive(Default)]
pub struct Session {
    pub serial: u64,
    build: Option<JoinHandle<()>>,
    save: Option<JoinHandle<()>>,
}

impl Session {
    /// The connection ended: a build in flight is dropped with it, and so is a prepared
    /// build (and its link) that nothing was done with.
    pub fn ended(&mut self, shared: &Arc<Mutex<Shared>>, ctx: &egui::Context, config_dir: &Path) {
        if let Some(build) = self.build.take() {
            build.abort();
        }
        if let Some(save) = self.save.take() {
            save.abort();
        }
        let mut link = None;
        connection::update(shared, ctx, |s| link = s.update.connection_ended());
        if let Some(link) = link {
            drop_link(config_dir, &link);
        }
    }
}

fn drop_link(config_dir: &Path, link: &Path) {
    if let Err(error) = record::remove_link(config_dir, link) {
        tracing::warn!(%error, "the prepared build's out-link could not be removed");
    }
}

fn server_text(error: &ClientError) -> String {
    match error {
        ClientError::Server(error) => error.message.clone(),
        other => other.to_string(),
    }
}

fn unexpected(field: &'static str) -> ClientError {
    ClientError::Invalid(
        workbench_protocol::validation::ValidationError::Inconsistent {
            field,
            reason: "unexpected reply",
        },
    )
}

async fn read_targets_from(client: &WorkbenchClient) -> Result<Targets, ClientError> {
    match client
        .query(Query::Lifecycle(LifecycleQuery::Update(
            UpdateQuery::Targets,
        )))
        .await?
    {
        QueryReply::Lifecycle(LifecycleReply::Update(UpdateReply::Targets(t))) => Ok(Targets {
            epoch: t.core_epoch,
            ids: t
                .targets
                .into_iter()
                .map(|t| t.id.as_str().to_owned())
                .collect(),
        }),
        _ => Err(unexpected("update targets")),
    }
}

/// What the confirmation shows of the core's activity: runs as runs, and the shell jobs beside them
/// (a job is a count of its own: the run that owns it is already one of the `turns`, or is not
/// working at all).
pub(super) fn counts_of(running: &ActivityCounts) -> Counts {
    Counts {
        working: running.turns,
        shell_jobs: running.shell_jobs,
        waiting: running.waiting_lanes,
        // This window's own connection is not "another client".
        others: running.clients.saturating_sub(1),
    }
}

async fn read_counts(client: &WorkbenchClient) -> Result<Counts, ClientError> {
    match client
        .query(Query::Lifecycle(LifecycleQuery::GetCoreStatus))
        .await?
    {
        QueryReply::Lifecycle(LifecycleReply::CoreStatus(status)) => Ok(counts_of(&status.running)),
        _ => Err(unexpected("core status")),
    }
}

/// Where the actor keeps the update it started, across the session loop.
pub type FlowHandle = JoinHandle<End>;

pub struct Context<'a> {
    pub client: &'a WorkbenchClient,
    pub shared: &'a Arc<Mutex<Shared>>,
    pub ctx: &'a egui::Context,
    pub launcher: &'a Arc<Launcher>,
    pub session: &'a mut Session,
    pub flow: &'a mut Option<FlowHandle>,
}

pub async fn handle(action: UpdateAction, mut c: Context<'_>) {
    match action {
        UpdateAction::Targets => read_targets(&c).await,
        UpdateAction::AddTarget { serial, input } => add_target(&mut c, serial, input),
        UpdateAction::Build { target, serial } => build(&mut c, target, serial),
        UpdateAction::Discard => discard(&c),
        UpdateAction::Confirm { serial } => confirm(&c, serial).await,
        UpdateAction::Start {
            projection,
            serial,
            counts,
        } => start(c, projection, serial, counts).await,
    }
}

fn config_dir(c: &Context<'_>) -> std::path::PathBuf {
    c.launcher.config().config_dir().to_path_buf()
}

async fn read_targets(c: &Context<'_>) {
    let serial = c.session.serial;
    let result = read_targets_from(c.client).await;
    connection::update(c.shared, c.ctx, |s| {
        if s.update.serial != serial {
            return;
        }
        match result {
            Ok(found) => install_targets(&mut s.update, found),
            Err(ClientError::Server(_)) => s.update.unavailable = true,
            Err(_) => {}
        }
    });
}

/// What the Update tab shows once the core named its targets.
fn install_targets(update: &mut super::UpdateState, found: Targets) {
    update.unavailable = false;
    if update
        .selected
        .as_ref()
        .is_none_or(|id| !found.ids.contains(id))
    {
        update.selected = found.ids.first().cloned();
    }
    if !found.ids.is_empty() {
        update.add_form = None;
    }
    update.targets = Some(found);
}

const SAVE_STALE: &str = "Settings changed elsewhere. Nothing was saved. Try again.";
const SAVE_DENIED: &str = "The core did not allow this save. Nothing was saved.";
const SAVE_FAILED: &str = "The target could not be saved. Nothing was saved.";
const SAVE_TOO_LARGE: &str = "The config file is too large to change here. Nothing was saved. Add the target to the file by hand.";
const SAVE_UNREADABLE: &str = "The config file cannot be read. Nothing was saved.";
const SAVE_UNKNOWN: &str =
    "The save is not confirmed. Open this tab again to see whether the target was added.";

/// A save the core still has under way is asked about this often, and this many times. It is
/// a bound on the wait, not what decides the outcome: a save that ends is read as it ends.
const SAVE_ASKS: u32 = 40;
#[cfg(not(test))]
const SAVE_ASK_EVERY: std::time::Duration = std::time::Duration::from_millis(250);
#[cfg(test)]
const SAVE_ASK_EVERY: std::time::Duration = std::time::Duration::from_millis(1);

fn failure_text(code: ErrorCode) -> String {
    match code {
        ErrorCode::StaleRevision => SAVE_STALE,
        ErrorCode::PermissionDenied => SAVE_DENIED,
        _ => SAVE_FAILED,
    }
    .to_owned()
}

/// How a settings operation ended, `None` while it is still under way.
fn save_outcome(view: &SettingsOperationView) -> Option<Result<(), String>> {
    match view.operation.state {
        OperationState::Pending => None,
        OperationState::Ready => Some(Ok(())),
        OperationState::Failed { code } => Some(Err(failure_text(code))),
        _ => Some(Err(SAVE_FAILED.to_owned())),
    }
}

/// Add the preset's target to the config file through the core's own document save: the
/// text is the file as the core last read it with the table added, and the save quotes the
/// revision of that file, so a change made elsewhere in between is refused, not overwritten.
async fn save_target(client: &WorkbenchClient, input: &NixFlake) -> Result<(), String> {
    let snapshot = match client
        .query(Query::Settings(SettingsQuery::GetSettingsSnapshot {}))
        .await
    {
        Ok(QueryReply::Settings(SettingsReply::Settings(snapshot))) => snapshot,
        Ok(_) => return Err(SAVE_FAILED.to_owned()),
        Err(error) => return Err(save_error(&error)),
    };
    // The core leaves the text of such a file out and still names the file's revision: the
    // table added to that empty text would replace the whole file.
    match snapshot.problem {
        Some(SettingsProblem::DocumentTooLarge) => return Err(SAVE_TOO_LARGE.to_owned()),
        Some(SettingsProblem::Unreadable) => return Err(SAVE_UNREADABLE.to_owned()),
        Some(SettingsProblem::InvalidConfig) | None => {}
    }
    let taken = preset::target_ids(&snapshot.document).map_err(|error| error.to_string())?;
    let id = preset::free_id(Preset::NixFlake, &taken);
    let text =
        preset::add_target(&snapshot.document, &id, input).map_err(|error| error.to_string())?;
    let operation_id = OperationId::new(format!("gui-update-target-{}", uuid::Uuid::new_v4()))
        .expect("a uuid is an operation id");
    let command = Command::Settings(SettingsCommand::SaveDocument(SaveDocument {
        operation_id: operation_id.clone(),
        expected_revision: snapshot.revision.clone(),
        text,
    }));
    let reply = client
        .command(command)
        .await
        .map_err(|error| save_error(&error))?;
    let Some(CommandResult::Settings(SettingsResult::Operation(view))) = reply.result.map(|r| *r)
    else {
        return Err(SAVE_FAILED.to_owned());
    };
    if let Some(outcome) = save_outcome(&view) {
        return outcome;
    }
    for _ in 0..SAVE_ASKS {
        tokio::time::sleep(SAVE_ASK_EVERY).await;
        let asked = client
            .query(Query::Settings(SettingsQuery::GetSettingsOperation {
                operation_id: operation_id.clone(),
            }))
            .await;
        if let Ok(QueryReply::Settings(SettingsReply::Operation(view))) = asked
            && let Some(outcome) = save_outcome(&view)
        {
            return outcome;
        }
    }
    Err(SAVE_UNKNOWN.to_owned())
}

/// What a failed request says of the save. A transport that ended says nothing of whether the
/// core applied the save.
fn save_error(error: &ClientError) -> String {
    match error {
        ClientError::Server(error) => failure_text(error.code),
        ClientError::Transport(_) => SAVE_UNKNOWN.to_owned(),
        _ => SAVE_FAILED.to_owned(),
    }
}

fn add_target(c: &mut Context<'_>, serial: u64, input: NixFlake) {
    if serial != c.session.serial {
        return;
    }
    let (shared, ctx, client) = (c.shared.clone(), c.ctx.clone(), c.client.clone());
    let session = c.session.serial;
    let task = tokio::spawn(async move {
        let outcome = save_target(&client, &input).await;
        let found = if outcome.is_ok() {
            read_targets_from(&client).await.ok()
        } else {
            None
        };
        connection::update(&shared, &ctx, |s| {
            if s.update.serial != session {
                return;
            }
            s.update.add_saving = false;
            match (outcome, found) {
                (Ok(()), Some(found)) => {
                    s.update.add_form = None;
                    install_targets(&mut s.update, found);
                }
                (Ok(()), None) => {
                    s.update.add_form = None;
                    s.update.targets_asked = None;
                }
                (Err(message), _) => {
                    if let Some(form) = &mut s.update.add_form {
                        form.failed(message);
                    }
                }
            }
        });
    });
    if let Some(old) = c.session.save.replace(task) {
        old.abort();
    }
}

fn build(c: &mut Context<'_>, target: String, serial: u64) {
    if serial != c.session.serial {
        return;
    }
    let (shared, ctx, client) = (c.shared.clone(), c.ctx.clone(), c.client.clone());
    let session = c.session.serial;
    let dir = config_dir(c);
    let epoch = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .update
        .targets
        .as_ref()
        .map(|t| t.epoch);
    let (Some(epoch), Ok(target_id)) = (epoch, AdminId::new(target)) else {
        connection::update(c.shared, c.ctx, |s| {
            s.update.error = Some("Build failed: the target is not known.".into());
        });
        return;
    };
    connection::update(c.shared, c.ctx, |s| {
        s.update.error = None;
        s.update.view = View::Building {
            since: Some(Instant::now()),
        };
    });
    let task = tokio::spawn(async move {
        let operation_id = AdminId::new(format!("gui-update-prepare-{}", uuid::Uuid::new_v4()))
            .expect("a uuid is an admin id");
        let command = Command::Lifecycle(LifecycleCommand::Update(UpdateCommand::Prepare(
            PrepareUpdate {
                target_id,
                expected_core_epoch: epoch,
                operation_id,
            },
        )));
        let outcome = match client.command(command).await {
            Ok(reply) => match reply.result.map(|r| *r) {
                Some(CommandResult::Lifecycle(LifecycleResult::UpdatePrepared(prepared))) => {
                    Ok(Prepared::from_reply(prepared, current_name()))
                }
                _ => Err("Build failed: the core did not answer with a build.".to_owned()),
            },
            Err(error) => Err(format!("Build failed: {}", server_text(&error))),
        };
        let mut dropped = None;
        connection::update(&shared, &ctx, |s| {
            let current =
                s.update.serial == session && matches!(s.update.view, View::Building { .. });
            match outcome {
                Ok(prepared) if current => s.update.view = View::Prepared(Box::new(prepared)),
                Ok(prepared) => dropped = prepared.link,
                Err(message) if current => {
                    s.update.view = View::Idle;
                    s.update.error = Some(message);
                    s.update.targets_asked = None;
                }
                Err(_) => {}
            }
        });
        if let Some(link) = dropped {
            drop_link(&dir, &link);
        }
    });
    if let Some(old) = c.session.build.replace(task) {
        old.abort();
    }
}

/// Take the prepared build out of a view that holds one.
fn prepared_of(view: &mut View) -> Option<Box<Prepared>> {
    match std::mem::take(view) {
        View::Prepared(prepared) | View::Confirming { prepared, .. } => Some(prepared),
        other => {
            *view = other;
            None
        }
    }
}

fn discard(c: &Context<'_>) {
    let mut link = None;
    connection::update(c.shared, c.ctx, |s| {
        link = prepared_of(&mut s.update.view).and_then(|p| p.link);
    });
    if let Some(link) = link {
        drop_link(&config_dir(c), &link);
    }
}

/// What the person confirmed no longer holds: back to the prepared build with `why`.
fn withdraw(c: &Context<'_>, prepared: Box<Prepared>, why: &str) {
    connection::update(c.shared, c.ctx, |s| {
        s.update.view = View::Prepared(prepared);
        s.update.error = Some(why.to_owned());
    });
}

/// The core is not the one the build was made for: the build is dropped.
fn stale(c: &Context<'_>, prepared: &Prepared, why: &str) {
    connection::update(c.shared, c.ctx, |s| {
        s.update.view = View::Idle;
        s.update.error = Some(why.to_owned());
        s.update.targets_asked = None;
    });
    if let Some(link) = &prepared.link {
        drop_link(&config_dir(c), link);
    }
}

async fn confirm(c: &Context<'_>, serial: u64) {
    if serial != c.session.serial {
        return;
    }
    let (targets, counts) = (
        read_targets_from(c.client).await,
        read_counts(c.client).await,
    );
    let mut taken = None;
    connection::update(c.shared, c.ctx, |s| {
        if let View::Confirming {
            prepared,
            counts: None,
        } = &s.update.view
        {
            taken = Some(prepared.clone());
        }
    });
    let Some(prepared) = taken else { return };
    match (targets, counts) {
        (Ok(t), Ok(counts)) if t.epoch == prepared.epoch => {
            connection::update(c.shared, c.ctx, |s| {
                if let View::Confirming { counts: slot, .. } = &mut s.update.view {
                    *slot = Some(counts);
                }
            });
        }
        (Ok(_), Ok(_)) => stale(c, &prepared, CHANGED),
        (Err(error), _) | (_, Err(error)) => withdraw(c, prepared, &server_text(&error)),
    }
}

async fn start(c: Context<'_>, projection: u64, serial: u64, confirmed: Counts) {
    if serial != c.session.serial || c.flow.as_ref().is_some_and(|flow| !flow.is_finished()) {
        return;
    }
    let mut taken = None;
    connection::update(c.shared, c.ctx, |s| {
        if let View::Confirming {
            prepared,
            counts: Some(_),
        } = &s.update.view
        {
            taken = Some(prepared.clone());
        }
    });
    let Some(prepared) = taken else { return };
    let (targets, counts) = (
        read_targets_from(c.client).await,
        read_counts(c.client).await,
    );
    match (targets, counts) {
        (Ok(t), Ok(now)) if t.epoch == prepared.epoch => {
            if now != confirmed {
                return withdraw(&c, prepared, WORK_CHANGED);
            }
        }
        (Ok(_), Ok(_)) => return stale(&c, &prepared, CHANGED),
        (Err(error), _) | (_, Err(error)) => {
            return withdraw(&c, prepared, &server_text(&error));
        }
    }
    let allowed = {
        let s = c
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        s.projection == projection && !s.syncing() && !s.clean_stop.stop_started()
    };
    if !allowed {
        return withdraw(&c, prepared, "A stop was already sent on this connection.");
    }
    for entry in [&prepared.gui, &prepared.core] {
        if let Err(error) = update_paths::recheck(&prepared.root, entry) {
            return stale(
                &c,
                &prepared,
                &format!("The new build changed: {error}. Build again."),
            );
        }
    }
    let guard = match LaunchGuard::acquire(c.launcher.config()) {
        Ok(guard) => Arc::new(guard),
        Err(error) => {
            tracing::info!(%error, "the launch guard could not be reserved for an update");
            return withdraw(
                &c,
                prepared,
                "Another window or client is holding the core start. Try again later.",
            );
        }
    };
    let slot = c
        .shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .update
        .slot
        .clone();
    if slot.hold_guard(guard.clone()).is_err() {
        return;
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    connection::update(c.shared, c.ctx, |s| {
        s.update.choices = Some(tx);
        s.update.error = None;
        s.update.view = View::Flow(Box::default());
    });
    let run = Flow::new(
        Arc::new(Real(c.launcher.clone())),
        c.shared.clone(),
        c.ctx.clone(),
        c.client.clone(),
        *prepared,
        config_dir(&c),
        slot.clone(),
        guard,
        rx,
        Timing::default(),
    );
    let handle = tokio::spawn(run.run());
    slot.set_task(handle.abort_handle());
    *c.flow = Some(handle);
}
