//! Local adjudication, never an input to send admission or status projection.
use super::*;

pub struct ResolveRequest {
    pub operation_id: String,
    pub scope: IssueScope,
    pub draft_ref: String,
    pub expected_attempt_id: String,
    pub decision: Decision,
    pub epoch: String,
}

pub enum Decision {
    Created { issue_url: String },
    NotCreated,
}

impl Decision {
    fn fields(&self) -> (&'static str, Option<&str>) {
        match self {
            Self::Created { issue_url } => ("created", Some(issue_url)),
            Self::NotCreated => ("not_created", None),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ResolveRejection {
    NotFound,
    Conflict,
    InvalidUrl,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ResolveCheck {
    Eligible,
    Replayed,
    Rejected(ResolveRejection),
}

#[derive(Debug, PartialEq, Eq)]
pub enum ResolveOutcome {
    Applied,
    Replayed,
    Rejected(ResolveRejection),
}

/// Check an exact issue URL against the repository saved by the attempt.
/// This function does not perform network I/O.
pub fn issue_receipt(repo: &str, line: &str) -> Option<Receipt> {
    let path = line.strip_prefix("https://github.com/")?;
    let (output_repo, number) = path.rsplit_once("/issues/")?;
    if !output_repo.eq_ignore_ascii_case(repo)
        || number.starts_with('0')
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(Receipt {
        repository: repo.into(),
        issue_number: number.parse().ok()?,
        issue_url: line.into(),
    })
}

impl Database {
    /// Read-only preflight. The writer repeats every check in its transaction.
    pub fn check_issue_resolution(
        &self,
        request: &ResolveRequest,
    ) -> Result<ResolveCheck, StorageError> {
        let tx = self.conn.unchecked_transaction()?;
        Ok(match plan(&tx, request)? {
            Resolution::Apply { .. } => ResolveCheck::Eligible,
            Resolution::Replay => ResolveCheck::Replayed,
            Resolution::Reject(reason) => ResolveCheck::Rejected(reason),
        })
    }
}

// Replay must be checked before looking at the current attempt: a subsequent
// claim may have superseded the attempt recorded by this operation.
fn replay(conn: &Connection, request: &ResolveRequest) -> Result<Option<Resolution>, StorageError> {
    let (decision, url) = request.decision.fields();
    let row = conn
        .query_row(
            "SELECT principal_method=?2 AND principal_subject=?3 AND project_scope=?4,
                draft_ref=?5 AND attempt_id=?6 AND decision=?7 AND issue_url IS ?8
         FROM issue_submission_resolutions WHERE operation_id=?1",
            params![
                request.operation_id,
                request.scope.principal_method,
                request.scope.principal_subject,
                request.scope.project,
                request.draft_ref,
                request.expected_attempt_id,
                decision,
                url
            ],
            |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()?;
    Ok(
        row.map(|(same_scope, same_input)| match (same_scope, same_input) {
            (false, _) => Resolution::Reject(ResolveRejection::NotFound),
            (true, false) => Resolution::Reject(ResolveRejection::Conflict),
            (true, true) => Resolution::Replay,
        }),
    )
}

enum Resolution {
    Apply {
        reference: DraftRef,
        receipt: Option<Receipt>,
        old_sending: bool,
    },
    Replay,
    Reject(ResolveRejection),
}

fn plan(conn: &Connection, request: &ResolveRequest) -> Result<Resolution, StorageError> {
    if let Some(replayed) = replay(conn, request)? {
        return Ok(replayed);
    }
    let Some(reference) = load_ref(conn, &request.draft_ref)?.filter(|r| r.scope == request.scope)
    else {
        return Ok(Resolution::Reject(ResolveRejection::NotFound));
    };
    let Some(fence) = load_fence(conn, &reference)? else {
        return Ok(Resolution::Reject(ResolveRejection::Conflict));
    };
    if !fence.same_scope {
        return Ok(Resolution::Reject(ResolveRejection::NotFound));
    }
    if fence.attempt_id != request.expected_attempt_id || !fence.resolvable(&request.epoch) {
        return Ok(Resolution::Reject(ResolveRejection::Conflict));
    }
    let receipt = match &request.decision {
        Decision::Created { issue_url } => {
            let Some(receipt) = issue_receipt(&fence.repository, issue_url) else {
                return Ok(Resolution::Reject(ResolveRejection::InvalidUrl));
            };
            Some(receipt)
        }
        Decision::NotCreated => None,
    };
    Ok(Resolution::Apply {
        reference,
        receipt,
        old_sending: fence.status == "sending",
    })
}

pub(crate) fn resolve(
    conn: &Connection,
    request: &ResolveRequest,
) -> Result<ResolveOutcome, StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let (reference, receipt, old_sending) = match plan(&tx, request)? {
        Resolution::Apply {
            reference,
            receipt,
            old_sending,
        } => (reference, receipt, old_sending),
        Resolution::Replay => return Ok(ResolveOutcome::Replayed),
        Resolution::Reject(reason) => return Ok(ResolveOutcome::Rejected(reason)),
    };
    let attempt = &request.expected_attempt_id;
    if old_sending
        && tx.execute(
            "UPDATE issue_submissions SET status='unknown' WHERE producer=?1 AND problem_key=?2
         AND attempt_id=?3 AND status='sending' AND core_epoch<>?4",
            params![
                reference.producer,
                reference.problem_key,
                attempt,
                request.epoch
            ],
        )? != 1
    {
        return Ok(ResolveOutcome::Rejected(ResolveRejection::Conflict));
    }
    let (status, failure, number, url) = match &receipt {
        Some(receipt) => (
            "sent",
            None,
            Some(receipt.issue_number.to_string()),
            Some(receipt.issue_url.as_str()),
        ),
        None => ("not_sent", Some("stale"), None, None),
    };
    if tx.execute(
        "UPDATE issue_submissions SET status=?4, failure=?5, issue_number=?6, issue_url=?7
         WHERE producer=?1 AND problem_key=?2 AND attempt_id=?3 AND status='unknown'",
        params![
            reference.producer,
            reference.problem_key,
            attempt,
            status,
            failure,
            number,
            url
        ],
    )? != 1
    {
        return Ok(ResolveOutcome::Rejected(ResolveRejection::Conflict));
    }
    if receipt.is_none() {
        tx.execute(
            "UPDATE issue_submission_drafts SET attempted=1 WHERE producer=?1 AND problem_key=?2",
            params![reference.producer, reference.problem_key],
        )?;
    }
    let (decision, _) = request.decision.fields();
    let repository = receipt.as_ref().map(|r| r.repository.as_str());
    if tx.execute(
        "INSERT INTO issue_submission_resolutions (operation_id, principal_method, principal_subject,
         project_scope, draft_ref, attempt_id, decision, repository, issue_number, issue_url)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![request.operation_id, request.scope.principal_method, request.scope.principal_subject,
                request.scope.project, request.draft_ref, attempt, decision, repository, number, url],
    )? != 1 {
        return Err(invalid_record());
    }
    tx.commit()?;
    Ok(ResolveOutcome::Applied)
}
