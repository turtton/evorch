//! The one read of a shell job's retained output that a conversation card asks for.
use std::sync::{Arc, Mutex};

use workbench_client::WorkbenchClient;
use workbench_protocol::{
    namespaces::{ExecutionQuery, ExecutionReply, execution::shell::ReadShellOutput},
    queries::{Query, QueryReply},
};

use super::{Shared, failure_reason, update};
use crate::core_client::transcript_shell_output::{answer, key_of_output, key_of_request, pending};

/// Reads the output on the connection's task and gives the answer to the cache of the
/// projection that asked. An answer for another projection, or for a job the catalog has
/// since dropped, finds no entry to fill and changes nothing.
pub(super) async fn read(
    client: &WorkbenchClient,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    projection: u64,
    request: ReadShellOutput,
) {
    let key = key_of_request(&request);
    // A read queued before a resync is not this projection's: it never reaches the wire.
    let wanted = {
        let current = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending(&current, projection, &key)
    };
    if !wanted {
        return;
    }
    let reply = client
        .query(Query::Execution(ExecutionQuery::ReadShellOutput(request)))
        .await;
    let result = match reply {
        Ok(QueryReply::Execution(ExecutionReply::ShellOutput(output)))
            if key_of_output(&output) == key =>
        {
            Ok(output)
        }
        other => Err(failure_reason(&other)),
    };
    update(shared, ctx, |s| answer(s, projection, &key, result));
}
