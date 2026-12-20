//! Save a Nix flake target through the existing settings API.
use super::*;
use crate::core_client::update::preset::{self, NixFlake};
use workbench_protocol::{
    errors::ErrorCode,
    ids::OperationId,
    namespaces::settings::{
        SaveDocument, SettingsCommand, SettingsOperationView, SettingsProblem, SettingsQuery,
        SettingsReply, SettingsResult,
    },
    operation::OperationState,
};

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
    let text =
        preset::add_new_target(&snapshot.document, input).map_err(|error| error.to_string())?;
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

pub(super) fn add_target(c: &mut Context<'_>, serial: u64, input: NixFlake) {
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
