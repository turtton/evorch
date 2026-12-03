//! Reads for a projection that must keep working when one stored row is unreadable.
//!
//! The ordinary reads of [`Database`] fail as a whole when any row they return does not
//! decode, which is right for a caller that acts on the rows. A projection only shows them:
//! one damaged row must not hide its healthy siblings. Each read here is the same statement
//! as its ordinary counterpart, but a row whose stored value fails to decode is left out and
//! counted. Only a failure of that decode ([`StorageError::is_data_decode_error`]) is
//! counted; a failure to prepare, bind or step a statement, a busy or broken database, or an
//! unexpected SQL error still fails the read.
//!
//! Nothing here changes or quarantines a row, and nothing is emitted: what to show instead,
//! and whether to report the skip, is the caller's decision.

use std::collections::HashMap;

use crate::conversation_plan::PlanLeafCounts;
use crate::host_input::{HostChatSubmissionState, HostInputPreview, HostInputReceiptHeader};
use crate::threads::{ThreadCursor, ThreadPage, ThreadRunRow};
use crate::{Database, StorageError};

/// What a lenient read returned and how many rows it left out because they did not decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lenient<T> {
    pub value: T,
    pub skipped: u32,
}

/// Counts the rows a read left out.
#[derive(Debug, Default)]
pub(crate) struct Skipped(u32);

impl Skipped {
    /// `Some(value)` for a row that decoded; `None`, counted, for a row that failed to
    /// decode. Any other error is not a row's fault and is returned.
    pub(crate) fn row<T>(
        &mut self,
        decoded: Result<T, StorageError>,
    ) -> Result<Option<T>, StorageError> {
        match decoded {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.is_data_decode_error() => {
                self.0 = self.0.saturating_add(1);
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn finish<T>(self, value: T) -> Lenient<T> {
        Lenient {
            value,
            skipped: self.0,
        }
    }
}

impl Database {
    /// [`Database::threads_in_project`] without the threads whose row does not decode. A
    /// page holds up to `limit` threads that decoded, however many rows were left out
    /// before them, so no thread is lost to a damaged neighbour; `next_cursor` is the last
    /// thread that decoded, never a damaged row's value.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn threads_in_project_lenient(
        &self,
        project_root: &str,
        cursor: Option<&ThreadCursor>,
        limit: usize,
    ) -> Result<Lenient<ThreadPage>, StorageError> {
        crate::repo::threads::in_project_lenient(&self.conn, project_root, cursor, limit)
    }

    /// [`Database::conversation_plan_leaf_counts`] without the plans whose row does not
    /// decode.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn conversation_plan_leaf_counts_lenient(
        &self,
        thread_ids: &[String],
    ) -> Result<Lenient<HashMap<String, PlanLeafCounts>>, StorageError> {
        crate::repo::conversation_plan::leaf_counts_for_threads_lenient(&self.conn, thread_ids)
    }

    /// [`Database::runs_of_thread`] without the runs whose row does not decode.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn runs_of_thread_lenient(
        &self,
        thread_id: &str,
    ) -> Result<Lenient<Vec<ThreadRunRow>>, StorageError> {
        crate::repo::threads::runs_of_thread_lenient(&self.conn, thread_id)
    }

    /// [`Database::user_questions_with_order_for_run`] without the questions whose row, or
    /// whose route or recipients, do not decode.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails, including a failure of the statements that
    /// read a question's route and recipients that is not a decode failure.
    pub fn user_questions_with_order_for_run_lenient(
        &self,
        run_id: &str,
    ) -> Result<Lenient<Vec<(u64, event_bus::UserQuestion)>>, StorageError> {
        crate::repo::user_questions::for_run_ordered_lenient(&self.conn, run_id)
    }

    /// [`Database::host_input_receipt_headers`] without the receipts whose row does not
    /// decode. A receipt whose provenance is not valid JSON cannot be told from a person's
    /// input, so it is counted as skipped and not listed.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn host_input_receipt_headers_lenient(
        &self,
        run_id: &str,
    ) -> Result<Lenient<Vec<HostInputReceiptHeader>>, StorageError> {
        crate::repo::host_input_receipt::headers_for_run_lenient(&self.conn, run_id)
    }

    /// [`Database::host_chat_submissions`] without the submissions whose row does not
    /// decode.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn host_chat_submissions_lenient(
        &self,
        submission_ids: &[String],
    ) -> Result<Lenient<Vec<HostChatSubmissionState>>, StorageError> {
        crate::repo::host_chat_submission::for_ids_lenient(&self.conn, submission_ids)
    }

    /// [`Database::host_input_previews`] without the previews whose row does not decode.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn host_input_previews_lenient(
        &self,
        submission_ids: &[String],
    ) -> Result<Lenient<Vec<HostInputPreview>>, StorageError> {
        crate::repo::host_chat_submission::previews_lenient(&self.conn, submission_ids)
    }
}

#[cfg(test)]
#[path = "lenient_tests.rs"]
mod tests;
