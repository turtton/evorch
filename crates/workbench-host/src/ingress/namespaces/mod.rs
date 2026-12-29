//! Host adapters, one per protocol namespace.
//!
//! [`CommandHost::dispatch_command`] and [`CommandHost::dispatch_query`] only
//! pick the namespace; each adapter translates its namespace's operations and
//! runs them through the shared machinery in `ingress` (ownership check,
//! submission ledger, [`crate::commands::CommandService`]). A later PR that adds
//! operations to a namespace edits that namespace's protocol module, its
//! adapter here and (for the `workspace`, `mcp`, `execution` and `lanes`
//! areas) its service in `crate::areas`, which the adapter reaches as
//! `self.areas.<area>`; this dispatch stays as it is. The reserved namespaces
//! have an adapter file each too, with no operations: their types are empty, so
//! the compiler, not a runtime check, refuses them, and the PR that implements
//! one fills in its own file.
//!
//! Every `*_command` adapter receives the `HostCommandPermit` the command was
//! accepted with. An adapter that hands work to a task gives the permit to that
//! task, which holds it until the outcome is settled (and not while it waits for
//! a person; see `workbench_protocol::operation`). How a planned restart treats
//! a namespace's commands is the adapter's `<area>_command_access`, called from
//! `ingress/restart.rs`.

mod approvals;
mod artifacts;
mod auth;
mod browser;
pub(super) mod conversation;
mod diagnostics;
mod evaluation;
mod execution;
mod federation;
mod improvement;
mod lanes;
pub(crate) mod lifecycle;
mod maintenance;
mod mcp;
mod memory;
mod projection;
mod pull_requests;
mod questions;
pub(crate) mod refs;
mod settings;
pub(crate) mod workspace;

use workbench_protocol::commands::{Command, CommandReply};
use workbench_protocol::envelope::Provenance;
use workbench_protocol::errors::WorkbenchError;
use workbench_protocol::ids::SessionId;
use workbench_protocol::queries::{Query, QueryReply};

use super::CommandHost;

impl CommandHost {
    /// Route a validated command to the adapter of its namespace.
    pub(in crate::ingress) fn dispatch_command(
        &mut self,
        command: Command,
        provenance: &Provenance,
        context: Option<&workbench_authority::IngressContext>,
        restart: crate::bootstrap::restart::HostCommandPermit,
        archive_waiting: Option<&mut Option<crate::areas::workspace::ArchiveWaitingPublication>>,
    ) -> Result<CommandReply, WorkbenchError> {
        match command {
            Command::Conversation(c) => self.conversation_command(c, provenance, context, restart),
            Command::Workspace(c) => self.workspace_command(c, provenance, archive_waiting),
            Command::Execution(c) => self.execution_command(c, provenance, restart),
            Command::Questions(c) => self.questions_command(c, provenance, restart),
            Command::Approvals(c) => self.approvals_command(c, provenance, restart),
            Command::Lanes(c) => self.lanes_command(c, provenance, restart),
            Command::Lifecycle(c) => self.lifecycle_command(c, provenance, restart),
            Command::Projection(c) => self.projection_command(c, provenance, restart),
            Command::Settings(c) => self.settings_command(
                c,
                provenance,
                context.and_then(crate::issue_submission::verified_local),
                restart,
            ),
            Command::Auth(c) => self.auth_command(
                c,
                provenance,
                context.and_then(crate::issue_submission::verified_local),
                restart,
            ),
            Command::Mcp(c) => self.mcp_command(c, provenance, restart),
            Command::Diagnostics(c) => self.diagnostics_command(c, provenance, restart),
            Command::Memory(c) => self.memory_command(c, provenance, restart),
            Command::Evaluation(c) => self.evaluation_command(c, provenance, restart),
            Command::Improvement(c) => self.improvement_command(
                c,
                context.and_then(crate::issue_submission::verified_local),
                restart,
            ),
            Command::PullRequests(c) => self.pull_requests_command(c, provenance, restart),
            Command::Browser(c) => self.browser_command(c, provenance, restart),
            Command::Artifacts(c) => self.artifacts_command(c, provenance, restart),
            Command::Maintenance(c) => self.maintenance_command(c, provenance, restart),
            Command::Federation(c) => self.federation_command(c, restart),
        }
    }

    /// Route a validated query: what the host itself owns (lane management,
    /// approval inputs, command receipts) is answered by its adapter, the rest
    /// by the projection. `provenance` is the transport's, already validated;
    /// only the namespaces that authorize reads per caller take it.
    pub(in crate::ingress) fn dispatch_query(
        &self,
        session: &SessionId,
        query: &Query,
        provenance: &Provenance,
        context: Option<&workbench_authority::IngressContext>,
    ) -> Result<QueryReply, WorkbenchError> {
        match query {
            Query::Conversation(q) => self.conversation_query(query, q),
            Query::Workspace(q) => self.workspace_query(query, q),
            Query::Execution(q) => self.execution_query(query, q, provenance),
            Query::Questions(q) => self.questions_query(query, q, provenance),
            Query::Approvals(q) => self.approvals_query(query, q, provenance),
            Query::Lanes(q) => self.lanes_query(q, provenance),
            Query::Lifecycle(q) => self.lifecycle_query(query, q),
            Query::Projection(q) => self.projection_query(session, query, q),
            Query::Settings(q) => self.settings_query(query, q),
            Query::Auth(q) => self.auth_query(
                query,
                q,
                context.and_then(crate::issue_submission::verified_local),
            ),
            Query::Mcp(q) => self.mcp_query(query, q),
            Query::Diagnostics(q) => self.diagnostics_query(q, context),
            Query::Memory(q) => self.memory_query(query, q),
            Query::Evaluation(q) => self.evaluation_query(query, q),
            Query::Improvement(q) => self.improvement_query(
                query,
                q,
                context.and_then(crate::issue_submission::verified_local),
            ),
            Query::PullRequests(q) => self.pull_requests_query(query, q),
            Query::Browser(q) => self.browser_query(query, q, provenance),
            Query::Artifacts(q) => self.artifacts_query(query, q, provenance),
            Query::Maintenance(q) => self.maintenance_query(query, q),
            Query::Federation(q) => self.federation_query(q),
        }
    }
}
