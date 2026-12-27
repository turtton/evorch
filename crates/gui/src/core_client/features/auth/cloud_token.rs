//! The Fly.io token of cloud lanes (ADR 0056 §8/§11): what the Features card shows and sends.
//!
//! The core is the only holder of the token. The text typed here leaves in one command and is
//! never sent again, not even when its reply is lost.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use workbench_protocol::{
    commands::{Command, CommandResult},
    errors::ErrorCode,
    events::UiEvent,
    ids::OperationId,
    namespaces::auth::{
        AuthCommand, AuthEvent, AuthOperationKind, AuthOperationView, AuthQuery, AuthReply,
        AuthResult, CloudProvider, CloudTokenState, RefreshCloudCredential, RemoveCloudToken,
        SecretValue, StoreCloudToken,
    },
    operation::OperationState,
    queries::{Query, QueryReply},
};

use super::{AuthFeature, new_operation};
use crate::core_client::features::{FeatureContext, FeatureError, FeatureReply};

/// The id of the card's token field, so that what the field keeps of it can be dropped.
pub(in crate::core_client::features) fn field_id() -> egui::Id {
    egui::Id::unique("cloud-token-field")
}

/// What a request of the card is for.
#[derive(Debug, Clone)]
pub(super) enum Pending {
    Query,
    Command(OperationId),
    Operation(OperationId),
}

/// What the card asks for.
pub(in crate::core_client::features) enum CloudAction {
    Store(SecretValue),
    Remove,
    Check,
}

impl fmt::Debug for CloudAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Store(_) => "Store(<redacted>)",
            Self::Remove => "Remove",
            Self::Check => "Check",
        })
    }
}

/// What the last operation or read came to.
pub(in crate::core_client::features) struct Note {
    pub(in crate::core_client::features) ok: bool,
    pub(in crate::core_client::features) text: String,
}

struct SentOp {
    kind: AuthOperationKind,
    state: OperationState,
    /// The core no longer knows the operation: how it ended is not known.
    lost: bool,
    /// The tag of its command while a reply or a receipt may still come for it.
    command_tag: Option<u64>,
}

fn failure_of(kind: AuthOperationKind) -> &'static str {
    match kind {
        AuthOperationKind::StoreCloudToken => "The token was not stored",
        AuthOperationKind::RemoveCloudToken => "The token was not removed",
        _ => "The token was not checked",
    }
}

fn success_of(kind: AuthOperationKind) -> &'static str {
    match kind {
        AuthOperationKind::StoreCloudToken => "The token is stored. It is not shown again.",
        AuthOperationKind::RemoveCloudToken => "The token was removed.",
        _ => "",
    }
}

fn failed(kind: AuthOperationKind, reason: &str) -> Note {
    Note {
        ok: false,
        text: format!("{}: {reason}.", failure_of(kind)),
    }
}

pub(in crate::core_client::features) struct CloudToken {
    /// As the last query of this snapshot said.
    state: Option<CloudTokenState>,
    stale: bool,
    state_in_flight: bool,
    /// Whether this connection already asked the core to look, which can make the keyring
    /// prompt. Kept across a resync and across closing the card.
    auto_refreshed: bool,
    /// What is being typed.
    pub(in crate::core_client::features) token: String,
    pub(in crate::core_client::features) confirm_remove: bool,
    ops: BTreeMap<OperationId, SentOp>,
    to_check: BTreeSet<OperationId>,
    note: Option<Note>,
    /// Why the state could not be read.
    unread: Option<Note>,
    /// The field kept the typed text in its undo history: dropped on the next drawn pass, so
    /// that an undo cannot bring it back.
    pub(in crate::core_client::features) scrub_pending: bool,
}

impl Default for CloudToken {
    fn default() -> Self {
        Self {
            state: None,
            stale: true,
            state_in_flight: false,
            auto_refreshed: false,
            token: String::new(),
            confirm_remove: false,
            ops: BTreeMap::new(),
            to_check: BTreeSet::new(),
            note: None,
            unread: None,
            scrub_pending: false,
        }
    }
}

impl CloudToken {
    pub(in crate::core_client::features) fn state(&self) -> Option<CloudTokenState> {
        self.state
    }

    pub(in crate::core_client::features) fn notes(&self) -> impl Iterator<Item = &Note> {
        self.note.iter().chain(&self.unread)
    }

    pub(in crate::core_client::features) fn busy(&self) -> bool {
        self.ops.values().any(|op| !op.state.is_final() && !op.lost)
    }

    /// Everything typed goes, now from the string and on the next drawn pass from the field.
    fn forget_typed(&mut self) {
        self.token.clear();
        self.confirm_remove = false;
        self.scrub_pending = true;
    }

    /// Drops what the token field keeps. Runs before the field is drawn, open or not.
    pub(in crate::core_client::features) fn scrub(&mut self, ctx: &egui::Context) {
        if std::mem::take(&mut self.scrub_pending) {
            egui::text_edit::TextEditState::default().store(ctx, field_id());
        }
    }

    pub(in crate::core_client::features) fn closed(&mut self) {
        self.stale = true;
        self.note = None;
        self.unread = None;
        self.forget_typed();
    }

    pub(super) fn disconnected(&mut self) {
        self.auto_refreshed = false;
        self.forget_typed();
    }

    /// A new snapshot, after a reconnect or on the same connection.
    pub(super) fn reset(&mut self) {
        self.state = None;
        self.state_in_flight = false;
        self.stale = true;
        self.note = None;
        self.unread = None;
        self.ops.retain(|_, op| !op.state.is_final());
        self.to_check.extend(
            self.ops
                .iter()
                .filter(|(_, op)| !op.lost)
                .map(|(id, _)| id.clone()),
        );
        self.forget_typed();
    }

    /// Takes what `view` says of an operation of this card. Returns the tag of its command when
    /// nothing more is waited for under it.
    fn apply(&mut self, view: &AuthOperationView) -> Option<u64> {
        let id = &view.operation.operation_id;
        let op = self.ops.get_mut(id)?;
        let state = view.operation.state;
        // An end is final, and an older view arriving late does not bring back an operation.
        if op.state.is_final() || !state.is_final() {
            return None;
        }
        op.state = state;
        op.lost = false;
        let tag = op.command_tag.take();
        let kind = op.kind;
        self.to_check.remove(id);
        self.stale = true;
        if state == OperationState::Ready {
            let text = success_of(kind);
            if !text.is_empty() {
                self.note = Some(Note {
                    ok: true,
                    text: text.to_owned(),
                });
            }
        } else {
            let reason = view.message.as_deref().unwrap_or("the core refused it");
            self.note = Some(failed(kind, reason));
        }
        tag
    }

    /// The core does not know the operation. Its command's tag is kept: a receipt may still say
    /// how it ended.
    fn lost(&mut self, id: &OperationId) {
        self.to_check.remove(id);
        let Some(op) = self.ops.get_mut(id).filter(|op| !op.state.is_final()) else {
            return;
        };
        op.lost = true;
        self.note = Some(failed(
            op.kind,
            "the result is not known (the core may have restarted); the form shows what is saved now",
        ));
        self.stale = true;
    }

    /// The command was refused, at once or by a late receipt.
    fn refused(&mut self, id: &OperationId, error: &FeatureError) {
        self.to_check.remove(id);
        let Some(op) = self.ops.get_mut(id).filter(|op| !op.state.is_final()) else {
            return;
        };
        op.state = OperationState::Failed {
            code: error.code.unwrap_or(ErrorCode::InvalidRequest),
        };
        op.lost = false;
        op.command_tag = None;
        self.note = Some(failed(op.kind, &error.message));
        self.stale = true;
    }

    /// Returns the tag to release, if the event ended an operation of this card.
    pub(super) fn event(&mut self, event: &UiEvent) -> Option<u64> {
        match event {
            UiEvent::Auth(AuthEvent::CloudCredentialChanged { .. }) => {
                self.stale = true;
                None
            }
            UiEvent::Auth(AuthEvent::AuthOperationCompleted { operation }) => self.apply(operation),
            _ => None,
        }
    }
}

/// What a reply did to the card's tags.
pub(super) enum Tags {
    Unchanged,
    /// The command's outcome is not known: keep its tag for the receipt.
    Keep(Pending),
    /// The operation ended: the tag of its command is waited for no more.
    Release(u64),
}

impl CloudToken {
    pub(super) fn reply(&mut self, pending: Pending, reply: FeatureReply) -> Tags {
        match (pending, reply) {
            (Pending::Query, FeatureReply::Query(result)) => {
                self.state_in_flight = false;
                match result {
                    Ok(QueryReply::Auth(AuthReply::CloudCredential(credential))) => {
                        self.state = Some(credential.state);
                        self.unread = None;
                    }
                    Ok(_) => {}
                    // Not asked again by itself: a refusal would repeat on every pass.
                    Err(error) => {
                        self.unread = Some(failed(
                            AuthOperationKind::RefreshCloudCredential,
                            &error.message,
                        ));
                    }
                }
            }
            (Pending::Operation(id), FeatureReply::Query(result)) => match result {
                Ok(QueryReply::Auth(AuthReply::Operation(view))) => {
                    if let Some(tag) = self.apply(&view) {
                        return Tags::Release(tag);
                    }
                }
                Ok(_) => {}
                Err(error) if error.code == Some(ErrorCode::NotFound) => self.lost(&id),
                Err(error) => {
                    self.unread = Some(failed(
                        AuthOperationKind::RefreshCloudCredential,
                        &error.message,
                    ))
                }
            },
            (Pending::Command(id), FeatureReply::Command(result)) => match result {
                Ok(reply) => {
                    if let Some(CommandResult::Auth(AuthResult::Operation(view))) =
                        reply.result.map(|boxed| *boxed)
                    {
                        self.apply(&view);
                    }
                }
                Err(error) if error.outcome_unknown => {
                    if self.ops.get(&id).is_some_and(|op| !op.state.is_final()) {
                        self.to_check.insert(id.clone());
                        return Tags::Keep(Pending::Command(id));
                    }
                }
                Err(error) => self.refused(&id, &error),
            },
            _ => {}
        }
        Tags::Unchanged
    }
}

impl AuthFeature {
    fn send_cloud(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        kind: AuthOperationKind,
        command: AuthCommand,
        id: OperationId,
    ) {
        let tag = self.tag(super::Pending::Cloud(Pending::Command(id.clone())));
        self.cloud.ops.insert(
            id,
            SentOp {
                kind,
                state: OperationState::Pending,
                lost: false,
                command_tag: Some(tag),
            },
        );
        ctx.command(tag, Command::Auth(command));
    }

    fn refresh_cloud(&mut self, ctx: &mut FeatureContext<'_>) {
        let id = new_operation();
        let command = AuthCommand::RefreshCloudCredential(RefreshCloudCredential {
            operation_id: id.clone(),
            provider: CloudProvider::Fly,
        });
        self.send_cloud(ctx, AuthOperationKind::RefreshCloudCredential, command, id);
    }

    /// Sends what the person asked for on the card.
    pub(in crate::core_client::features) fn cloud_action(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        action: CloudAction,
    ) {
        if self.cloud.busy() {
            return;
        }
        self.cloud.note = None;
        match action {
            CloudAction::Store(value) => {
                let id = new_operation();
                let command = AuthCommand::StoreCloudToken(StoreCloudToken {
                    operation_id: id.clone(),
                    provider: CloudProvider::Fly,
                    value,
                });
                self.send_cloud(ctx, AuthOperationKind::StoreCloudToken, command, id);
            }
            CloudAction::Remove => {
                self.cloud.confirm_remove = false;
                let id = new_operation();
                let command = AuthCommand::RemoveCloudToken(RemoveCloudToken {
                    operation_id: id.clone(),
                    provider: CloudProvider::Fly,
                });
                self.send_cloud(ctx, AuthOperationKind::RemoveCloudToken, command, id);
            }
            CloudAction::Check => self.refresh_cloud(ctx),
        }
    }

    /// `shown`: the Features modal is open. The state is read for it, and the core is asked to
    /// look once per connection; operations whose end was not seen are looked up whatever is
    /// shown.
    pub(in crate::core_client::features) fn cloud_maintain(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        shown: bool,
    ) {
        if shown && self.cloud.stale && !self.cloud.state_in_flight {
            self.cloud.stale = false;
            self.cloud.state_in_flight = true;
            let tag = self.tag(super::Pending::Cloud(Pending::Query));
            ctx.query(
                tag,
                Query::Auth(AuthQuery::GetCloudCredential {
                    provider: CloudProvider::Fly,
                }),
            );
        }
        if shown
            && !self.cloud.auto_refreshed
            && self.cloud.state == Some(CloudTokenState::Unchecked)
        {
            self.cloud.auto_refreshed = true;
            self.refresh_cloud(ctx);
        }
        for operation_id in std::mem::take(&mut self.cloud.to_check) {
            let tag = self.tag(super::Pending::Cloud(Pending::Operation(
                operation_id.clone(),
            )));
            ctx.query(
                tag,
                Query::Auth(AuthQuery::GetAuthOperation { operation_id }),
            );
        }
    }

    pub(in crate::core_client::features) fn cloud_disconnected(&mut self) {
        self.cloud.disconnected();
    }
}
