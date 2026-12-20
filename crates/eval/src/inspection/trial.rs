//! One trial of a member, read from its directory: the outcome and diff it left, the tokens and the
//! conversation in its own database.
//!
//! A trial's database is written by the replay process until that process has closed it. Whether a
//! writer may still be there decides how the file is opened (see [`open_database`]); the reads
//! never create, write or remove a file.

use std::fs::File;

use event_bus::RequestPurpose;

use super::artifact::{self, Artifact, ArtifactProblem, Dir, FileState, ProblemKind};
use super::diff::{self, DiffSummary};
use super::record::ProcessState;
use super::transcript::{self, TranscriptCursor, TranscriptLimits, TranscriptPage};
use super::{
    DATABASE_JOURNAL, DATABASE_SHM, DATABASE_WAL, EvaluationInspector, RUNS_DIR, open_immutable,
    open_member_dir,
};
use crate::output::{self, Outcome};
use crate::report::{Report, RunSummary};

/// Bytes of `diff.patch` read to list its files.
const DIFF_BYTES: u64 = 8 * 1024 * 1024;

/// Which trial of which member of which group.
#[derive(Debug, Clone, Copy)]
pub struct TrialKey<'a> {
    pub group: &'a str,
    /// The member's output directory name.
    pub member: &'a str,
    pub label: &'a str,
    pub index: u32,
}

/// Whether anything may still be writing a trial's database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Writer {
    /// Something shows the replay closed its database: `outcome.json` is there, the replay left its
    /// closed marker, or its process ended and the end was seen (not merely failed to be waited for).
    Gone,
    Unknown,
}

/// How a trial's database was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    /// No writer, no side files to apply: the file as a fixed snapshot.
    Immutable,
    /// The side files are read as they are, whoever may be writing.
    Live,
}

pub(super) struct TrialDatabase {
    pub db: storage::Database,
    #[cfg_attr(not(test), allow(dead_code))]
    pub mode: OpenMode,
    /// Keeps the descriptor the path was pinned to until the database is dropped.
    _file: Option<File>,
}

/// What opening a trial's database came to.
pub(super) enum Access {
    Open(TrialDatabase),
    /// A writer may be there and its side files are not (yet) in a state that reads safely.
    NotYet,
}

/// A trial's directory and what is known of its writer.
struct Located {
    member_dir: Dir,
    trial: Artifact<Dir>,
    writer: Writer,
}

/// The files of a trial, each read on its own.
#[derive(Debug, Clone)]
pub struct TrialDetail {
    pub outcome: Artifact<Outcome>,
    pub diff: Artifact<DiffSummary>,
    /// This trial's line of the member's report; `Present(None)` when the report has no such line.
    pub reported: Artifact<Option<RunSummary>>,
}

impl EvaluationInspector {
    fn locate(&self, key: &TrialKey<'_>) -> Artifact<Located> {
        let root = present!(self.open_root());
        let group_dir = present!(super::open_group_dir(&root, key.group));
        let record = present!(self.load_record(&group_dir, key.group));
        let Some((position, member)) = record
            .members
            .iter()
            .enumerate()
            .take(self.limits.max_members)
            .find(|(_, member)| {
                member.dir.file_name().and_then(|n| n.to_str()) == Some(key.member)
            })
        else {
            return Artifact::Missing;
        };
        let live = self
            .monitor
            .as_ref()
            .and_then(|monitor| monitor.live(key.group))
            .filter(|live| live.processes.len() == record.members.len());
        let exit = match &live {
            Some(live) => match live.processes.get(position) {
                Some(ProcessState::Exited(exit)) => Some(exit.clone()),
                _ => None,
            },
            None => member.exit.clone(),
        };
        // A wait that failed says nothing about the process.
        let process_gone = exit.is_some_and(|exit| exit.error.is_none());
        let member_dir = present!(open_member_dir(&root, member));
        let trial = match member_dir.open_dir(RUNS_DIR) {
            Artifact::Present(runs) => runs.open_dir(&format!("{}-{}", key.label, key.index)),
            Artifact::Missing => Artifact::Missing,
            Artifact::Problem(problem) => Artifact::Problem(problem),
        };
        let writer = match &trial {
            Artifact::Present(dir) => {
                let there =
                    |name: &str| matches!(dir.file_ref(name).state, FileState::Present { .. });
                if process_gone
                    || there(output::OUTCOME_FILE)
                    || there(output::DATABASE_CLOSED_FILE)
                {
                    Writer::Gone
                } else {
                    Writer::Unknown
                }
            }
            _ => Writer::Unknown,
        };
        Artifact::Present(Located {
            member_dir,
            trial,
            writer,
        })
    }

    /// The outcome, the changed files and the report line of one trial.
    pub fn trial_detail(&self, key: &TrialKey<'_>) -> Artifact<TrialDetail> {
        let located = present!(self.locate(key));
        let (outcome, diff) = match &located.trial {
            Artifact::Present(dir) => (
                dir.read_json::<Outcome>(output::OUTCOME_FILE, self.limits.max_json_bytes),
                dir.read_text_head(output::DIFF_FILE, DIFF_BYTES)
                    .map(|text| diff::summarize(&text.text, text.truncated)),
            ),
            Artifact::Missing => (Artifact::Missing, Artifact::Missing),
            Artifact::Problem(problem) => (
                Artifact::Problem(problem.clone()),
                Artifact::Problem(problem.clone()),
            ),
        };
        let reported = located
            .member_dir
            .read_json::<Report>(output::REPORT_JSON_FILE, self.limits.max_json_bytes)
            .map(|report| {
                report
                    .runs
                    .into_iter()
                    .find(|run| run.label == key.label && run.index == key.index)
            });
        Artifact::Present(TrialDetail {
            outcome,
            diff,
            reported,
        })
    }

    /// The tokens a trial's agent has used so far: what `outcome.json` will say, without the
    /// requests the evaluation itself makes to simulate the user.
    pub fn trial_tokens(&self, key: &TrialKey<'_>) -> Artifact<u64> {
        let located = present!(self.locate(key));
        let dir = present!(located.trial);
        let database = match present!(self.open_database(&dir, located.writer)) {
            Access::Open(database) => database,
            Access::NotYet => return Artifact::Missing,
        };
        let path = dir.join(output::DATABASE_FILE);
        match database.db.usage_requests_between_limited(
            i64::MIN,
            i64::MAX,
            self.limits.max_database_rows,
        ) {
            Ok((_, true)) => Artifact::Problem(ArtifactProblem::new(
                ProblemKind::TooLarge,
                &path,
                "more usage rows than the reader's bound",
            )),
            Ok((rows, false)) => Artifact::Present(
                rows.iter()
                    .filter(|row| {
                        row.record.purpose.as_deref()
                            != Some(RequestPurpose::UserSimulation.as_str())
                    })
                    .fold(0_u64, |total, row| {
                        total
                            .saturating_add(row.record.input_tokens)
                            .saturating_add(row.record.output_tokens)
                    }),
            ),
            Err(error) => Artifact::Problem(database_problem(&path, &error)),
        }
    }

    /// One page of a trial's conversation; `Missing` while nothing can be read yet.
    pub fn trial_transcript(
        &self,
        key: &TrialKey<'_>,
        cursor: &TranscriptCursor,
        limits: &TranscriptLimits,
        mask: &dyn Fn(&str) -> String,
    ) -> Artifact<TranscriptPage> {
        let located = present!(self.locate(key));
        let dir = present!(located.trial);
        let database = match present!(self.open_database(&dir, located.writer)) {
            Access::Open(database) => database,
            Access::NotYet => return Artifact::Missing,
        };
        let path = dir.join(output::DATABASE_FILE);
        match transcript::read_page(&database.db, cursor, limits, mask) {
            Ok(page) => Artifact::Present(page),
            Err(error) => Artifact::Problem(database_problem(&path, &error)),
        }
    }

    /// Open a trial's database without changing any file.
    ///
    /// * Nothing writes it (`Writer::Gone`) and no side file holds changes: as an immutable snapshot.
    /// * The side files are there (a writer is there, or died without cleaning up): read through them
    ///   with [`storage::Database::open_live_read_only`], which creates nothing. When the replay is
    ///   known to be gone and a `-wal` with content has no `-shm` to read it through, the file cannot
    ///   be read without being changed, and is not read.
    /// * A writer may be there and the side files are not: not readable yet; the next read decides
    ///   again.
    pub(super) fn open_database(&self, dir: &Dir, writer: Writer) -> Artifact<Access> {
        let path = dir.join(output::DATABASE_FILE);
        let (file, _) = present!(dir.open_regular(output::DATABASE_FILE));
        let wal = dir.file_ref(DATABASE_WAL).state;
        let shm = dir.file_ref(DATABASE_SHM).state;
        let journal = dir.file_ref(DATABASE_JOURNAL).state;
        for (name, state) in [
            (DATABASE_WAL, &wal),
            (DATABASE_SHM, &shm),
            (DATABASE_JOURNAL, &journal),
        ] {
            if let FileState::Rejected(kind) = state {
                return Artifact::Problem(ArtifactProblem::new(
                    *kind,
                    &dir.join(name),
                    "cannot be checked",
                ));
            }
        }
        if matches!(journal, FileState::Present { bytes } if bytes > 0) {
            return Artifact::Problem(ArtifactProblem::new(
                ProblemKind::Io,
                &dir.join(DATABASE_JOURNAL),
                "holds changes of a rollback journal",
            ));
        }
        let wal_content = matches!(wal, FileState::Present { bytes } if bytes > 0);
        let wal_there = matches!(wal, FileState::Present { .. });
        let shm_there = matches!(shm, FileState::Present { .. });
        artifact::sync_point("opened_trial_database", &path);
        let opened = match (writer, wal_content, wal_there && shm_there) {
            (Writer::Gone, false, _) => {
                open_immutable(&file, &path).map(|db| (db, OpenMode::Immutable, Some(file)))
            }
            (Writer::Gone, true, true) | (Writer::Unknown, _, true) => {
                #[cfg(unix)]
                let live = storage::Database::open_live_read_only(
                    &dir.pinned_child(output::DATABASE_FILE),
                );
                #[cfg(windows)]
                let live =
                    super::open_verified(&file, &path, storage::Database::open_live_read_only);
                live.map(|db| (db, OpenMode::Live, None))
            }
            (Writer::Gone, true, false) => {
                return Artifact::Problem(ArtifactProblem::new(
                    ProblemKind::Io,
                    &path,
                    "has changes in a -wal that cannot be read without changing the files",
                ));
            }
            (Writer::Unknown, _, false) => return Artifact::Present(Access::NotYet),
        };
        match opened {
            Ok((db, mode, file)) => Artifact::Present(Access::Open(TrialDatabase {
                db,
                mode,
                _file: file,
            })),
            Err(error) => Artifact::Problem(database_problem(&path, &error)),
        }
    }
}

fn database_problem(path: &std::path::Path, error: &storage::StorageError) -> ArtifactProblem {
    use storage::FailureClass;
    let kind = match error.class() {
        FailureClass::SchemaUnsupported => ProblemKind::UnsupportedSchema,
        FailureClass::Corrupt => ProblemKind::Malformed,
        FailureClass::Permission => ProblemKind::PermissionDenied,
        FailureClass::Busy
        | FailureClass::CannotOpen
        | FailureClass::Limit
        | FailureClass::Other => ProblemKind::Io,
    };
    ArtifactProblem::new(kind, path, error.to_string())
}
