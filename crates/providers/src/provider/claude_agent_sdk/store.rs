//! The host's binding of a run to its SDK session, and the SDK's transcript copy it
//! protects (ADR 0048, decision 1; PR 1B-b1).
//!
//! The host's conversation is the record; the SDK transcript under `config/` is a copy
//! the host may resume from, never a command to replay a tool and never evidence of an
//! earlier permission. Each finished host step rewrites `binding.json` next to the
//! copy: which run, profile and account it belongs to, the SDK session, the versions
//! that wrote it, and the last position both sides agreed on, with a fingerprint of
//! each. A resume is allowed only when all of it still matches. Everything here is
//! pure file and string work, so every refusal is unit-testable.
//!
//! A record that cannot be matched is refused for that one run, with the reason and a
//! way out ([`Refusal`]); it never stops another run's record from loading.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::protocol::PROTOCOL_VERSION;

/// Raised whenever the file changes. A record of another format is refused, not
/// migrated (pre-v1 compatibility policy).
pub(super) const BINDING_FORMAT: u32 = 1;
const BINDING_FILE: &str = "binding.json";

/// Who wrote the session: a resume under any other version could change what the
/// SDK reads back, so it is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Versions {
    pub protocol: u32,
    pub sdk: String,
    pub claude_code: String,
    pub node: String,
}

impl Versions {
    pub(super) fn of(bundle: &super::bundle::BridgeBundle) -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            sdk: bundle.sdk_version().to_owned(),
            claude_code: bundle.claude_code_version().to_owned(),
            node: bundle.node_version().to_owned(),
        }
    }
}

/// The host's side of the agreement: how many conversation messages (without the
/// instructions) were confirmed, and a digest of their shapes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HostPosition {
    pub messages: usize,
    pub fingerprint: String,
}

/// The SDK's side: the distinct assistant messages its transcript holds and the last one.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(super) struct SdkPosition {
    pub assistant_messages: u64,
    pub last_assistant_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Binding {
    pub format: u32,
    pub run_id: String,
    pub profile: String,
    /// A non-secret identifier of the account the session ran under.
    pub account: String,
    pub session_id: String,
    pub versions: Versions,
    pub model: String,
    pub system_digest: String,
    pub catalog_digest: String,
    pub max_output_tokens: Option<u64>,
    pub effort: Option<String>,
    pub host: HostPosition,
    pub sdk: SdkPosition,
    /// Calls of the last assistant batch the host had not answered. They were held
    /// inside a process that is gone: the host's outcome-unknown handling owns them.
    pub pending: Vec<String>,
    pub turns: u64,
    /// The core process that owns the session. A core that is gone owns nothing.
    pub holder: u32,
}

/// Why a record cannot be resumed, and what the user can do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Refusal {
    pub reason: String,
    pub recovery: &'static str,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} Recovery: {}", self.reason, self.recovery)
    }
}

const RECOVER_NEW_RUN: &str = "this run cannot continue on the Claude Agent SDK backend in this build (structured reseeding comes later); start a new run or thread, or switch the profile to the native backend. No tool was run again.";
const RECOVER_VERSION: &str = "run it under the build and bundle that started it, or start a new run or thread; no session is handed to another version or account.";
const RECOVER_OWNER: &str = "stop the other core that holds this run, or wait for it to finish; the record is left as it is.";
const RECOVER_OUTCOME: &str = "the unanswered tool calls stay with the host's outcome-unknown record and are not dispatched again; start a new run or thread to continue the work.";

fn refuse(reason: impl Into<String>, recovery: &'static str) -> Refusal {
    Refusal {
        reason: reason.into(),
        recovery,
    }
}

/// What a resume is checked against: the request and the build serving it.
pub(super) struct Current<'a> {
    pub run_id: &'a str,
    pub profile: &'a str,
    pub account: &'a str,
    pub versions: &'a Versions,
    pub model: &'a str,
    pub system_digest: &'a str,
    pub catalog_digest: &'a str,
    pub max_output_tokens: Option<u64>,
    pub effort: Option<&'a str>,
    pub own_pid: u32,
    /// Whether the process `holder` still exists.
    pub holder_alive: &'a (dyn Fn(u32) -> bool + Sync),
}

impl Binding {
    /// Checks everything that is known without the host history or the transcript.
    pub(super) fn check_owner(&self, now: &Current<'_>) -> Result<(), Refusal> {
        let run = &self.run_id;
        if self.format != BINDING_FORMAT {
            return Err(refuse(
                format!(
                    "The session record of {} has format {}, this build reads {BINDING_FORMAT}.",
                    now.run_id, self.format
                ),
                RECOVER_VERSION,
            ));
        }
        if *run != now.run_id {
            return Err(refuse(
                format!(
                    "The session record belongs to {run}, not to {}.",
                    now.run_id
                ),
                RECOVER_NEW_RUN,
            ));
        }
        if self.holder != 0 && self.holder != now.own_pid && (now.holder_alive)(self.holder) {
            return Err(refuse(
                format!(
                    "The session of {run} is owned by the running core process {}.",
                    self.holder
                ),
                RECOVER_OWNER,
            ));
        }
        if self.profile != now.profile {
            return Err(refuse(
                format!(
                    "The session of {run} was written under profile {:?}, this request uses {:?}.",
                    self.profile, now.profile
                ),
                RECOVER_VERSION,
            ));
        }
        if self.account != now.account {
            return Err(refuse(
                format!(
                    "The session of {run} belongs to account {:?}, the profile now runs as {:?}; a session is never handed to another account.",
                    self.account, now.account
                ),
                RECOVER_VERSION,
            ));
        }
        if self.versions != *now.versions {
            return Err(refuse(
                format!(
                    "The session of {run} was written by {:?}, this build runs {:?}.",
                    self.versions, now.versions
                ),
                RECOVER_VERSION,
            ));
        }
        if self.model != now.model
            || self.system_digest != now.system_digest
            || self.catalog_digest != now.catalog_digest
            || self.max_output_tokens != now.max_output_tokens
            || self.effort.as_deref() != now.effort
        {
            return Err(refuse(
                format!(
                    "The model, instructions, tool catalog, output limit or reasoning effort of {run} differ from the session's."
                ),
                RECOVER_NEW_RUN,
            ));
        }
        if !self.pending.is_empty() {
            return Err(refuse(
                format!(
                    "{run} stopped while {} tool call(s) of its last step were unanswered ({}); their results cannot be returned to a session that no longer holds those calls.",
                    self.pending.len(),
                    self.pending.join(", ")
                ),
                RECOVER_OUTCOME,
            ));
        }
        Ok(())
    }

    /// Checks the host's history against the position the session confirmed.
    pub(super) fn check_host(&self, shapes: &[String]) -> Result<(), Refusal> {
        let run = &self.run_id;
        if shapes.len() < self.host.messages {
            return Err(refuse(
                format!(
                    "The host history of {run} has {} messages but the session confirmed {}: the record is newer than the host (it was rolled back or the last step was never saved).",
                    shapes.len(),
                    self.host.messages
                ),
                RECOVER_NEW_RUN,
            ));
        }
        if fingerprint(&shapes[..self.host.messages]) != self.host.fingerprint {
            return Err(refuse(
                format!(
                    "The host history of {run} no longer matches the session's first {} messages (it was compacted, edited or answered by another model).",
                    self.host.messages
                ),
                RECOVER_NEW_RUN,
            ));
        }
        Ok(())
    }

    /// Checks the transcript copy against the position the host recorded for the SDK.
    pub(super) fn check_transcript(&self, transcript: Option<&SdkPosition>) -> Result<(), Refusal> {
        let run = &self.run_id;
        let Some(found) = transcript else {
            return Err(refuse(
                format!("The SDK transcript copy of {run} is missing."),
                RECOVER_NEW_RUN,
            ));
        };
        if *found != self.sdk {
            return Err(refuse(
                format!(
                    "The SDK transcript copy of {run} holds {} assistant messages ending at {:?}, the host confirmed {} ending at {:?}: the copy and the host disagree about how far the session got.",
                    found.assistant_messages,
                    found.last_assistant_id,
                    self.sdk.assistant_messages,
                    self.sdk.last_assistant_id
                ),
                RECOVER_NEW_RUN,
            ));
        }
        Ok(())
    }
}

/// Digest of the shapes the host confirmed, in order.
pub(super) fn fingerprint(shapes: &[String]) -> String {
    super::convert::digest(&shapes.iter().map(String::as_str).collect::<Vec<_>>())
}

/// The refusal for a run that has history but no record at all.
pub(super) fn missing_record(run_id: &str) -> Refusal {
    refuse(
        format!(
            "The SDK session copy and record of {run_id} are missing, but the run has history."
        ),
        RECOVER_NEW_RUN,
    )
}

/// The persistent directory of one run: the transcript copy (`config/`) and the
/// binding. It outlives the core process and the live session; only the end of the run
/// or the deletion of its thread removes it.
#[derive(Debug, Clone)]
pub(super) struct RunDir(pub PathBuf);

impl RunDir {
    pub(super) fn config_dir(&self) -> PathBuf {
        self.0.join("config")
    }

    #[cfg(test)]
    pub(super) fn exists(&self) -> bool {
        self.0.exists()
    }

    /// Reads the record. `Ok(None)` is "no record"; a record that cannot be read or
    /// parsed is a refusal for this run alone.
    pub(super) fn read(&self) -> Result<Option<Binding>, Refusal> {
        let path = self.0.join(BINDING_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(refuse(
                    format!(
                        "The session record {} cannot be read: {error}.",
                        path.display()
                    ),
                    RECOVER_NEW_RUN,
                ));
            }
        };
        serde_json::from_slice(&bytes).map(Some).map_err(|error| {
            refuse(
                format!(
                    "The session record {} cannot be parsed: {error}.",
                    path.display()
                ),
                RECOVER_NEW_RUN,
            )
        })
    }

    /// Replaces the record atomically: a reader sees the old record or the new one.
    pub(super) fn write(&self, binding: &Binding) -> std::io::Result<()> {
        let tmp = self.0.join(format!("{BINDING_FILE}.tmp"));
        let bytes = serde_json::to_vec_pretty(binding).map_err(std::io::Error::other)?;
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, self.0.join(BINDING_FILE))
    }

    /// Removes the copy and the record. A missing directory is already done.
    pub(super) fn remove(&self) -> std::io::Result<()> {
        match std::fs::remove_dir_all(&self.0) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

/// What the transcript copy of `session_id` under `config_dir` holds: `None` when
/// there is no such file. The CLI writes one JSON object per line and the
/// assistant lines carry the API message ID, so a message split over several lines
/// (one per content block) is counted once.
pub(super) fn read_transcript(config_dir: &Path, session_id: &str) -> Option<SdkPosition> {
    let file = format!("{session_id}.jsonl");
    let projects = config_dir.join("projects");
    let path = std::fs::read_dir(projects)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join(&file))
        .find(|path| path.is_file())?;
    let text = std::fs::read_to_string(path).ok()?;
    Some(position_of(&text))
}

fn position_of(transcript: &str) -> SdkPosition {
    let mut ids: Vec<String> = Vec::new();
    for line in transcript.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if entry["type"] != "assistant" {
            continue;
        }
        let Some(id) = entry["message"]["id"].as_str() else {
            continue;
        };
        if ids.last().map(String::as_str) != Some(id) && !ids.iter().any(|seen| seen == id) {
            ids.push(id.to_owned());
        }
    }
    SdkPosition {
        assistant_messages: ids.len() as u64,
        last_assistant_id: ids.pop(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn versions() -> Versions {
        Versions {
            protocol: PROTOCOL_VERSION,
            sdk: "1".into(),
            claude_code: "2".into(),
            node: "3".into(),
        }
    }

    fn shapes(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("shape-{i}")).collect()
    }

    fn binding() -> Binding {
        Binding {
            format: BINDING_FORMAT,
            run_id: "run-1".into(),
            profile: "sdk".into(),
            account: "acct-a".into(),
            session_id: "s".into(),
            versions: versions(),
            model: "m".into(),
            system_digest: "sys".into(),
            catalog_digest: "cat".into(),
            max_output_tokens: Some(64),
            effort: None,
            host: HostPosition {
                messages: 4,
                fingerprint: fingerprint(&shapes(4)),
            },
            sdk: SdkPosition {
                assistant_messages: 2,
                last_assistant_id: Some("msg_2".into()),
            },
            pending: Vec::new(),
            turns: 2,
            holder: 0,
        }
    }

    fn now<'a>(versions: &'a Versions, alive: &'a (dyn Fn(u32) -> bool + Sync)) -> Current<'a> {
        Current {
            run_id: "run-1",
            profile: "sdk",
            account: "acct-a",
            versions,
            model: "m",
            system_digest: "sys",
            catalog_digest: "cat",
            max_output_tokens: Some(64),
            effort: None,
            own_pid: 10,
            holder_alive: alive,
        }
    }

    fn reason(result: Result<(), Refusal>) -> String {
        let refusal = result.expect_err("refused");
        assert!(
            !refusal.recovery.is_empty(),
            "every refusal names a way out"
        );
        refusal.reason
    }

    #[test]
    fn a_matching_record_resumes() {
        let v = versions();
        let alive = |_: u32| false;
        let b = binding();
        assert_eq!(b.check_owner(&now(&v, &alive)), Ok(()));
        assert_eq!(b.check_host(&shapes(4)), Ok(()));
        // The host may be ahead by the new input of this request.
        assert_eq!(b.check_host(&shapes(6)), Ok(()));
        assert_eq!(b.check_transcript(Some(&b.sdk.clone())), Ok(()));
    }

    #[test]
    fn another_account_or_profile_or_version_is_refused_before_anything_starts() {
        let v = versions();
        let alive = |_: u32| false;
        let b = binding();
        let mut other = now(&v, &alive);
        other.account = "acct-b";
        assert!(reason(b.check_owner(&other)).contains("another account"));
        let mut other = now(&v, &alive);
        other.profile = "other";
        assert!(reason(b.check_owner(&other)).contains("profile"));
        let newer = Versions {
            claude_code: "9".into(),
            ..versions()
        };
        assert!(reason(b.check_owner(&now(&newer, &alive))).contains("written by"));
        let mut other = now(&v, &alive);
        other.model = "n";
        assert!(reason(b.check_owner(&other)).contains("differ"));
    }

    #[test]
    fn a_live_foreign_owner_blocks_but_a_dead_one_does_not() {
        let v = versions();
        let mut b = binding();
        b.holder = 77;
        assert!(reason(b.check_owner(&now(&v, &|pid| pid == 77))).contains("owned by"));
        assert_eq!(b.check_owner(&now(&v, &|_| false)), Ok(()));
        b.holder = 10;
        assert_eq!(b.check_owner(&now(&v, &|_| true)), Ok(()), "our own pid");
    }

    #[test]
    fn unanswered_calls_are_never_resumed_into() {
        let v = versions();
        let alive = |_: u32| false;
        let mut b = binding();
        b.pending = vec!["toolu_1".into()];
        let text = reason(b.check_owner(&now(&v, &alive)));
        assert!(text.contains("toolu_1") && text.contains("unanswered"));
    }

    #[test]
    fn a_record_that_disagrees_with_the_host_is_refused_either_way() {
        let b = binding();
        assert!(reason(b.check_host(&shapes(3))).contains("newer than the host"));
        let mut rewritten = shapes(6);
        rewritten[1] = "edited".into();
        assert!(reason(b.check_host(&rewritten)).contains("no longer matches"));
    }

    #[test]
    fn a_transcript_that_is_missing_ahead_or_behind_is_refused() {
        let b = binding();
        assert!(reason(b.check_transcript(None)).contains("missing"));
        for (count, last) in [(3, "msg_3"), (1, "msg_1"), (2, "msg_other")] {
            let found = SdkPosition {
                assistant_messages: count,
                last_assistant_id: Some(last.into()),
            };
            assert!(
                reason(b.check_transcript(Some(&found))).contains("disagree"),
                "{count} {last}"
            );
        }
    }

    #[test]
    fn a_message_split_over_lines_counts_once() {
        let text = [
            r#"{"type":"user","message":{"role":"user"}}"#,
            r#"{"type":"assistant","message":{"id":"msg_1"}}"#,
            r#"{"type":"assistant","message":{"id":"msg_1"}}"#,
            r#"not json"#,
            r#"{"type":"assistant","message":{"id":"msg_2"}}"#,
        ]
        .join("\n");
        assert_eq!(
            position_of(&text),
            SdkPosition {
                assistant_messages: 2,
                last_assistant_id: Some("msg_2".into())
            }
        );
    }

    #[test]
    fn the_record_round_trips_and_a_broken_one_refuses_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let run = RunDir(dir.path().join("a"));
        std::fs::create_dir_all(&run.0).unwrap();
        assert_eq!(run.read().unwrap(), None);
        run.write(&binding()).unwrap();
        assert_eq!(run.read().unwrap(), Some(binding()));
        std::fs::write(run.0.join(BINDING_FILE), b"{ not json").unwrap();
        assert!(run.read().unwrap_err().reason.contains("cannot be parsed"));
        let other = RunDir(dir.path().join("b"));
        std::fs::create_dir_all(&other.0).unwrap();
        other.write(&binding()).unwrap();
        assert!(other.read().unwrap().is_some());
        run.remove().unwrap();
        run.remove().unwrap();
        assert!(!run.exists());
    }
}
