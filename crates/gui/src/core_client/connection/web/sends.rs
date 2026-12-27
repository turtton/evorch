//! What the screen asks of the messages a tab sent, and what it finds in storage when it opens
//! (plan v3 §2.3): the connection loop's half of `web_shell::outbox`.
//!
//! - [`recover_outbox`]: the records earlier pages left are asked about, in the session each was
//!   sent in. A message the core took in is gone from the list (its record was dropped by the
//!   answer); one it refused stays as not sent; one it has no record of stays as unconfirmed.
//! - [`resend`]: the person pressed Resend. The link re-reads the health answer, requires the same
//!   core and protocol, asks the receipt in the original session and posts the stored bytes only
//!   if it is Unknown (`WebCore::resend`).
//!
//! Dismiss and Restore to composer drop the record themselves (`web_shell::outbox::forget`).
use workbench_client::{ClientError, TransportError};
use workbench_protocol::{
    ids::RequestId,
    namespaces::{ProjectionQuery, ProjectionReply},
    queries::{CommandReceiptState, Query, QueryReply},
};

use super::super::*;
use super::{
    gate::Recovery,
    link::{HttpLink, NotResent, Resend},
    store::KvStore,
    transport::HttpTransport,
};
use crate::core_client::link::CoreLink;
use crate::core_client::web_shell::outbox::State;

/// Shows what earlier pages left in storage, as bubbles.
pub(super) async fn recover_outbox<T: HttpTransport, S: KvStore>(
    link: &HttpLink<T, S>,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
) {
    let Recovery { found, unreadable } = link.core().gate().recover_all();
    update(shared, ctx, |s| s.web_outbox.set_unreadable(unreadable));
    for record in found {
        let state = if record.foreign {
            State::Foreign
        } else if record.refused {
            State::NotSent("the core refused it".into())
        } else {
            // The link settles the record on a receipt that says Applied or Rejected.
            let receipt = link
                .query(Query::Projection(ProjectionQuery::GetCommandReceipt {
                    request_id: record.request_id.clone(),
                }))
                .await;
            match receipt {
                Ok(QueryReply::Projection(ProjectionReply::CommandReceipt(receipt)))
                    if receipt.request_id == record.request_id =>
                {
                    match receipt.state {
                        CommandReceiptState::Applied { .. } => continue,
                        CommandReceiptState::Rejected { error } => {
                            State::NotSent(error.to_string())
                        }
                        CommandReceiptState::Unknown => State::Unconfirmed,
                    }
                }
                _ => State::Unconfirmed,
            }
        };
        update(shared, ctx, |s| {
            s.web_outbox
                .recovered(record.thread, record.text, record.request_id, state);
        });
    }
}

/// Sends `request` again, because the person pressed Resend on its bubble.
pub(super) async fn resend<T: HttpTransport, S: KvStore>(
    link: &HttpLink<T, S>,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    uncertain: &mut Vec<(RequestId, Pending)>,
    request: RequestId,
) {
    let outcome = link.core().resend(&request).await;
    let taken_in =
        |outcome: &Resend| matches!(outcome, Resend::Posted(Ok(_)) | Resend::Settled(Ok(_)));
    if taken_in(&outcome) {
        // The first attempt is settled: the receipt is not asked about again.
        uncertain.retain(|(id, _)| id != &request);
    }
    update(shared, ctx, |s| match outcome {
        Resend::Posted(Ok(_)) | Resend::Settled(Ok(_)) => {
            s.outcome_unknown.remove(request.as_str());
            s.web_outbox
                .accepted_request(&request, web_time::Instant::now());
            s.status = "Accepted".into();
        }
        Resend::Posted(Err(ClientError::Transport(TransportError::OutcomeUnknown { .. }))) => {
            s.web_outbox.resending(
                &request,
                false,
                Some(
                    "Sent again, and still no answer. It is not known whether the core has it."
                        .into(),
                ),
            );
        }
        Resend::Posted(Err(ClientError::Server(error))) | Resend::Settled(Err(error)) => {
            s.outcome_unknown.remove(request.as_str());
            s.web_outbox
                .request_state(&request, State::NotSent(error.to_string()));
        }
        Resend::Posted(Err(error)) => {
            s.web_outbox
                .resending(&request, false, Some(error.to_string()));
        }
        Resend::Refused(NotResent::RefusedByCore) => {
            s.web_outbox
                .request_state(&request, State::NotSent("the core refused it".into()));
        }
        Resend::Refused(reason) => {
            s.web_outbox
                .resending(&request, false, Some(explain(&reason)));
        }
    });
}

/// Why nothing was sent again, in the words of a bubble.
fn explain(reason: &NotResent) -> String {
    match reason {
        NotResent::NoRecord => "This tab holds no record of the message.".into(),
        NotResent::RefusedByCore => "The core refused it.".into(),
        NotResent::Incompatible => {
            "Not sent again: this page and the core do not speak the same protocol version. Reload the page.".into()
        }
        NotResent::CoreChanged => {
            "Not sent again: another core answers now than the one this message was sent to.".into()
        }
        NotResent::Unreachable(failure) => {
            format!("Not sent again: the core could not be reached ({failure}).")
        }
        NotResent::ReceiptUnavailable(error) => format!(
            "Not sent again: whether the core has it could not be checked ({error})."
        ),
    }
}
