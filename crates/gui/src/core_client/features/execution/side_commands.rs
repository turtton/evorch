//! The side question (`/btw`) each thread may show above its composer.
//!
//! The composer sends `AskBtw` as an ordinary command (its draft goes when the core
//! accepts) and registers the operation here. What the core holds is read with
//! `GetBtw`: once after the registration (a refused question has nothing to read,
//! which the card says), when `BtwChanged` names the operation, and after a new
//! snapshot replaced the projection. The state lives in this window's memory only.
//!
//! Closing a question still being answered cancels it. The card stays, its close button
//! waiting ([`ClickOps`]), until the core answers or a read says what became of the question.
use std::collections::BTreeMap;

use workbench_protocol::{
    errors::ErrorCode,
    ids::{OperationId, ThreadId},
    namespaces::{
        ExecutionEvent, ExecutionReply,
        execution::{BtwSource, BtwView},
    },
    operation::{CancelReason, OperationState},
    queries::QueryReply,
};

use crate::core_client::click_ops::{ClickOps, Settle, Stage};
use crate::core_client::features::FeatureError;

const CANCELLING: &str = "Cancelling…";
const CANCEL_UNCONFIRMED: &str = "Cancel unconfirmed… Reading the latest state.";
const CANCEL_NOT_CONFIRMED: &str = "Cancel not confirmed: the question is still being answered";

const REFUSED_OR_LOST: &str = "The core has no record of this question: it was refused (the status line says why) or the core restarted. Ask again.";

#[derive(Debug, Clone, PartialEq)]
pub enum CardState {
    Asking,
    Answered {
        text: String,
        truncated: bool,
        source: Option<BtwSource>,
    },
    Failed(String),
}

struct Card {
    operation: OperationId,
    question: String,
    state: CardState,
    read_due: bool,
}

/// What the conversation draws for the selected thread.
#[derive(Debug, Clone, Copy)]
pub struct BtwCardView<'a> {
    pub operation: &'a OperationId,
    pub question: &'a str,
    pub state: &'a CardState,
    /// The close button waits for the core: the name of its spinner.
    pub cancelling: Option<&'static str>,
    /// Why the question was not cancelled, or that it is not known whether it was.
    pub lines: [Option<&'a str>; 2],
}

impl BtwCardView<'_> {
    pub fn asking(&self) -> bool {
        matches!(self.state, CardState::Asking)
    }
}

/// A read or a cancel the feature's next pass sends.
#[derive(Default)]
pub struct Outgoing {
    pub reads: Vec<(ThreadId, OperationId)>,
    pub cancels: Vec<Cancel>,
}

/// A cancel on its way to the core, with the number of the press that asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cancel {
    pub thread: ThreadId,
    pub operation: OperationId,
    press: Option<u64>,
}

#[derive(Default)]
pub struct SideQuestions {
    cards: BTreeMap<ThreadId, Card>,
    cancels: Vec<(ThreadId, OperationId)>,
    presses: ClickOps<OperationId, ()>,
}

impl SideQuestions {
    /// The composer sent `question` as `operation`; it replaces what the thread showed.
    pub fn ask(&mut self, thread: ThreadId, operation: OperationId, question: String) {
        let replaced = self.cards.insert(
            thread,
            Card {
                operation,
                question,
                state: CardState::Asking,
                read_due: true,
            },
        );
        if let Some(replaced) = replaced {
            self.presses.forget(&replaced.operation);
        }
    }

    /// A settled card is dropped. A question still being answered is cancelled in the core,
    /// and its card stays until that is known.
    pub fn close(&mut self, thread: &ThreadId) {
        let Some(card) = self.cards.get(thread) else {
            return;
        };
        if card.state != CardState::Asking {
            self.remove(thread);
        } else if self.presses.get(&card.operation).is_none() {
            self.presses.press(card.operation.clone(), ());
            self.cancels.push((thread.clone(), card.operation.clone()));
        }
    }

    fn remove(&mut self, thread: &ThreadId) {
        if let Some(card) = self.cards.remove(thread) {
            self.presses.forget(&card.operation);
        }
    }

    /// Whether `thread` still shows the card of `operation`.
    fn shows(&self, thread: &ThreadId, operation: &OperationId) -> bool {
        self.cards
            .get(thread)
            .is_some_and(|card| &card.operation == operation)
    }

    /// The reply to a cancel.
    pub fn cancelled(&mut self, cancel: &Cancel, reply: Result<(), FeatureError>) {
        let Cancel {
            thread,
            operation,
            press,
        } = cancel;
        if !self.shows(thread, operation) {
            return;
        }
        match (reply, press) {
            (Ok(()), _) => self.remove(thread),
            (Err(error), Some(press)) if error.outcome_unknown => {
                self.presses.unknown(operation, *press, 0);
                if let Some(card) = self.cards.get_mut(thread) {
                    card.read_due = true;
                }
            }
            (Err(error), Some(press)) => {
                let note = format!("Not cancelled: {}", error.message);
                self.presses.refused(operation, *press, Some(note));
            }
            (Err(_), None) => {}
        }
    }

    pub fn card(&self, thread: &ThreadId) -> Option<BtwCardView<'_>> {
        self.cards.get(thread).map(|card| {
            let press = self.presses.get(&card.operation);
            let lost = press
                .filter(|op| matches!(op.stage, Stage::Unknown(_)))
                .map(|_| CANCEL_UNCONFIRMED);
            BtwCardView {
                operation: &card.operation,
                question: &card.question,
                state: &card.state,
                cancelling: press.map(|_| CANCELLING),
                lines: [lost, self.presses.note(&card.operation)],
            }
        })
    }

    pub fn event(&mut self, event: &ExecutionEvent) {
        let ExecutionEvent::BtwChanged { thread, operation } = event else {
            return;
        };
        if let Some(card) = self.cards.get_mut(thread)
            && card.operation == operation.operation_id
            && card.state == CardState::Asking
        {
            card.read_due = true;
        }
    }

    /// A new snapshot replaced the projection: a question still asked may have settled
    /// while events were missed.
    pub fn reset(&mut self) {
        for card in self.cards.values_mut() {
            // A lost cancel is judged by a read of the new connection, too.
            card.read_due = card.state == CardState::Asking
                || self
                    .presses
                    .get(&card.operation)
                    .is_some_and(|op| matches!(op.stage, Stage::Unknown(_)));
        }
    }

    pub fn take_outgoing(&mut self) -> Outgoing {
        let reads = self
            .cards
            .iter_mut()
            .filter_map(|(thread, card)| {
                std::mem::take(&mut card.read_due).then(|| (thread.clone(), card.operation.clone()))
            })
            .collect();
        let cancels = std::mem::take(&mut self.cancels)
            .into_iter()
            .map(|(thread, operation)| Cancel {
                press: self.presses.send(&operation),
                thread,
                operation,
            })
            .collect();
        Outgoing { reads, cancels }
    }

    /// The answer to a read. A reply for a card that was closed or replaced is ignored.
    pub fn read(
        &mut self,
        thread: &ThreadId,
        operation: &OperationId,
        reply: Result<QueryReply, FeatureError>,
    ) {
        let Some(card) = self
            .cards
            .get_mut(thread)
            .filter(|card| &card.operation == operation)
        else {
            return;
        };
        match reply {
            Ok(QueryReply::Execution(ExecutionReply::Btw(view)))
                if &view.operation.operation_id == operation =>
            {
                let cancelled = matches!(
                    view.operation.state,
                    OperationState::Cancelled {
                        reason: CancelReason::Requested
                    }
                );
                card.state = state_of(*view);
                if cancelled && self.presses.get(operation).is_some() {
                    self.remove(thread);
                    return;
                }
            }
            Ok(_) => return,
            Err(error) => match error.code {
                Some(ErrorCode::NotFound) => card.state = CardState::Failed(REFUSED_OR_LOST.into()),
                Some(_) => card.state = CardState::Failed(error.message),
                // The question was not asked of the core at all: the next snapshot reads it.
                None => return,
            },
        }
        let asking = card.state == CardState::Asking;
        self.presses.settle(|pressed, op| {
            if pressed != operation || !matches!(op.stage, Stage::Unknown(_)) {
                Settle::Keep
            } else if asking {
                Settle::NotConfirmed(CANCEL_NOT_CONFIRMED.to_owned())
            } else {
                Settle::Done
            }
        });
    }
}

fn state_of(view: BtwView) -> CardState {
    match view.operation.state {
        OperationState::Pending => CardState::Asking,
        OperationState::Ready => CardState::Answered {
            text: view.answer.unwrap_or_default(),
            truncated: view.truncated,
            source: view.source,
        },
        OperationState::Failed { .. } => CardState::Failed(
            view.failure
                .unwrap_or_else(|| "The side question failed.".into()),
        ),
        OperationState::Cancelled { reason } => CardState::Failed(
            match reason {
                CancelReason::Requested => "The side question was cancelled.",
                CancelReason::Restart => "The core restarted before it was answered.",
                CancelReason::Shutdown => "The core stopped before it was answered.",
            }
            .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::{operation::OperationView, wire::Revision};

    fn thread() -> ThreadId {
        ThreadId::new("t").unwrap()
    }

    fn operation(name: &str) -> OperationId {
        OperationId::new(name).unwrap()
    }

    fn view(name: &str, state: OperationState) -> BtwView {
        BtwView {
            operation: OperationView {
                operation_id: operation(name),
                state,
                revision: Revision(1),
                result: None,
            },
            thread: thread(),
            source: None,
            answer: None,
            truncated: false,
            failure: None,
        }
    }

    fn reply(view: BtwView) -> Result<QueryReply, FeatureError> {
        Ok(QueryReply::Execution(ExecutionReply::Btw(Box::new(view))))
    }

    fn changed(name: &str) -> ExecutionEvent {
        ExecutionEvent::BtwChanged {
            thread: thread(),
            operation: view(name, OperationState::Ready).operation,
        }
    }

    fn cancelled(outgoing: &Outgoing) -> Vec<OperationId> {
        outgoing
            .cancels
            .iter()
            .map(|cancel| cancel.operation.clone())
            .collect()
    }

    fn asked(name: &str) -> SideQuestions {
        let mut side = SideQuestions::default();
        side.ask(thread(), operation(name), "why?".into());
        side
    }

    // Given: a question just registered
    // Then: it is read once, then only when its operation changes or a new snapshot comes
    #[test]
    fn a_question_is_read_when_registered_changed_or_after_a_new_snapshot() {
        let mut side = asked("a");
        assert_eq!(side.take_outgoing().reads.len(), 1);
        assert!(side.take_outgoing().reads.is_empty());

        side.event(&changed("other"));
        assert!(side.take_outgoing().reads.is_empty());
        side.event(&changed("a"));
        assert_eq!(side.take_outgoing().reads.len(), 1);

        side.reset();
        assert_eq!(side.take_outgoing().reads.len(), 1);
        side.read(
            &thread(),
            &operation("a"),
            reply(view("a", OperationState::Ready)),
        );
        side.reset();
        assert!(
            side.take_outgoing().reads.is_empty(),
            "a settled card is not read again"
        );
    }

    // Given: a registered question
    // When: the core answers, fails it or does not know it
    // Then: the card shows the answer, the failure text or the lost-question text
    #[test]
    fn a_read_settles_the_card() {
        let mut side = asked("a");
        let mut ready = view("a", OperationState::Ready);
        ready.answer = Some("**done**".into());
        ready.truncated = true;
        side.read(&thread(), &operation("a"), reply(ready));
        assert_eq!(
            side.card(&thread()).unwrap().state,
            &CardState::Answered {
                text: "**done**".into(),
                truncated: true,
                source: None
            }
        );

        let mut side = asked("a");
        let mut failed = view(
            "a",
            OperationState::Failed {
                code: ErrorCode::Internal,
            },
        );
        failed.failure = Some("the provider request failed".into());
        side.read(&thread(), &operation("a"), reply(failed));
        assert_eq!(
            side.card(&thread()).unwrap().state,
            &CardState::Failed("the provider request failed".into())
        );

        let mut side = asked("a");
        let missing = FeatureError {
            code: Some(ErrorCode::NotFound),
            ..FeatureError::new("unknown side question")
        };
        side.read(&thread(), &operation("a"), Err(missing));
        assert_eq!(
            side.card(&thread()).unwrap().state,
            &CardState::Failed(REFUSED_OR_LOST.into())
        );

        let mut side = asked("a");
        side.read(
            &thread(),
            &operation("a"),
            Err(FeatureError::new("offline")),
        );
        assert!(side.card(&thread()).unwrap().asking());
    }

    // Given: a question still being answered
    // When: it is closed twice, then the core takes the cancel
    // Then: the card waits, one cancel leaves, and a late reply or event does not bring the
    //       card back
    #[test]
    fn a_closed_question_waits_for_its_cancel_and_stays_closed() {
        let mut side = asked("a");
        side.take_outgoing();
        side.close(&thread());
        side.close(&thread());
        assert!(side.card(&thread()).unwrap().cancelling.is_some());
        let outgoing = side.take_outgoing();
        assert_eq!(cancelled(&outgoing), [operation("a")]);

        side.cancelled(&outgoing.cancels[0], Ok(()));
        assert!(side.card(&thread()).is_none());
        side.read(
            &thread(),
            &operation("a"),
            reply(view("a", OperationState::Ready)),
        );
        side.event(&changed("a"));
        assert!(side.card(&thread()).is_none());
        assert!(side.take_outgoing().reads.is_empty());
    }

    // Given: a cancel the core refuses
    // Then: the card says why and offers the close again, which sends a new cancel
    #[test]
    fn a_refused_cancel_is_told_and_can_be_pressed_again() {
        let mut side = asked("a");
        side.close(&thread());
        let first = side.take_outgoing().cancels.remove(0);
        side.cancelled(&first, Err(FeatureError::new("busy")));

        let card = side.card(&thread()).unwrap();
        assert!(card.cancelling.is_none() && card.asking());
        assert_eq!(card.lines, [None, Some("Not cancelled: busy")]);
        assert!(side.take_outgoing().cancels.is_empty(), "nothing is resent");

        side.close(&thread());
        assert_eq!(cancelled(&side.take_outgoing()), [operation("a")]);
    }

    // Given: a cancel whose reply was lost
    // When: the question is read again and says it was cancelled, still asked, or answered
    // Then: the card is gone, offers the close again with a line, or shows the answer;
    //       the cancel is not sent again
    #[test]
    fn a_lost_cancel_is_settled_by_a_read() {
        let lost = || {
            let mut side = asked("a");
            side.take_outgoing();
            side.close(&thread());
            let cancel = side.take_outgoing().cancels.remove(0);
            side.cancelled(&cancel, Err(FeatureError::outcome_unknown("lost")));
            let card = side.card(&thread()).unwrap();
            assert!(card.cancelling.is_some());
            assert_eq!(card.lines, [Some(CANCEL_UNCONFIRMED), None]);
            let outgoing = side.take_outgoing();
            assert_eq!(outgoing.reads.len(), 1);
            assert!(outgoing.cancels.is_empty());
            side
        };
        let read = |side: &mut SideQuestions, state| {
            side.read(&thread(), &operation("a"), reply(view("a", state)));
        };

        let mut side = lost();
        read(
            &mut side,
            OperationState::Cancelled {
                reason: CancelReason::Requested,
            },
        );
        assert!(side.card(&thread()).is_none());

        let mut side = lost();
        read(&mut side, OperationState::Pending);
        let card = side.card(&thread()).unwrap();
        assert!(card.cancelling.is_none());
        assert_eq!(card.lines, [None, Some(CANCEL_NOT_CONFIRMED)]);

        let mut side = lost();
        read(&mut side, OperationState::Ready);
        let card = side.card(&thread()).unwrap();
        assert!(card.cancelling.is_none() && !card.asking());
        assert_eq!(card.lines, [None, None]);
    }

    // Given: a question that another one replaced, and a settled one
    // Then: a late reply of the first does not touch the second, and closing a settled card
    //       sends nothing
    #[test]
    fn a_replaced_or_settled_question_needs_no_cancel() {
        let mut side = asked("a");
        side.ask(thread(), operation("b"), "again?".into());
        side.read(
            &thread(),
            &operation("a"),
            reply(view("a", OperationState::Ready)),
        );
        assert_eq!(side.card(&thread()).unwrap().operation, &operation("b"));
        assert!(side.card(&thread()).unwrap().asking());

        let mut side = asked("a");
        side.read(
            &thread(),
            &operation("a"),
            reply(view("a", OperationState::Ready)),
        );
        side.close(&thread());
        assert!(side.take_outgoing().cancels.is_empty());
    }
}
