use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use event_bus::{BucketKey, Event, UsageBucket};
use rusqlite::Connection;

use super::{Command, StorageStatistics};
use crate::db::file_sizes;
use crate::projection;
use crate::repo::{catalog, event, metrics};
use crate::resume_intent::IntentCommitError;
use crate::{HardLimits, StorageConfig, StorageError};

#[cfg(feature = "test-support")]
use crate::test_support::{CleanStopWriterObserver, CleanStopWriterStep};

#[path = "tool_body_retention.rs"]
mod tool_body_retention;

#[path = "diagnostic.rs"]
mod diagnostic;

#[cfg(test)]
#[path = "accounting_tests.rs"]
mod accounting_tests;

struct WriterState {
    conn: Connection,
    accounting: event::EventAccounting,
    statistics: StorageStatistics,
    config: StorageConfig,
    pending: HashMap<BucketKey, UsageBucket>,
    soft_warned: bool,
    /// The database size is over `max_db_bytes` and has been logged, so it is not logged again.
    over_limit_warned: bool,
    temp_warned: bool,
    next_flush_at: Instant,
    next_checkpoint_at: Instant,
    diagnostic_cursor: Option<event::diagnostic::Cursor>,
    reclaim_wal_pending: bool,
    reclaim_after: Option<String>,
    index: super::index::IndexJob,
    task_progress_cursor: crate::maintenance::retention::Cursor,
    event_retention_cursor: crate::maintenance::retention_events::Cursor,
}

/// The transaction every snapshot-writing path of the writer runs in. It is `IMMEDIATE`
/// because content blobs are only written by a connection that already holds the write
/// lock (`body_store`): a deferred transaction would read first and lock later.
fn immediate_transaction(conn: &Connection) -> Result<rusqlite::Transaction<'_>, rusqlite::Error> {
    rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
}

/// All review mutations share the same rollback boundary.
fn review_transaction<T>(
    state: &WriterState,
    operation: impl FnOnce(&Connection) -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let transaction = immediate_transaction(&state.conn)?;
    let value = operation(&transaction)?;
    transaction.commit()?;
    Ok(value)
}

/// The snapshot and its receipt changes commit together or not at all.
fn upsert_run_context_with_receipts(
    state: &WriterState,
    record: &crate::RunContextRecord,
    write: &crate::HostInputWrite,
) -> Result<(crate::RunContextReceipt, Vec<crate::HostInputTransition>), StorageError> {
    let now_ns = crate::system_time_to_ns(std::time::SystemTime::now())?;
    let transaction = immediate_transaction(&state.conn)?;
    let receipt = crate::repo::run_context::upsert(&transaction, record)?;
    let applied =
        crate::repo::host_input_receipt::apply(&transaction, Some(record), write, now_ns)?;
    transaction.commit()?;
    Ok((receipt, applied))
}

/// One SQLite transaction around a bundle save; the receipt leaves the writer
/// only after commit (ADR 0041 R1).
fn snapshot_transaction<T>(
    state: &WriterState,
    operation: impl FnOnce(&Connection) -> Result<T, crate::thread_index::SnapshotApiError>,
) -> Result<T, crate::thread_index::SnapshotApiError> {
    snapshot_transaction_gated(state, None, operation)
}

/// [`snapshot_transaction`] that asks `gate` after everything is staged and right before
/// COMMIT. A refusal drops the transaction, which rolls it back.
fn snapshot_transaction_gated<T>(
    state: &WriterState,
    gate: Option<&dyn crate::thread_index::SnapshotCommitGate>,
    operation: impl FnOnce(&Connection) -> Result<T, crate::thread_index::SnapshotApiError>,
) -> Result<T, crate::thread_index::SnapshotApiError> {
    let transaction = immediate_transaction(&state.conn)?;
    let value = operation(&transaction)?;
    if let Some(gate) = gate
        && !gate.permit_commit()
    {
        return Err(crate::thread_index::SnapshotApiError::CommitDeclined);
    }
    transaction.commit()?;
    Ok(value)
}

/// Size-state flags measured by `Storage::open` before the writer starts.
pub(super) struct StartState {
    pub soft_warned: bool,
    pub over_limit_warned: bool,
    pub temp_warned: bool,
}

/// Writer without a thread index job (writer unit-test fixtures).
#[cfg(test)]
pub(super) fn run_writer(
    conn: Connection,
    rx: Receiver<Command>,
    config: StorageConfig,
    soft_warned: bool,
    over_limit_warned: bool,
    temp_warned: bool,
) {
    run_writer_with_index(
        conn,
        rx,
        config,
        super::index::IndexJob::inert(),
        Default::default(),
        StartState {
            soft_warned,
            over_limit_warned,
            temp_warned,
        },
    );
}

pub(super) fn run_writer_with_index(
    conn: Connection,
    rx: Receiver<Command>,
    config: StorageConfig,
    index: super::index::IndexJob,
    ledger_clock: std::sync::Arc<crate::thread_ledger_fence::ThreadLedgerClock>,
    start: StartState,
) {
    let StartState {
        soft_warned,
        over_limit_warned,
        temp_warned,
    } = start;
    let now = Instant::now();
    let mut state = WriterState {
        conn,
        accounting: event::EventAccounting::default(),
        statistics: StorageStatistics::default(),
        next_flush_at: now + config.flush_interval,
        next_checkpoint_at: now + config.checkpoint_interval,
        config,
        pending: HashMap::new(),
        soft_warned,
        over_limit_warned,
        temp_warned,
        diagnostic_cursor: None,
        reclaim_wal_pending: false,
        reclaim_after: None,
        index,
        task_progress_cursor: Default::default(),
        event_retention_cursor: Default::default(),
    };
    let mut seal_barrier = None;
    #[cfg(feature = "test-support")]
    let mut clean_stop_observer: Option<CleanStopWriterObserver> = None;
    let seal_reply = loop {
        let deadline = state.next_flush_at.min(state.next_checkpoint_at);
        let deadline = state
            .index
            .deadline(Instant::now())
            .map_or(deadline, |index| index.min(deadline));
        let received = if seal_barrier.is_some() {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        };
        // Stopping the index owner releases its lease but does not join an
        // in-flight extractor: it may need this queue to deliver its result.
        // Stash that read-only completion without running any due work.
        if seal_barrier.is_some()
            && let Ok(Command::Index(super::index::IndexCommand::Extracted(extracted))) = received
        {
            state.index.record_extraction(*extracted);
            continue;
        }
        let preceding_seal_barrier = seal_barrier.take();
        let idle = matches!(received, Err(RecvTimeoutError::Timeout));
        let ordinary = matches!(&received, Ok(command) if !matches!(command, Command::Index(_)));
        #[cfg(feature = "test-support")]
        if let (Some(observe), Ok(command)) = (&clean_stop_observer, &received) {
            use crate::admin_audit::AuditWrite;
            use crate::recovery::{Write, restart::RestartMutation};
            observe(match command {
                Command::AdminAudit(AuditWrite::Accept(entry), _) => {
                    CleanStopWriterStep::AuditAccept(entry.key.operation_id.clone())
                }
                Command::AdminAudit(..) => CleanStopWriterStep::OtherAudit,
                Command::Barrier(..) => CleanStopWriterStep::Barrier,
                Command::Recovery(
                    Write::Restart {
                        mutation: RestartMutation::SealCleanStop { .. },
                        ..
                    },
                    _,
                ) => CleanStopWriterStep::Seal,
                _ => CleanStopWriterStep::Other,
            });
        }
        match received {
            #[cfg(feature = "test-support")]
            Ok(Command::ObserveCleanStop(observer, reply)) => {
                clean_stop_observer = Some(observer);
                let _ = reply.send(Ok(()));
            }
            Ok(Command::History(command)) => {
                let started = Instant::now();
                crate::history::background::write(&state.conn, command);
                let micros = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
                state.statistics.history_build_commands += 1;
                state.statistics.history_build_total_micros = state
                    .statistics
                    .history_build_total_micros
                    .saturating_add(micros);
                state.statistics.max_history_build_micros =
                    state.statistics.max_history_build_micros.max(micros);
            }
            Ok(Command::Index(command)) => {
                super::index::handle(&mut state.index, &state.conn, &state.config, command)
            }
            Ok(Command::UpsertThreadGoalUsage(id, thread, root, usage, reply)) => {
                let result = crate::repo::thread_goal_usage::upsert(
                    &state.conn,
                    &id,
                    &thread,
                    &root,
                    &usage,
                );
                let _ = reply.send(result);
            }
            Ok(Command::Usage(buckets)) => merge_usage(&mut state.pending, buckets),
            Ok(Command::RecordUsageRequests(records, reply)) => {
                let result = crate::repo::usage::insert_requests(&state.conn, &records);
                let _ = reply.send(result);
            }
            Ok(Command::AttributeUsageRuns(attributions)) => {
                if let Err(error) = crate::repo::usage::attribute_runs(&state.conn, &attributions) {
                    tracing::warn!(error = %error, "usage attribution failed");
                }
            }
            Ok(Command::UpsertThreads(writer, threads, reply)) => {
                let result = ledger_clock
                    .write(|| crate::repo::threads::upsert(&state.conn, writer, &threads));
                match reply {
                    Some(reply) => {
                        let _ = reply.send(result);
                    }
                    None => {
                        if let Err(error) = result {
                            tracing::warn!(error = %error, "thread mirror write failed");
                        }
                    }
                }
            }
            Ok(Command::AppendEvent(session_id, event, reply)) => {
                let result = append_event_to_conn(&mut state, &session_id, &event);
                record_event_failure(&mut state, &result);
                let _ = reply.send(result);
            }
            Ok(Command::ConversationPlan(request, reply)) => {
                let started = Instant::now();
                let result = crate::repo::conversation_plan::write(
                    &state.conn,
                    request,
                    &state.config.hard_limits,
                    &mut state.accounting,
                );
                let result = result.map(|(applied, count, bytes)| {
                    if count > 0 {
                        let elapsed =
                            u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                        state.statistics.append_total_micros =
                            state.statistics.append_total_micros.saturating_add(elapsed);
                        state.statistics.max_append_micros =
                            state.statistics.max_append_micros.max(elapsed);
                    }
                    state.statistics.events_written =
                        state.statistics.events_written.saturating_add(count);
                    state.statistics.event_payload_bytes =
                        state.statistics.event_payload_bytes.saturating_add(bytes);
                    applied
                });
                record_event_failure(&mut state, &result);
                let _ = reply.send(result);
            }
            Ok(Command::LaneLinked(request, reply)) => {
                let started = Instant::now();
                let (new, link) = *request;
                let result = ledger_clock.write(|| {
                    crate::repo::conversation_plan::create_lane_linked(
                        &state.conn,
                        &new,
                        &link,
                        None,
                        &state.config.hard_limits,
                        &mut state.accounting,
                    )
                });
                let result = result.map(|(linked, count, bytes)| {
                    if count > 0 {
                        let elapsed =
                            u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                        state.statistics.append_total_micros =
                            state.statistics.append_total_micros.saturating_add(elapsed);
                        state.statistics.max_append_micros =
                            state.statistics.max_append_micros.max(elapsed);
                    }
                    state.statistics.events_written =
                        state.statistics.events_written.saturating_add(count);
                    state.statistics.event_payload_bytes =
                        state.statistics.event_payload_bytes.saturating_add(bytes);
                    linked
                });
                record_event_failure(&mut state, &result);
                let _ = reply.send(result);
            }
            Ok(Command::AdvanceHandoff(change, reply)) => {
                let started = Instant::now();
                let result = crate::handoffs::advance(
                    &state.conn,
                    change,
                    &state.config.hard_limits,
                    &mut state.accounting,
                );
                let result = result.map(|(receipt, count, bytes)| {
                    if count > 0 {
                        let elapsed =
                            u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                        state.statistics.append_total_micros =
                            state.statistics.append_total_micros.saturating_add(elapsed);
                        state.statistics.max_append_micros =
                            state.statistics.max_append_micros.max(elapsed);
                    }
                    state.statistics.events_written =
                        state.statistics.events_written.saturating_add(count);
                    state.statistics.event_payload_bytes =
                        state.statistics.event_payload_bytes.saturating_add(bytes);
                    receipt
                });
                record_event_failure(&mut state, &result);
                let _ = reply.send(result);
            }
            Ok(Command::RecordCatalogUpdate(record, reply)) => {
                let _ = reply.send(catalog::record(&state.conn, &record));
            }
            Ok(Command::AppendStreamEvent(stream_id, event, reply)) => {
                let result = {
                    let session_limit = state.config.hard_limits.max_session_bytes;
                    state.config.hard_limits.max_session_bytes = u64::MAX;
                    let result = append_event_to_conn(&mut state, &Some(stream_id), &event);
                    state.config.hard_limits.max_session_bytes = session_limit;
                    result
                };
                record_event_failure(&mut state, &result);
                let _ = reply.send(result);
            }
            Ok(Command::CreateUserQuestionGroup(questions, extras, reply)) => {
                let result =
                    crate::system_time_to_ns(std::time::SystemTime::now()).and_then(|now| {
                        crate::repo::user_questions::create_group(
                            &state.conn,
                            &questions,
                            extras.as_deref(),
                            now,
                        )
                    });
                let _ = reply.send(result);
            }
            Ok(Command::BindUserQuestions(source, target, ids, reply)) => {
                let result = crate::repo::user_questions::bind(&state.conn, &source, &target, &ids);
                let _ = reply.send(result);
            }
            Ok(Command::AppendRunLedger(run_id, body, reply)) => {
                let result = crate::repo::run_ledger::append(&state.conn, &run_id, &body);
                let _ = reply.send(result);
            }
            Ok(Command::UpsertRunContext(record, reply)) => {
                let result = upsert_run_context(&state.conn, &record);
                let _ = reply.send(result);
            }
            Ok(Command::AppendIndexedNote(run_id, body, reply)) => {
                let result =
                    crate::system_time_to_ns(std::time::SystemTime::now()).and_then(|now| {
                        crate::repo::thread_index::append_note(&state.conn, &run_id, &body, now)
                    });
                let _ = reply.send(result);
            }
            Ok(Command::SaveSnapshotBundle(write, reply)) => {
                let result = snapshot_transaction(&state, |conn| {
                    crate::repo::thread_index::stage_snapshot(conn, &write)
                });
                let _ = reply.send(result);
            }
            Ok(Command::SaveSnapshotBundleWithResumeIntent(write, intent, expectation, reply)) => {
                use super::resume_intent::SnapshotIntentExpectation as Expected;
                // Fenced Continue already used an independent FULL commit.
                let flush_usage = !matches!(expectation, Expected::Revision(..));
                let result = with_full_intent_commit(&mut state, flush_usage, |state| {
                    snapshot_transaction(state, |conn| {
                        let (expected, revision) = match &expectation {
                            Expected::Incarnation(expected) => {
                                crate::resume_intent::replace_current(conn, &intent, expected)?;
                                return crate::repo::thread_index::stage_snapshot(conn, &write);
                            }
                            Expected::Ordinary(expected) => (expected.as_deref(), None),
                            Expected::Revision(expected, revision) => {
                                (Some(expected.as_str()), Some(*revision))
                            }
                        };
                        let receipt = crate::repo::thread_index::stage_snapshot(conn, &write)?;
                        crate::resume_intent::save_with_revision(
                            conn, &intent, expected, revision,
                        )?;
                        Ok(receipt)
                    })
                });
                let _ = reply.send(result);
            }
            Ok(Command::SaveSnapshotBundleWithEvidence(
                write,
                rows,
                edges,
                reference_id,
                host_inputs,
                recovery_fence,
                commit_gate,
                reply,
            )) => {
                let full = recovery_fence.is_some();
                let previous: Result<i64, rusqlite::Error> =
                    state
                        .conn
                        .pragma_query_value(None, "synchronous", |r| r.get(0));
                // Inserting a user receipt can clear the lane's standing close.
                let result = ledger_clock.write_close_if(host_inputs.accepts_user_input(), || {
                    if full {
                        state.conn.pragma_update(None, "synchronous", "FULL")?;
                    }
                    snapshot_transaction_gated(&state, commit_gate.as_deref(), |conn| {
                        use crate::thread_index::SnapshotTransaction as _;
                        if let Some(fence) = &recovery_fence
                            && let Some(archive) = &fence.archived_waiting
                        {
                            archive.check(
                                conn,
                                &fence.record.run_id,
                                &fence.expected_incarnation,
                                fence.expected_revision,
                            )?;
                        }
                        crate::repo::assistant_reference::consume(conn, reference_id.as_deref())?;
                        let receipt = crate::repo::thread_index::StagedSnapshot(conn)
                            .stage_snapshot_bundle(&write)?;
                        crate::repo::review_evidence::insert(conn, &rows)?;
                        crate::repo::review_lineage::insert(conn, &edges)?;
                        let now_ns = crate::system_time_to_ns(std::time::SystemTime::now())?;
                        let applied = crate::repo::host_input_receipt::apply(
                            conn,
                            Some(&write.record),
                            &host_inputs,
                            now_ns,
                        )?;
                        if let Some(fence) = &recovery_fence {
                            crate::resume_intent::save_with_revision(
                                conn,
                                &fence.record,
                                Some(&fence.expected_incarnation),
                                Some(fence.expected_revision),
                            )?;
                        }
                        Ok((receipt, applied))
                    })
                });
                if full
                    && let Ok(previous) = previous
                    && let Err(error) = state.conn.pragma_update(None, "synchronous", previous)
                {
                    tracing::warn!(%error, "manual recovery retained FULL synchronous mode");
                }
                let _ = reply.send(result);
            }
            Ok(Command::LatestRunLedger(run_id, reply)) => {
                let _ = reply.send(crate::repo::run_ledger::latest(&state.conn, &run_id));
            }
            Ok(Command::AssistantReference(id, reply)) => {
                let _ = reply.send(crate::repo::assistant_reference::get(&state.conn, &id));
            }
            Ok(Command::SaveAssistantReference(row, reply)) => {
                let result = review_transaction(&state, |conn| {
                    crate::repo::assistant_reference::save(conn, &row)
                });
                let _ = reply.send(result);
            }
            Ok(Command::ClaimLearning(task, roots, goal, limit, reply)) => {
                let result = crate::learning::claim(&state.conn, &task, &roots, goal, limit);
                let _ = reply.send(result);
            }
            Ok(Command::LearningJob(write, reply)) => {
                let result = crate::learning_jobs::write(&state.conn, write);
                let _ = reply.send(result);
            }
            Ok(Command::FileProposal(write, at_ns, reply)) => {
                let result = crate::file_proposals::write(&state.conn, write, at_ns);
                let _ = reply.send(result);
            }
            Ok(Command::SaveThreadStartState(start, reply)) => {
                let result = save_thread_start(&state.conn, &start);
                let _ = reply.send(result);
            }
            Ok(Command::SaveEvalSample(sample, reply)) => {
                let result = crate::repo::eval_sample::save(&state.conn, &sample);
                let _ = reply.send(result);
            }
            Ok(Command::DeleteEvalSample(thread_id, reply)) => {
                let result = crate::repo::eval_sample::delete(&state.conn, &thread_id);
                let _ = reply.send(result);
            }
            Ok(Command::AnswerUserQuestionGroup(group_id, answers, origin, rows, reply)) => {
                let result = review_transaction(&state, |conn| {
                    // The checked UPDATEs are the first-answer-wins fence. Evidence shares
                    // this transaction and is written only when this call stored the
                    // answers; recipient reflection is repaired by the runtime's
                    // synced/resync protocol.
                    let answered = crate::repo::user_questions::answer_group(
                        conn, &group_id, &answers, &origin,
                    )?;
                    if matches!(answered, crate::GroupAnswered::Saved(_)) {
                        crate::repo::review_evidence::insert(conn, &rows)?;
                    }
                    Ok(answered)
                });
                let _ = reply.send(result);
            }
            Ok(Command::RecordReviewEvidenceWithEdges(rows, edges, reference_id, reply)) => {
                let result = review_transaction(&state, |conn| {
                    crate::repo::assistant_reference::consume(conn, reference_id.as_deref())?;
                    crate::repo::review_lineage::insert(conn, &edges)?;
                    crate::repo::review_evidence::insert(conn, &rows)
                });
                let _ = reply.send(result);
            }
            Ok(Command::RecordReviewLineageEdge(edges, reply)) => {
                let result = review_transaction(&state, |conn| {
                    crate::repo::review_lineage::insert(conn, &edges)
                });
                let _ = reply.send(result);
            }
            Ok(Command::UpsertRunContextWithEvidence(
                record,
                rows,
                edges,
                reference_id,
                host_inputs,
                reply,
            )) => {
                let result = ledger_clock.write_close_if(host_inputs.accepts_user_input(), || {
                    crate::system_time_to_ns(std::time::SystemTime::now()).and_then(|now_ns| {
                        review_transaction(&state, |conn| {
                            crate::repo::assistant_reference::consume(
                                conn,
                                reference_id.as_deref(),
                            )?;
                            crate::repo::run_context::upsert(conn, &record)?;
                            crate::repo::review_evidence::insert(conn, &rows)?;
                            crate::repo::review_lineage::insert(conn, &edges)?;
                            crate::repo::host_input_receipt::apply(
                                conn,
                                Some(&record),
                                &host_inputs,
                                now_ns,
                            )
                        })
                    })
                });
                let _ = reply.send(result);
            }
            Ok(Command::UpsertRunContextWithReceipts(record, host_inputs, reply)) => {
                let result = ledger_clock.write_close_if(host_inputs.accepts_user_input(), || {
                    upsert_run_context_with_receipts(&state, &record, &host_inputs)
                });
                let _ = reply.send(result);
            }
            Ok(Command::AppendHostInputAccepted(
                rows,
                edges,
                reference_id,
                receipt,
                root_start,
                reply,
            )) => {
                let result = ledger_clock.write_close_if(
                    receipt.provenance == crate::HostInputProvenance::User,
                    || {
                        review_transaction(&state, |conn| {
                            crate::repo::assistant_reference::consume(
                                conn,
                                reference_id.as_deref(),
                            )?;
                            crate::repo::review_lineage::insert(conn, &edges)?;
                            crate::repo::review_evidence::insert(conn, &rows)?;
                            let skipped = crate::repo::host_input_receipt::insert(conn, &receipt)?;
                            if let Some(start) = &root_start {
                                crate::repo::thread_root_starts::insert(conn, start)?;
                            }
                            Ok(skipped)
                        })
                    },
                );
                let _ = reply.send(result);
            }
            Ok(Command::TransitionHostInputs(transitions, reply)) => {
                let result =
                    crate::system_time_to_ns(std::time::SystemTime::now()).and_then(|now_ns| {
                        review_transaction(&state, |conn| {
                            crate::repo::host_input_receipt::transition(conn, &transitions, now_ns)
                        })
                    });
                let _ = reply.send(result);
            }
            Ok(Command::UpdateHostInputReceipts(run_id, reason, reply)) => {
                let result =
                    crate::system_time_to_ns(std::time::SystemTime::now()).and_then(|now_ns| {
                        review_transaction(&state, |conn| {
                            crate::repo::host_input_receipt::mark_unknown(
                                conn, &run_id, &reason, now_ns,
                            )
                        })
                    });
                let _ = reply.send(result);
            }
            Ok(Command::HostInputReceipts(ids, reply)) => {
                let _ = reply.send(crate::repo::host_input_receipt::for_ids(&state.conn, &ids));
            }
            Ok(Command::RecordHostChatSubmission(submission, edit, reply)) => {
                let result = review_transaction(&state, |conn| {
                    crate::repo::host_chat_submission::insert(conn, &submission, edit.as_ref())
                });
                let _ = reply.send(result);
            }
            Ok(Command::HostChatSubmissions(ids, reply)) => {
                let _ = reply.send(crate::repo::host_chat_submission::for_ids(
                    &state.conn,
                    &ids,
                ));
            }
            Ok(Command::TombstonedRuns(ids, reply)) => {
                let _ = reply.send(crate::repo::host_chat_submission::tombstoned_runs(
                    &state.conn,
                    &ids,
                ));
            }
            Ok(Command::HostInputReceiptsForRun(run_id, reply)) => {
                let _ = reply.send(crate::repo::host_input_receipt::for_run(
                    &state.conn,
                    &run_id,
                ));
            }
            Ok(Command::CompareAndSwapRunContextRestoreState(
                run_id,
                expected,
                retry,
                restorable,
                reply,
            )) => {
                let result = crate::repo::run_context::compare_and_swap_restore_state(
                    &state.conn,
                    &run_id,
                    &expected,
                    &retry,
                    restorable,
                );
                let _ = reply.send(result);
            }
            Ok(Command::InvalidateRunContext(run_id, reply)) => {
                let _ = reply.send(crate::repo::run_context::invalidate(&state.conn, &run_id));
            }
            Ok(Command::Memory(mutation, reply)) => {
                let result = crate::repo::memory::append(&state.conn, &mutation);
                let _ = reply.send(result);
            }
            Ok(Command::RecordImprovementCandidate(
                project,
                candidate,
                policy,
                observation,
                reply,
            )) => {
                let result = match observation {
                    Some(key) => crate::improvement::record_observation(
                        &state.conn,
                        &project,
                        &candidate,
                        policy,
                        &key,
                    ),
                    None => crate::improvement::record(&state.conn, &project, &candidate, policy),
                };
                let _ = reply.send(result);
            }
            Ok(Command::SaveIssueDraft(draft, reply)) => {
                let _ = reply.send(crate::issue_submissions::save_draft(
                    &state.conn,
                    &draft.0,
                    &draft.1,
                    draft.2.as_ref(),
                ));
            }
            Ok(Command::ClaimIssue(request, reply)) => {
                let claimed = with_full_intent_commit(&mut state, false, |state| {
                    crate::issue_submissions::claim(&state.conn, &request)
                })
                .map_err(IntentCommitError::into_write_error);
                let _ = reply.send(claimed);
            }
            Ok(Command::FinishIssue(request, reply)) => {
                let _ = reply.send(crate::issue_submissions::finish(&state.conn, &request));
            }
            Ok(Command::ResolveIssue(request, reply)) => {
                let _ = reply.send(crate::issue_submissions::resolve(&state.conn, &request));
            }
            Ok(Command::SetImprovementStatus(id, status, reply)) => {
                let result = crate::improvement::set_status(&state.conn, &id, status);
                let _ = reply.send(result);
            }
            Ok(Command::AttachImprovementDraft(id, draft_path, reply)) => {
                let result = crate::improvement::attach_draft(&state.conn, &id, &draft_path);
                let _ = reply.send(result);
            }
            Ok(Command::UpdateMemory(id, expected, op, reply)) => {
                let result = crate::management::update_memory(&state.conn, &id, expected, op);
                let _ = reply.send(result);
            }
            Ok(Command::UpdateImprovement(id, expected, update, reply)) => {
                let result =
                    crate::management::update_improvement(&state.conn, &id, expected, &update);
                let _ = reply.send(result);
            }
            Ok(Command::TaskQueue(mutation, reply)) => {
                let result = crate::task_queue::apply(&state.conn, &mutation);
                let _ = reply.send(result);
            }
            Ok(Command::Reconcile(reply)) => {
                let _ = reply.send(projection::reconcile(&state.conn));
            }
            Ok(Command::SaveResumeIntent(record, expected, reply)) => {
                let result = with_full_intent_commit(&mut state, true, |state| {
                    crate::resume_intent::save(&state.conn, &record, expected.as_deref())
                });
                let _ = reply.send(result);
            }
            Ok(Command::SaveLiveResumeIntent(record, terminal, reply)) => {
                let result = with_full_intent_commit(&mut state, true, |state| {
                    crate::resume_intent::save_live(&state.conn, &record, terminal)
                });
                let _ = reply.send(result);
            }
            Ok(Command::RetireResumeIntent(record, reply)) => {
                let result = with_full_intent_commit(&mut state, true, |state| {
                    crate::resume_intent::retire(&state.conn, &record)
                });
                let _ = reply.send(result);
            }
            Ok(Command::StopUnregisteredResumeIntent(record, reply)) => {
                let result = with_full_intent_commit(&mut state, true, |state| {
                    crate::resume_intent::stop_unregistered(&state.conn, &record)
                });
                let _ = reply.send(result);
            }
            Ok(Command::Recovery(command, reply)) => {
                let qualified = preceding_seal_barrier.as_ref().filter(|permit| matches!(&command, crate::recovery::Write::Restart {
                    mutation: crate::recovery::restart::RestartMutation::SealCleanStop { commit, .. },
                    ..
                } if commit.same_attempt(permit)));
                let result =
                    crate::recovery::write_after_barrier(&state.conn, command, qualified.is_some());
                // This seal is the final transaction of this writer. This is
                // true even if its ACK was lost; the owner reads back from DB.
                if qualified.is_some_and(|permit| permit.committed()) {
                    break Some((reply, result));
                }
                let _ = reply.send(result);
            }
            Ok(Command::Barrier(permit, reply)) => {
                let result = flush_usage(&mut state).and_then(|()| {
                    let (busy, frames, synced): (i64, i64, i64) =
                        state
                            .conn
                            .query_row("PRAGMA wal_checkpoint(FULL)", [], |row| {
                                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                            })?;
                    if busy != 0 || frames != synced {
                        return Err(StorageError::Io(
                            "writer barrier WAL flush incomplete".into(),
                        ));
                    }
                    Ok(())
                });
                let success = result.is_ok();
                if reply.send(result).is_ok() && success {
                    seal_barrier = permit;
                }
            }
            Ok(Command::FlushUsage(reply)) => {
                let result = flush_usage(&mut state);
                let _ = reply.send(result);
            }
            Ok(Command::Checkpoint(reply)) => {
                let result = maintenance(&mut state);
                let _ = reply.send(result);
            }
            Ok(Command::Lane(job) | Command::PullRequest(job)) => {
                job(&state.conn);
            }
            Ok(Command::Statistics(reply)) => {
                let _ = reply.send(Ok(state.statistics.clone()));
            }
            Ok(Command::ReclaimStep(budget, reply)) => {
                let result = crate::repo::thread_retention::reclaim::reclaim_step_rotating(
                    &state.conn,
                    budget,
                    state.reclaim_after.as_deref(),
                )
                .map(|(progress, cursor)| {
                    if cursor.is_some() {
                        state.reclaim_after = cursor;
                    }
                    progress
                });
                // Deleted rows invalidate the cached event totals.
                state.accounting = state.accounting.invalidated();
                let _ = reply.send(result);
            }
            Ok(Command::ReclaimMarkFiles(family, outcome, reply)) => {
                let _ = reply.send(crate::repo::thread_retention::reclaim::mark_files(
                    &state.conn,
                    &family,
                    outcome,
                ));
            }
            Ok(Command::RecordArtifactRef(artifact_ref, reply)) => {
                let result = crate::repo::artifact_refs::insert_refs(&state.conn, &[artifact_ref]);
                let _ = reply.send(result);
            }
            Ok(Command::RemoveArtifactRefs(artifact_ids, reply)) => {
                let _ = reply.send(crate::repo::artifact_refs::delete_refs(
                    &state.conn,
                    &artifact_ids,
                ));
            }
            Ok(Command::RetainToolBodies(leases, request, fence, reply)) => {
                let _ = reply.send(tool_body_retention::retain(
                    &mut state,
                    &leases,
                    &request,
                    fence.as_ref(),
                ));
            }
            Ok(Command::ConfirmRetentionOnline(leases, request, budget, fence, reply)) => {
                let result = (|| {
                    leases.validate_archive_identity(
                        &state.config.db_path,
                        std::path::Path::new(&request.binding.ownership_root),
                    )?;
                    ledger_clock.write(|| {
                        crate::repo::thread_retention::online::confirm(
                            &state.conn,
                            &request,
                            budget,
                            fence.as_ref(),
                        )
                    })
                })();
                let _ = reply.send(result);
            }
            Ok(Command::EnsureRetentionBinding(leases, binding, now, reply)) => {
                let result = (|| {
                    leases.validate_archive_identity(
                        &state.config.db_path,
                        std::path::Path::new(&binding.ownership_root),
                    )?;
                    let tx = state.conn.unchecked_transaction()?;
                    if let Some(row) = crate::repo::thread_retention::binding(&tx)?
                        && (row.ownership_root != binding.ownership_root
                            || row.sidebar_path != binding.sidebar_path)
                    {
                        return Err(StorageError::Serialization(
                            "retention binding mismatch".into(),
                        ));
                    }
                    tx.execute("INSERT OR IGNORE INTO retention_binding(id, ownership_root, sidebar_path, bound_at_ns) VALUES(1, ?1, ?2, ?3)", rusqlite::params![binding.ownership_root, binding.sidebar_path, now])?;
                    tx.commit()?;
                    Ok(())
                })();
                let _ = reply.send(result);
            }
            Ok(Command::RetentionBackfillStep(rows, reply)) => {
                let result = crate::migrations::backfill::backfill_step(&state.conn, rows);
                state.accounting = state.accounting.invalidated();
                let _ = reply.send(result);
            }
            Ok(Command::DiagnosticCleanupStatus(scope, reply)) => {
                let _ = reply.send(diagnostic::status(&state, scope));
            }
            Ok(Command::CleanupDiagnosticBatch(scope, cursor, through, reply)) => {
                let _ = reply.send(diagnostic::cleanup_batch(
                    &mut state, scope, cursor, through,
                ));
            }
            Ok(Command::ReclaimDiagnosticSpace(pages, reply)) => {
                let _ = reply.send(diagnostic::reclaim_step(&mut state, pages));
                notify_index_capacity(&mut state);
            }
            Ok(Command::AdminAudit(write, reply)) => {
                #[cfg(feature = "test-support")]
                let reply = if let (Some(observe), crate::admin_audit::AuditWrite::Accept(entry)) =
                    (&clean_stop_observer, &write)
                {
                    let observe = observe.clone();
                    let id = entry.key.operation_id.clone();
                    Box::new(move |result| {
                        observe(CleanStopWriterStep::BeforeAcceptAck(id));
                        reply(result);
                    }) as crate::admin_audit::AuditReplyCallback
                } else {
                    reply
                };
                super::admin_audit::run(&state.conn, write, reply);
            }
            Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                super::index::release_owner_on_shutdown(&mut state.index, &state.conn);
                if let Err(error) = flush_usage(&mut state) {
                    tracing::warn!(error = %error, "storage final usage flush failed");
                }
                break None;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if ordinary {
            state.index.note_command();
        }
        // Do not interpose periodic writes between the Barrier ACK and a
        // seal. The drain owner is responsible for sending the seal or closing
        // the writer; the next command other than a read-only extractor
        // completion consumes this qualification.
        if seal_barrier.is_none() {
            run_due_work(&mut state, idle);
        }
    };

    // Drop queued commands and unblock any extractor completion send before
    // joining its read-only connection. After a seal, no further transactions run.
    drop(rx);
    super::index::join_extractor(&mut state.index);
    checkpoint_on_close(&state.conn);
    if let Err((_conn, error)) = state.conn.close() {
        tracing::warn!(%error, "storage writer connection close failed");
    }
    // The clean-stop owner opens a reader to verify the seal after this reply.
    if let Some((reply, result)) = seal_reply {
        let _ = reply.send(result);
    }
}

fn checkpoint_on_close(conn: &Connection) {
    // External readers can still pin the WAL. Do not wait on them or change
    // the shutdown result; SQLite keeps the WAL intact when it cannot truncate.
    let status = conn.busy_timeout(Duration::ZERO).and_then(|()| {
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            row.get::<_, i64>(0)
        })
    });
    match status {
        Ok(0) => {}
        Ok(_) => tracing::warn!("storage final WAL checkpoint busy; WAL was not truncated"),
        Err(error) => tracing::warn!(%error, "storage final WAL checkpoint failed"),
    }
}

fn notify_index_capacity(state: &mut WriterState) {
    super::index::on_capacity_change(&mut state.index, &state.conn, &state.config);
}

fn save_thread_start(
    conn: &Connection,
    start: &crate::thread_start::ThreadStartState,
) -> Result<bool, StorageError> {
    let transaction = conn.unchecked_transaction()?;
    let inserted = crate::repo::thread_start::save(&transaction, start)?;
    transaction.commit()?;
    Ok(inserted)
}

/// The snapshot and its thread binding commit together.
fn upsert_run_context(
    conn: &Connection,
    record: &crate::RunContextRecord,
) -> Result<crate::RunContextReceipt, StorageError> {
    let transaction = immediate_transaction(conn)?;
    let receipt = crate::repo::run_context::upsert(&transaction, record)?;
    transaction.commit()?;
    Ok(receipt)
}

fn merge_usage(pending: &mut HashMap<BucketKey, UsageBucket>, buckets: Vec<UsageBucket>) {
    for bucket in buckets {
        pending
            .entry(bucket.key.clone())
            .and_modify(|current| {
                macro_rules! add {
                    ($field:ident) => {
                        current.$field = current.$field.saturating_add(bucket.$field)
                    };
                }
                add!(input_tokens);
                add!(output_tokens);
                add!(cache_read_tokens);
                add!(cache_write_tokens);
                add!(cache_hits);
                add!(cache_misses);
                add!(request_count);
            })
            .or_insert(bucket);
    }
}

fn run_due_work(state: &mut WriterState, idle: bool) {
    let now = Instant::now();
    if (state.pending.len() >= state.config.flush_max_pending
        || (now >= state.next_flush_at && !state.pending.is_empty()))
        && let Err(error) = flush_usage(state)
    {
        tracing::warn!(error = %error, "storage usage flush failed");
    }
    if now >= state.next_flush_at {
        state.next_flush_at = now + state.config.flush_interval;
    }
    if now >= state.next_checkpoint_at {
        if let Err(error) = maintenance(state) {
            tracing::warn!(error = %error, "storage maintenance failed");
        }
        state.next_checkpoint_at = now + state.config.checkpoint_interval;
    }
    super::index::run_due(&mut state.index, &state.conn, &state.config, idle);
}

/// Maintenance scans one bounded diagnostic batch, then reclaims a bounded
/// page budget and checks storage limits against the resulting file sizes.
fn maintenance(state: &mut WriterState) -> Result<(), StorageError> {
    let now = std::time::SystemTime::now();
    let mut removed = diagnostic::retain_recent(state, now)? + retain_thread_starts(state, now)?;
    if state.config.retain_terminal_task_progress {
        let summary =
            crate::maintenance::retention::tick(&state.conn, &mut state.task_progress_cursor)?;
        if summary.event_count > 0 {
            state.accounting = state.accounting.invalidated();
            removed += summary.event_count;
            tracing::info!(
                events_removed = summary.event_count,
                bytes_removed = summary.payload_bytes,
                "equivalent terminal task progress removed"
            );
        }
    }
    removed += retain_observation_events(state, now)?;
    match crate::maintenance::archive_purge::tick(&state.conn) {
        Ok(progress) => removed += progress.rows as u64,
        Err(error) => tracing::warn!(error = %error, "archived thread index purge failed"),
    }
    removed += collect_content_blobs(state);
    roll_up_usage(state, now)?;
    let mut vacuum_config = state.config.clone();
    if removed > 0 || state.reclaim_wal_pending {
        vacuum_config.vacuum_freelist_threshold_pages = 1;
    }
    run_budgeted_vacuum(&state.conn, &vacuum_config)?;
    if removed > 0 || state.reclaim_wal_pending {
        diagnostic::reclaim_wal(state)?;
    }
    checkpoint(state)?;
    notify_index_capacity(state);
    check_temp(state)?;
    state.statistics.maintenance_runs = state.statistics.maintenance_runs.saturating_add(1);
    Ok(())
}

/// One bounded step of the content blob collector. It runs on every tick, whether or
/// not a retention job or the archive purge exists: the blobs it collects are freed by
/// rewrites, not only by deletions. With nothing queued it only reads. A failure is
/// logged and retried on the next tick; it never stops the rest of the tick.
fn collect_content_blobs(state: &WriterState) -> u64 {
    match crate::repo::content_blobs::gc_step(&state.conn) {
        Ok(progress) => {
            if progress.deleted > 0 || progress.registered_oversized > 0 {
                tracing::debug!(
                    deleted = progress.deleted,
                    deleted_bytes = progress.deleted_bytes,
                    oversized = progress.registered_oversized,
                    "content blobs collected"
                );
            }
            progress.deleted as u64
        }
        Err(error) => {
            tracing::warn!(error = %error, "content blob collection failed");
            0
        }
    }
}

/// Delete one bounded batch of observational events: leftover
/// `SubscriberLagged` / `RunProgress` rows and expired provider observations.
fn retain_observation_events(
    state: &mut WriterState,
    now: std::time::SystemTime,
) -> Result<u64, StorageError> {
    let summary = crate::maintenance::retention_events::tick(
        &state.conn,
        &mut state.event_retention_cursor,
        crate::system_time_to_ns(now)?,
        state.config.provider_event_retention_days,
        crate::maintenance::retention_events::TIME_BUDGET,
    )?;
    if summary.event_count > 0 {
        state.accounting = state.accounting.invalidated();
        tracing::info!(
            events_removed = summary.event_count,
            bytes_removed = summary.payload_bytes,
            "observational event history removed"
        );
    }
    Ok(summary.event_count)
}

/// Fold one bounded batch of ledger rows older than the retention window into
/// daily totals. Older rows remain for the following ticks.
fn roll_up_usage(state: &WriterState, now: std::time::SystemTime) -> Result<usize, StorageError> {
    let days = state.config.usage_retention_days;
    if days == 0 {
        return Ok(0);
    }
    let window = std::time::Duration::from_secs(u64::from(days) * 86_400);
    let Some(cutoff) = now.checked_sub(window) else {
        return Ok(0);
    };
    let moved = crate::repo::usage::roll_up_before(&state.conn, crate::system_time_to_ns(cutoff)?)?;
    if moved > 0 {
        tracing::debug!(rows = moved, "usage ledger rolled up");
    }
    Ok(moved)
}

/// Delete one bounded batch of thread start states older than the retention window.
fn retain_thread_starts(
    state: &WriterState,
    now: std::time::SystemTime,
) -> Result<u64, StorageError> {
    let days = state.config.thread_start_retention_days;
    if days == 0 {
        return Ok(0);
    }
    let window = std::time::Duration::from_secs(u64::from(days) * 86_400);
    let Some(cutoff) = now.checked_sub(window) else {
        return Ok(0);
    };
    let removed =
        crate::repo::thread_start::delete_before(&state.conn, crate::system_time_to_ns(cutoff)?)?;
    Ok(removed as u64)
}

/// freelist が設定閾値以上のときだけ、設定 page budget 以内で incremental vacuum を実行し、
/// 回収前後の page 数を診断ログへ出力します。budget 0 は回収を無効化します。
fn run_budgeted_vacuum(conn: &Connection, config: &StorageConfig) -> Result<(), StorageError> {
    let threshold = config.vacuum_freelist_threshold_pages;
    let budget = config.vacuum_page_budget_per_tick;
    if budget == 0 {
        return Ok(());
    }
    let before = freelist_pages(conn)?;
    if before == 0 || before < threshold {
        return Ok(());
    }
    // rusqlite の ToSql は u64 未対応のため i64 へ飽和変換します。
    let pages = i64::try_from(budget.min(before)).unwrap_or(i64::MAX);
    diagnostic::vacuum_pages(conn, pages)?;
    let after = freelist_pages(conn)?;
    tracing::info!(
        freelist_before_pages = before,
        freelist_after_pages = after,
        pages_reclaimed = before.saturating_sub(after),
        page_budget = budget,
        "incremental vacuum completed"
    );
    Ok(())
}

fn freelist_pages(conn: &Connection) -> Result<u64, StorageError> {
    let count: i64 = conn.pragma_query_value(None, "freelist_count", |row| row.get(0))?;
    u64::try_from(count).map_err(|_| StorageError::OutOfRange("freelist_count"))
}

/// temp 副産物が `bytes >= threshold` で実際に存在するとき超過とみなします。
/// `bytes == 0` のとき閾値 0 で即警告とならないよう、存在を条件に含めます。
pub(super) fn temp_exceeded(bytes: u64, threshold: u64) -> bool {
    bytes > 0 && bytes >= threshold
}

/// temp 副産物の合計バイト数を測定し、閾値の超過/復帰遷移時のみ診断イベントを出力します。
fn check_temp(state: &mut WriterState) -> Result<(), StorageError> {
    let bytes = crate::db::temp_files_bytes(&state.config.db_path)?;
    let threshold = state.config.temp_warn_bytes;
    if temp_exceeded(bytes, threshold) {
        if !state.temp_warned {
            tracing::warn!(
                temp_bytes = bytes,
                threshold_bytes = threshold,
                "temp storage threshold exceeded"
            );
            state.temp_warned = true;
        }
    } else if state.temp_warned {
        tracing::info!(
            temp_bytes = bytes,
            threshold_bytes = threshold,
            "temp storage within threshold"
        );
        state.temp_warned = false;
    }
    Ok(())
}

/// 起動時の temp 容量検査結果を出力します。超過時のみ 1 回警告します。
pub(super) fn log_temp_state(temp_bytes: u64, threshold_bytes: u64, warned: bool) {
    if warned {
        tracing::warn!(
            temp_bytes,
            threshold_bytes,
            "temp storage threshold exceeded"
        );
    }
}

/// The operation owns its transaction (or implicit commit). Both PRAGMA
/// changes are outside that transaction, and no ACK is sent inside this scope.
fn with_full_intent_commit<T, E: From<StorageError>>(
    state: &mut WriterState,
    flush_pending_usage: bool,
    operation: impl FnOnce(&WriterState) -> Result<T, E>,
) -> Result<T, IntentCommitError<E>> {
    let previous: i64 = state
        .conn
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .map_err(|error| IntentCommitError::Write(StorageError::from(error).into()))?;
    state
        .conn
        .pragma_update(None, "synchronous", "FULL")
        .map_err(|error| IntentCommitError::Write(StorageError::from(error).into()))?;
    let result = (|| {
        if flush_pending_usage {
            flush_usage(state).map_err(IntentCommitError::FlushUsage)?;
        }
        operation(state).map_err(IntentCommitError::Write)
    })();
    // Staying at FULL is safe. A restore failure cannot undo a commit or make
    // it safe to retry an already-consumed snapshot or intent.
    if let Err(error) = state.conn.pragma_update(None, "synchronous", previous) {
        tracing::warn!(%error, "resume intent writer retained FULL synchronous mode");
    }
    result
}

fn flush_usage(state: &mut WriterState) -> Result<(), StorageError> {
    if state.pending.is_empty() {
        return Ok(());
    }
    let buckets = state.pending.values().cloned().collect::<Vec<_>>();
    metrics::upsert_buckets(&state.conn, &buckets)?;
    state.pending.clear();
    state.statistics.usage_flushes = state.statistics.usage_flushes.saturating_add(1);
    state.statistics.usage_buckets_written = state
        .statistics
        .usage_buckets_written
        .saturating_add(buckets.len() as u64);
    tracing::debug!(bucket_count = buckets.len(), "usage flush");
    Ok(())
}

fn append_event_to_conn(
    state: &mut WriterState,
    session_id: &Option<String>,
    event: &Event,
) -> Result<(), StorageError> {
    // 同じセッション・日付の集計を保持し、ストリーム差分ごとの履歴再走査を避けます。
    let started = Instant::now();
    let result = event::append_event(
        &state.conn,
        session_id.as_deref(),
        event,
        &state.config.hard_limits,
        &mut state.accounting,
    )
    .map(|_| ());
    let elapsed = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    state.statistics.append_total_micros =
        state.statistics.append_total_micros.saturating_add(elapsed);
    state.statistics.max_append_micros = state.statistics.max_append_micros.max(elapsed);
    if result.is_ok() {
        state.statistics.events_written = state.statistics.events_written.saturating_add(1);
        state.statistics.event_payload_bytes = state
            .statistics
            .event_payload_bytes
            .saturating_add(state.accounting.last_event_bytes);
    }
    result
}

fn record_event_failure<T>(state: &mut WriterState, result: &Result<T, StorageError>) {
    match result {
        Ok(_) => {}
        // A deleted run's late event is refused on purpose; it is not a write failure.
        Err(StorageError::Tombstoned { .. }) => {
            state.statistics.events_rejected_tombstoned = state
                .statistics
                .events_rejected_tombstoned
                .saturating_add(1);
        }
        Err(_) => {
            state.statistics.event_write_failures =
                state.statistics.event_write_failures.saturating_add(1);
        }
    }
}

fn checkpoint(state: &mut WriterState) -> Result<(), StorageError> {
    state.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE)")?;
    let mut sizes = file_sizes(&state.config.db_path)?;
    if sizes.wal > state.config.hard_limits.max_wal_bytes {
        tracing::warn!(
            wal_bytes = sizes.wal,
            max_bytes = state.config.hard_limits.max_wal_bytes,
            "WAL truncate"
        );
        diagnostic::reclaim_wal(state)?;
        sizes = file_sizes(&state.config.db_path)?;
    }
    refresh_size_state(state, sizes.total());
    Ok(())
}

fn refresh_size_state(state: &mut WriterState, total_bytes: u64) {
    let over_limit = total_bytes >= state.config.hard_limits.max_db_bytes;
    let threshold =
        state.config.hard_limits.max_db_bytes as f64 * state.config.hard_limits.soft_warn_ratio;
    if over_limit {
        if !state.over_limit_warned {
            tracing::warn!(
                total_bytes,
                max_bytes = state.config.hard_limits.max_db_bytes,
                "database size limit exceeded; event writes continue"
            );
            state.over_limit_warned = true;
        }
        state.soft_warned = false;
    } else {
        state.over_limit_warned = false;
        if total_bytes as f64 >= threshold {
            if !state.soft_warned {
                tracing::warn!(
                    total_bytes,
                    max_bytes = state.config.hard_limits.max_db_bytes,
                    "storage soft limit"
                );
                state.soft_warned = true;
            }
        } else {
            state.soft_warned = false;
        }
    }
}

pub(super) fn log_size_state(total: u64, limits: &HardLimits, over_limit: bool) {
    if over_limit {
        tracing::warn!(
            total_bytes = total,
            max_bytes = limits.max_db_bytes,
            "database size limit exceeded; event writes continue"
        );
    } else if total as f64 >= limits.max_db_bytes as f64 * limits.soft_warn_ratio {
        tracing::warn!(
            total_bytes = total,
            max_bytes = limits.max_db_bytes,
            "storage soft limit"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<String>>);

    impl std::io::Write for LogBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("log buffer lock")
                .push_str(&String::from_utf8_lossy(buf));
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for LogBuffer {
        type Writer = LogBuffer;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    pub(super) fn capture_logs(action: impl FnOnce()) -> String {
        let buffer = LogBuffer::default();
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(writer)
            .with_ansi(false)
            .without_time()
            .finish();
        tracing::subscriber::with_default(subscriber, action);
        buffer.0.lock().expect("log buffer lock").clone()
    }

    fn freelist_pages(conn: &Connection) -> u64 {
        let count: i64 = conn
            .pragma_query_value(None, "freelist_count", |row| row.get(0))
            .expect("freelist_count must read");
        u64::try_from(count).expect("freelist_count is never negative")
    }

    fn grow_freelist(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE filler (x BLOB);
             INSERT INTO filler VALUES (zeroblob(32768)),
              (zeroblob(32768)), (zeroblob(32768)), (zeroblob(32768)),
              (zeroblob(32768)), (zeroblob(32768)), (zeroblob(32768)), (zeroblob(32768));
             DROP TABLE filler;",
        )
        .expect("freelist fixture must run");
    }

    #[test]
    fn budgeted_vacuum_reclaims_freelist_within_budget_per_tick() {
        // Given: freelist を持つ in-memory incremental DB と page budget 2 の設定
        let conn = Connection::open_in_memory().expect("in-memory DB must open");
        conn.pragma_update(None, "auto_vacuum", 2)
            .expect("auto_vacuum must enable");
        grow_freelist(&conn);
        let before = freelist_pages(&conn);
        assert!(before > 4, "freelist fixture too small: {before}");
        let config = StorageConfig {
            vacuum_freelist_threshold_pages: 1,
            vacuum_page_budget_per_tick: 2,
            ..Default::default()
        };

        // When: 1 tick 分の budgeted vacuum を実行する
        run_budgeted_vacuum(&conn, &config).expect("vacuum must run");

        // Then: budget 以内で段階的に回収される
        let after = freelist_pages(&conn);
        assert!(after < before, "freelist must shrink: {before} -> {after}");
        assert!(before - after <= 2, "reclaim must respect budget");
    }

    #[test]
    fn budgeted_vacuum_is_idle_below_freelist_threshold() {
        // Given: threshold 未満の freelist を持つ DB
        let conn = Connection::open_in_memory().expect("in-memory DB must open");
        conn.pragma_update(None, "auto_vacuum", 2)
            .expect("auto_vacuum must enable");
        grow_freelist(&conn);
        let before = freelist_pages(&conn);
        let config = StorageConfig {
            vacuum_freelist_threshold_pages: before + 1,
            ..Default::default()
        };

        // When: 2 tick 連続でメンテナンスを試みる
        run_budgeted_vacuum(&conn, &config).expect("vacuum must be a no-op");
        run_budgeted_vacuum(&conn, &config).expect("vacuum must be a no-op");

        // Then: freelist は一切回収されない
        assert_eq!(freelist_pages(&conn), before);
    }

    #[test]
    fn budgeted_vacuum_with_zero_budget_is_disabled() {
        // Given: budget 0(無効化)の設定と freelist
        let conn = Connection::open_in_memory().expect("in-memory DB must open");
        conn.pragma_update(None, "auto_vacuum", 2)
            .expect("auto_vacuum must enable");
        grow_freelist(&conn);
        let before = freelist_pages(&conn);
        let config = StorageConfig {
            vacuum_freelist_threshold_pages: 1,
            vacuum_page_budget_per_tick: 0,
            ..Default::default()
        };

        // When: メンテナンスを試みる
        run_budgeted_vacuum(&conn, &config).expect("disabled vacuum must be a no-op");

        // Then: freelist は変化しない
        assert_eq!(freelist_pages(&conn), before);
    }

    fn temp_state(db_path: std::path::PathBuf, temp_warn_bytes: u64) -> WriterState {
        let conn = Connection::open_in_memory().expect("in-memory DB must open");
        let config = StorageConfig {
            db_path,
            temp_warn_bytes,
            ..Default::default()
        };
        let now = Instant::now();
        WriterState {
            conn,
            accounting: event::EventAccounting::default(),
            statistics: StorageStatistics::default(),
            temp_warned: false,
            next_flush_at: now,
            next_checkpoint_at: now,
            config,
            pending: HashMap::new(),
            soft_warned: false,
            over_limit_warned: false,
            diagnostic_cursor: None,
            reclaim_wal_pending: false,
            reclaim_after: None,
            index: crate::writer::index::IndexJob::inert(),
            task_progress_cursor: Default::default(),
            event_retention_cursor: Default::default(),
        }
    }

    #[test]
    fn full_intent_commit_restores_normal_after_commit_and_rollback() {
        let mut state = temp_state("unused.db".into(), 0);
        state.conn = crate::Database::open_in_memory().unwrap().conn;
        let synchronous = |conn: &Connection| -> i64 {
            conn.pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap()
        };
        assert_eq!(synchronous(&state.conn), 1);
        for fail in [false, true] {
            let row = crate::resume_intent::ResumeIntentRecord {
                run_id: format!("run-{fail}"),
                incarnation: "test".into(),
                payload: "{}".into(),
            };
            let refusal = || StorageError::Serialization("test rollback".into());
            let result = with_full_intent_commit(&mut state, true, |state| {
                let tx = immediate_transaction(&state.conn)?;
                assert_eq!(synchronous(&tx), 2);
                crate::resume_intent::save(&tx, &row, None)?;
                if fail {
                    return Err(refusal());
                }
                tx.commit()?;
                Ok(())
            });
            assert_eq!(
                result,
                if fail {
                    Err(IntentCommitError::Write(refusal()))
                } else {
                    Ok(())
                }
            );
            assert_eq!(synchronous(&state.conn), 1);
            let exists: bool = state
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM resume_intents WHERE run_id = ?1)",
                    [&row.run_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, !fail);
        }
    }

    #[test]
    fn temp_check_warns_once_per_threshold_transition() {
        // Given: threshold(10)超過の journal 副産物を持つ DB パス
        let temp_dir = tempfile::tempdir().expect("temporary directory must be created");
        let db_path = temp_dir.path().join("t.db");
        std::fs::File::create(db::suffixed_path(&db_path, "-journal"))
            .expect("journal must be created")
            .set_len(64)
            .expect("journal size must be set");
        let mut state = temp_state(db_path.clone(), 10);

        // When: 超過状態のまま 2 tick 評価する
        let logs = capture_logs(|| {
            check_temp(&mut state).expect("temp check");
            check_temp(&mut state).expect("temp check");
        });
        assert_eq!(
            logs.matches("temp storage threshold exceeded").count(),
            1,
            "warning must fire once while exceeded: {logs}"
        );

        // When: 閾値未満へ復帰する
        std::fs::remove_file(db::suffixed_path(&db_path, "-journal"))
            .expect("journal must be removed");
        let logs = capture_logs(|| {
            check_temp(&mut state).expect("temp check");
            check_temp(&mut state).expect("temp check");
        });
        // Then: 復帰 1 回だけ通知され、警告は再発しない
        assert!(!logs.contains("temp storage threshold exceeded"));
        assert_eq!(logs.matches("temp storage within threshold").count(), 1);

        // When: 再超過する
        std::fs::File::create(db::suffixed_path(&db_path, "-journal"))
            .expect("journal must be created")
            .set_len(64)
            .expect("journal size must be set");
        let logs = capture_logs(|| {
            check_temp(&mut state).expect("temp check");
        });
        // Then: 新しい遷移として 1 回だけ警告される
        assert_eq!(logs.matches("temp storage threshold exceeded").count(), 1);
    }

    #[test]
    fn size_check_warns_once_per_transition() {
        // Given: a 1000-byte database limit
        let mut state = temp_state(std::path::PathBuf::from("unused.db"), 0);
        state.config.hard_limits.max_db_bytes = 1000;

        // When: the size stays over the limit for two ticks
        let logs = capture_logs(|| {
            refresh_size_state(&mut state, 1500);
            refresh_size_state(&mut state, 2000);
        });
        // Then: one warning is logged
        assert_eq!(
            logs.matches("database size limit exceeded").count(),
            1,
            "{logs}"
        );

        // When: it drops below the limit and exceeds it again
        refresh_size_state(&mut state, 100);
        let logs = capture_logs(|| refresh_size_state(&mut state, 1500));
        // Then: the new transition warns once more
        assert_eq!(
            logs.matches("database size limit exceeded").count(),
            1,
            "{logs}"
        );
    }

    #[test]
    fn temp_check_is_silent_below_threshold() {
        // Given: threshold 未満の journal 副産物
        let temp_dir = tempfile::tempdir().expect("temporary directory must be created");
        let db_path = temp_dir.path().join("t.db");
        std::fs::File::create(db::suffixed_path(&db_path, "-journal"))
            .expect("journal must be created")
            .set_len(5)
            .expect("journal size must be set");
        let mut state = temp_state(db_path, 10_000);

        // When: 2 tick 評価する
        let logs = capture_logs(|| {
            check_temp(&mut state).expect("temp check");
            check_temp(&mut state).expect("temp check");
        });

        // Then: 警告も復帰通知も出ない
        assert!(!logs.contains("temp storage threshold exceeded"));
        assert!(!logs.contains("temp storage within threshold"));
    }
}
