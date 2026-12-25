//! The measurement sheet: one private file of the person who allowed the measurement, outside
//! the credential store, the transcripts and the temporary directory. A record is appended
//! **before** each send (what was reserved) and **after** it (what came of it, including an
//! unknown outcome), and flushed to disk each time, so that a send whose result is lost is still
//! in the denominator. A record holds booleans, counts, durations and words of a closed set;
//! never text of a prompt or an answer, a credential, an address or a header.

use std::{
    fs::OpenOptions,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum SheetError {
    #[error("the sheet's directory {0} is not an absolute path to a directory of mode 0700")]
    NotPrivate(PathBuf),
    #[error("the sheet's directory {dir} is inside {forbidden}, which holds something else")]
    Inside { dir: PathBuf, forbidden: PathBuf },
    #[error("the sheet {0} exists already: a measurement is made once")]
    Exists(PathBuf),
    #[error("the sheet cannot be written: {0}")]
    Io(#[from] std::io::Error),
}

/// One line of the sheet. A record is made once per call and written at once, so the size of the
/// largest variant costs nothing worth an indirection of every field.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "record", rename_all = "snake_case")]
pub enum Record {
    /// The start: the question that allowed it and what was fixed.
    Start {
        question: String,
        fixture: &'static str,
        sdk_attempts: u32,
        native_attempts: u32,
        window_secs: u64,
        /// When the window began: the first official connection of the allowance (the login
        /// that was made for it included), in seconds since the epoch.
        began_unix_secs: u64,
        /// What was left of the window when the measurement was armed.
        remaining_secs: u64,
        repeat_permitted: bool,
        /// What an `allowed_warning` of the ordinary window did in this measurement: `stop` or
        /// `record` (the person's explicit choice).
        quota_warning: &'static str,
    },
    /// Written once, before anything is reserved: the host side of the launch was checked
    /// locally, and what was missing if anything was.
    Preflight {
        passed: bool,
        problem: Option<&'static str>,
    },
    /// Written before the send: what was reserved for it.
    Reserved {
        seq: u32,
        label: String,
        backend: &'static str,
        slots: u32,
        input_bytes: usize,
        output_limit: u64,
        attempts_left_after: u32,
        elapsed_ms: u64,
    },
    /// Written after the send: what came of it. `outcome` is `completed`, `failed`,
    /// `failed_not_sent` (the launch failed before any process of it existed, so nothing can
    /// have been sent; the attempt stays reserved) or `unknown`.
    Result {
        seq: u32,
        label: String,
        outcome: &'static str,
        stop: Option<String>,
        /// The kind of a failed call, a word of a closed set (never the error's text).
        failure_class: Option<&'static str>,
        /// The kind of the launch failure, when the call failed in its launch.
        launch_failure: Option<&'static str>,
        total_input: Option<u64>,
        cache_read: Option<u64>,
        cache_creation: Option<u64>,
        output: Option<u64>,
        first_delta_ms: Option<u64>,
        total_ms: Option<u64>,
        missing: Vec<&'static str>,
        /// Signals that did not arrive are listed as not observed, never as clear.
        not_observed: Vec<&'static str>,
        /// The call ran from `began_ms` to `ended_ms` of the measurement.
        began_ms: u64,
        ended_ms: u64,
        /// A refusal of the credential the host confirmed in this call: `final_401` (the call
        /// failed with it) or `retried_401` (the CLI told of a 401 and sent again).
        refusal: Option<&'static str>,
        /// The most resends the pinned CLI can have made after that refusal: a maximum, not a
        /// count (0 without a refusal).
        resends_max_expected: u32,
        /// What arrived at the service for this call. The host cannot see it: always null here;
        /// the stand-in's own count is the only count there is, and it is in the rehearsals.
        arrivals_observed: Option<u32>,
        /// What was observed of the call's signals, typed, as it arrived: an explicit `false`
        /// or 0 is a value, a field that did not arrive is null.
        observed: Box<crate::provider::claude_agent_sdk::measure::stop::Observed>,
    },
    /// The parallel pair. The times are the host's own: from the host's send to the host's
    /// receipt, so each includes the host's waiting; they say nothing of when the service
    /// processed either call, and no verdict rests on them.
    Parallel {
        host_a_began_ms: u64,
        host_a_ended_ms: u64,
        host_b_began_ms: u64,
        host_b_ended_ms: u64,
        host_overlap_ms: u64,
        /// Both calls came back.
        completed: bool,
        /// Whether A's own value appeared in A's answer; no answer text is retained.
        a_own_value_present: bool,
        /// Whether B's value appeared in A's answer; false when A did not complete.
        a_other_value_present: bool,
        /// Whether B's own value appeared in B's answer; no answer text is retained.
        b_own_value_present: bool,
        /// Whether A's value appeared in B's answer; false when B did not complete.
        b_other_value_present: bool,
        /// What A3 read of A's history (null when A3 did not come back): whether the read
        /// reached the previous request's line, whether it is more than the first request's
        /// input, and how many tokens it was short of that line.
        a_third_reaches_previous_line: Option<bool>,
        a_third_reads_past_first_entry: Option<bool>,
        a_third_short_by_previous: Option<u64>,
        /// The same for B3 and B's history.
        b_third_reaches_previous_line: Option<bool>,
        b_third_reads_past_first_entry: Option<bool>,
        b_third_short_by_previous: Option<u64>,
        /// Whether the two were processed together at the service: `unconfirmed` (sent, and no
        /// observation of the service's processing exists).
        upstream_overlap: &'static str,
    },
    /// Sessions were ended, and which of them were not confirmed gone.
    Reclaimed {
        when: &'static str,
        runs: usize,
        confirmed: bool,
        unconfirmed: Vec<String>,
    },
    /// The pair of first calls and what was judged of it.
    Pair {
        attempt: u32,
        judgeable: bool,
        reasons: Vec<String>,
        total_a: u64,
        total_b: u64,
        read_a1: u64,
        shared_hit_b1: u64,
    },
    /// One follow-up of a pair and what was judged of it.
    FollowUp {
        attempt: u32,
        side: &'static str,
        read: u64,
        short_by: u64,
        own_value_present: bool,
        other_value_present: bool,
    },
    /// What was not measured, and why.
    Unmeasured { what: &'static str, why: String },
    /// The end.
    End {
        reason: String,
        sent: u32,
        sdk_left: u32,
        native_left: u32,
        /// The refusals of the credential the host confirmed, and the most resends of the CLI
        /// they can have caused (a maximum, not a count).
        refusals_confirmed: u32,
        resends_max_expected: u32,
    },
}

pub struct Sheet {
    file: std::fs::File,
    path: PathBuf,
}

impl Sheet {
    /// Creates the sheet `name` in `dir`, which must be private (0700) and outside every path in
    /// `keep_out` (the credential store, the transcripts, the temporary directory).
    ///
    /// # Errors
    /// [`SheetError`].
    pub fn create(dir: &Path, name: &str, keep_out: &[&Path]) -> Result<Self, SheetError> {
        let meta = std::fs::metadata(dir).ok();
        let private = meta
            .as_ref()
            .is_some_and(|m| m.is_dir() && m.permissions().mode() & 0o777 == 0o700);
        if !dir.is_absolute() || !private {
            return Err(SheetError::NotPrivate(dir.to_path_buf()));
        }
        let real = std::fs::canonicalize(dir)?;
        for forbidden in keep_out {
            let forbidden_real =
                std::fs::canonicalize(forbidden).unwrap_or_else(|_| forbidden.to_path_buf());
            if real.starts_with(&forbidden_real) {
                return Err(SheetError::Inside {
                    dir: dir.to_path_buf(),
                    forbidden: forbidden.to_path_buf(),
                });
            }
        }
        let path = real.join(name);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    SheetError::Exists(path.clone())
                } else {
                    SheetError::Io(error)
                }
            })?;
        Ok(Self { file, path })
    }

    /// A sheet over a file the test chose (one that refuses writes, say).
    #[cfg(test)]
    pub(super) fn over(file: std::fs::File, path: PathBuf) -> Self {
        Self { file, path }
    }

    /// Appends `record` and makes it durable before returning.
    ///
    /// # Errors
    /// The sheet cannot be written: nothing is sent after that.
    pub fn append(&mut self, record: &Record) -> Result<(), SheetError> {
        let mut line = serde_json::to_vec(record).map_err(std::io::Error::other)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.sync_all()?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    // Given: a private directory
    // When: records are appended
    // Then: each is on disk as one JSON line at once, in order
    #[test]
    fn each_record_is_one_line_on_disk_when_append_returns() {
        let dir = private_dir();
        let mut sheet = Sheet::create(dir.path(), "m.jsonl", &[]).unwrap();
        sheet
            .append(&Record::Unmeasured {
                what: "parallel",
                why: "none".into(),
            })
            .unwrap();
        let text = std::fs::read_to_string(sheet.path()).unwrap();
        assert_eq!(text.lines().count(), 1);
        sheet
            .append(&Record::End {
                reason: "done".into(),
                sent: 1,
                sdk_left: 5,
                native_left: 0,
                refusals_confirmed: 0,
                resends_max_expected: 0,
            })
            .unwrap();
        let text = std::fs::read_to_string(sheet.path()).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["record"], "unmeasured");
        assert_eq!(lines[1]["record"], "end");
        assert_eq!(
            std::fs::metadata(sheet.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    // Given: a directory that is open to others, relative, inside a keep-out path, or a sheet
    //        that exists
    // Then: each is refused
    #[test]
    fn a_sheet_goes_only_to_a_private_directory_outside_what_holds_something_else() {
        let open = tempfile::tempdir().unwrap();
        std::fs::set_permissions(open.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            Sheet::create(open.path(), "m", &[]),
            Err(SheetError::NotPrivate(_))
        ));
        assert!(matches!(
            Sheet::create(Path::new("relative"), "m", &[]),
            Err(SheetError::NotPrivate(_))
        ));
        let outer = private_dir();
        let inner = outer.path().join("sheets");
        std::fs::create_dir(&inner).unwrap();
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            Sheet::create(&inner, "m", &[outer.path()]),
            Err(SheetError::Inside { .. })
        ));
        assert!(Sheet::create(&inner, "m", &[]).is_ok());
        assert!(matches!(
            Sheet::create(&inner, "m", &[]),
            Err(SheetError::Exists(_))
        ));
    }

    // Given: a result record
    // Then: it has no field that could hold the text of a prompt, an answer or a credential
    #[test]
    fn a_result_record_has_only_counts_times_and_closed_words() {
        let record = Record::Result {
            seq: 1,
            label: "A1".into(),
            outcome: "completed",
            stop: None,
            failure_class: None,
            launch_failure: None,
            total_input: Some(10),
            cache_read: Some(0),
            cache_creation: Some(10),
            output: Some(4),
            first_delta_ms: Some(5),
            total_ms: Some(9),
            missing: vec![],
            not_observed: vec!["overage"],
            began_ms: 1,
            ended_ms: 10,
            refusal: None,
            resends_max_expected: 0,
            arrivals_observed: None,
            observed: Box::default(),
        };
        let json = serde_json::to_value(&record).unwrap();
        let keys: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert!(
            !keys
                .iter()
                .any(|k| ["text", "answer", "prompt", "token", "header", "body"].contains(k)),
            "{keys:?}"
        );
    }
}
