//! The group record an Evaluator launch writes (`group.json`) and the monitor
//! of the groups this process launched.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::output;

pub(crate) const GROUPS_DIR: &str = ".groups";
pub(crate) const GROUP_FILE: &str = "group.json";
pub(crate) const OVERLAY_FILE: &str = "candidate.toml";
/// The version of `group.json` this build writes and reads.
pub(crate) const GROUP_SCHEMA: u64 = 1;

const fn current_schema() -> u64 {
    GROUP_SCHEMA
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    Target,
    Regression,
}

impl Purpose {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::Regression => "regression",
        }
    }
}

/// How an evaluation process ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    /// Why the process could not be started or waited for.
    pub error: Option<String>,
    pub finished_at: String,
}

impl ProcessExit {
    pub(crate) fn now(code: Option<i32>, signal: Option<i32>, error: Option<String>) -> Self {
        Self {
            code,
            signal,
            error,
            finished_at: output::timestamp(SystemTime::now()),
        }
    }

    pub(crate) fn of(status: std::process::ExitStatus) -> Self {
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(windows)]
        let signal = None;
        Self::now(status.code(), signal, None)
    }

    pub fn succeeded(&self) -> bool {
        self.error.is_none() && self.code == Some(0)
    }

    pub fn describe(&self) -> String {
        match (&self.error, self.code, self.signal) {
            (Some(error), ..) => error.clone(),
            (None, Some(code), _) => format!("exit code {code}"),
            (None, None, Some(signal)) => format!("killed by signal {signal}"),
            (None, None, None) => "exited".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Member {
    pub thread_id: String,
    pub purpose: Purpose,
    pub repeat: u32,
    pub dir: PathBuf,
    pub pid: Option<u32>,
    pub stdout: PathBuf,
    pub stderr: PathBuf,
    pub exit: Option<ProcessExit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GroupRecord {
    #[serde(default = "current_schema")]
    pub schema: u64,
    pub id: String,
    /// The Evaluator run that started the group.
    pub run_id: String,
    pub started_at: String,
    pub candidate: PathBuf,
    pub members: Vec<Member>,
    pub finished_at: Option<String>,
    /// The run the completion notice reached, or why it reached none.
    pub notice: Option<String>,
}

impl GroupRecord {
    fn dir(&self) -> Option<&Path> {
        self.candidate.parent()
    }

    pub(crate) fn save(&self) {
        let Some(dir) = self.dir() else { return };
        if let Err(error) = output::write_json(&dir.join(GROUP_FILE), self) {
            tracing::warn!(%error, group = %self.id, "evaluation group record not saved");
        }
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What this process knows of one evaluation process it launched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessState {
    /// Launched by this process and not yet waited for.
    Running,
    Exited(ProcessExit),
}

/// A group this process launched, as of one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveGroup {
    /// The state of each member's process, in the group's member order.
    pub processes: Vec<ProcessState>,
    /// The notice outcome, once the group's completion notice was dealt with.
    pub notice: Option<String>,
}

/// Why a notice never reached the run when the host stopped first.
pub(crate) const HOST_STOPPED: &str = "evaluation host stopped; notice retained in report";

/// What `GroupRecord::notice` says when the completion notice reached `run`.
pub(crate) fn delivered_notice(run: &str) -> String {
    format!("notice delivered to {run}")
}

/// What `GroupRecord::notice` says when the completion notice reached nobody.
pub(crate) fn undelivered_notice(reason: &str) -> String {
    format!("notice not delivered ({reason}); eval_report shows the result")
}

/// A recorded notice outcome, taken apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeOutcome {
    Delivered {
        run: String,
    },
    HostStopped,
    NotDelivered {
        reason: String,
    },
    /// Neither of the two sentences the Evaluator writes.
    Unrecognized {
        text: String,
    },
}

/// Take a recorded notice outcome apart; what is not one of the two sentences
/// the Evaluator writes is `Unrecognized`, never guessed at.
pub fn parse_notice(text: &str) -> NoticeOutcome {
    const DELIVERED: &str = "notice delivered to ";
    const NOT_DELIVERED: &str = "notice not delivered (";
    const NOT_DELIVERED_END: &str = "); eval_report shows the result";
    let unrecognized = || NoticeOutcome::Unrecognized {
        text: text.to_owned(),
    };
    if let Some(run) = text.strip_prefix(DELIVERED) {
        return if run.is_empty() {
            unrecognized()
        } else {
            NoticeOutcome::Delivered {
                run: run.to_owned(),
            }
        };
    }
    match text
        .strip_prefix(NOT_DELIVERED)
        .and_then(|rest| rest.strip_suffix(NOT_DELIVERED_END))
    {
        Some(HOST_STOPPED) => NoticeOutcome::HostStopped,
        Some(reason) => NoticeOutcome::NotDelivered {
            reason: reason.to_owned(),
        },
        None => unrecognized(),
    }
}

/// A read-only view of the groups this process launched. Only a process that
/// started an evaluation can say it is still running: the record on disk keeps
/// no exit for a process that is running and for one nobody saw end alike.
#[derive(Clone, Default)]
pub struct LaunchMonitor {
    live: Arc<Mutex<HashMap<String, Arc<Mutex<GroupRecord>>>>>,
}

impl LaunchMonitor {
    pub(crate) fn insert(&self, record: Arc<Mutex<GroupRecord>>) {
        let id = lock(&record).id.clone();
        lock(&self.live).insert(id, record);
    }

    /// Whether this process launched the group.
    pub fn launched(&self, group_id: &str) -> bool {
        lock(&self.live).contains_key(group_id)
    }

    /// What this process knows of a group it launched, copied in one step so
    /// the members' exits and the notice cannot disagree, or `None` for a group
    /// this process did not launch.
    pub fn live(&self, group_id: &str) -> Option<LiveGroup> {
        let record = lock(&self.live).get(group_id).cloned()?;
        let record = lock(&record);
        Some(LiveGroup {
            processes: record
                .members
                .iter()
                .map(|member| {
                    member
                        .exit
                        .clone()
                        .map_or(ProcessState::Running, ProcessState::Exited)
                })
                .collect(),
            notice: record.notice.clone(),
        })
    }

    /// Registers a group as launched by this process, every member's process running, for a test
    /// of another crate. The group's record on disk is the test's to write.
    #[cfg(any(test, feature = "test-support"))]
    pub fn launch_for_test(&self, id: &str, member_dirs: &[PathBuf]) -> LaunchedForTest {
        let record = GroupRecord {
            schema: GROUP_SCHEMA,
            id: id.to_owned(),
            run_id: "run-test".to_owned(),
            started_at: String::new(),
            candidate: PathBuf::new(),
            members: member_dirs
                .iter()
                .map(|dir| Member {
                    thread_id: String::new(),
                    purpose: Purpose::Target,
                    repeat: 1,
                    dir: dir.clone(),
                    pid: None,
                    stdout: PathBuf::new(),
                    stderr: PathBuf::new(),
                    exit: None,
                })
                .collect(),
            finished_at: None,
            notice: None,
        };
        let record = Arc::new(Mutex::new(record));
        self.insert(Arc::clone(&record));
        LaunchedForTest(record)
    }

    /// Output directories of the members still running.
    pub(crate) fn running_dirs(&self) -> HashSet<OsString> {
        lock(&self.live)
            .values()
            .flat_map(|record| {
                lock(record)
                    .members
                    .iter()
                    .filter(|member| member.exit.is_none())
                    .filter_map(|member| member.dir.file_name().map(OsStr::to_os_string))
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

/// What a test of another crate does to a group it registered with [`LaunchMonitor::launch_for_test`].
#[cfg(any(test, feature = "test-support"))]
pub struct LaunchedForTest(Arc<Mutex<GroupRecord>>);

#[cfg(any(test, feature = "test-support"))]
impl LaunchedForTest {
    /// The member's process ended, as its wait saw it.
    pub fn exit(&self, member: usize, code: i32) {
        lock(&self.0).members[member].exit = Some(ProcessExit {
            code: Some(code),
            signal: None,
            error: None,
            finished_at: "2026-10-20T00:01:00.000Z".to_owned(),
        });
    }

    /// The member's wait failed: nothing is known of the process.
    pub fn wait_failed(&self, member: usize) {
        lock(&self.0).members[member].exit = Some(ProcessExit {
            code: None,
            signal: None,
            error: Some("wait failed".to_owned()),
            finished_at: "2026-10-20T00:01:00.000Z".to_owned(),
        });
    }
}
