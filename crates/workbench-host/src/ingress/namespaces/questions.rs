//! Questions namespace adapter: answers to questions agents asked.
use workbench_protocol::commands::{AnswerUserQuestionGroup, CommandReply};
use workbench_protocol::envelope::Provenance;
use workbench_protocol::errors::WorkbenchError;
use workbench_protocol::namespaces::QuestionsCommand;

use crate::commands::{GroupAnswerInput, HostCommand};
use crate::ingress::{CommandHost, reject_error};

impl CommandHost {
    /// Pending answers must quote the current routing revision of every question; the
    /// storage writer compares them in the transaction that saves the answers. An
    /// already-saved identical answer remains an idempotent repeat.
    pub(in crate::ingress) fn questions_command(
        &mut self,
        command: QuestionsCommand,
        provenance: &Provenance,
        _restart: crate::bootstrap::restart::HostCommandPermit,
    ) -> Result<CommandReply, WorkbenchError> {
        let QuestionsCommand::AnswerUserQuestionGroup(AnswerUserQuestionGroup {
            thread,
            group_id,
            answers,
        }) = command;
        let _ = reject_error;
        self.run_host_command(
            HostCommand::AnswerUserQuestionGroup {
                thread_id: thread.as_str().to_owned(),
                group_id: group_id.as_str().to_owned(),
                answers: answers
                    .into_iter()
                    .map(|answer| GroupAnswerInput {
                        question_id: answer.question_id.as_str().to_owned(),
                        answer: answer.answer,
                        expected_routing_revision: Some(answer.question_revision.get()),
                    })
                    .collect(),
            },
            provenance,
        )
    }
}

impl CommandHost {
    /// Question listings are read from the projection; the context of a group is read
    /// from the authorized group's lane, with the references of its reports resolved.
    pub(in crate::ingress) fn questions_query(
        &self,
        query: &workbench_protocol::queries::Query,
        _namespace_query: &workbench_protocol::namespaces::QuestionsQuery,
        provenance: &Provenance,
    ) -> Result<workbench_protocol::queries::QueryReply, WorkbenchError> {
        // A direct caller holds no transport's lock to release, so a reference read runs here.
        if let Some(prepared) = self.prepare_ref_query(query, provenance) {
            query.validate(&Default::default())?;
            return prepared?.run();
        }
        self.projection.query(query)
    }
}
