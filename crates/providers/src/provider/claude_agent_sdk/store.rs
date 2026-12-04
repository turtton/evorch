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

/// Who wrote the session: a resume under any other SDK, Claude Code or Node version could
/// change what the SDK reads back, so it is refused. `protocol` is the frame format
/// between the core and its bridge: it says nothing about the transcript copy, so a
/// record written under another protocol still resumes (the bridge that is started is
/// held to the current one at its handshake), and the next save records the current one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Versions {
    pub protocol: u32,
    pub sdk: String,
    pub claude_code: String,
    pub node: String,
}

impl Versions {
    /// The versions that decide what a transcript copy holds, without the frame protocol.
    fn same_transcript_writer(&self, other: &Self) -> bool {
        (&self.sdk, &self.claude_code, &self.node) == (&other.sdk, &other.claude_code, &other.node)
    }

    /// The parts of the transcript writer that differ from `now`: the ones that refuse a
    /// resume. The frame protocol is not one of them.
    pub(super) fn differs_from(&self, now: &Self) -> Vec<crate::sdk_boundary::VersionField> {
        use crate::sdk_boundary::VersionField as Field;
        [
            (Field::Sdk, self.sdk != now.sdk),
            (Field::ClaudeCode, self.claude_code != now.claude_code),
            (Field::Node, self.node != now.node),
        ]
        .into_iter()
        .filter_map(|(field, differs)| differs.then_some(field))
        .collect()
    }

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
/// instructions) were confirmed, and a digest of everything they say (text, tool names,
/// call IDs and arguments, results, images).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HostPosition {
    pub messages: usize,
    pub fingerprint: String,
}

/// The SDK's side: the conversation its transcript holds. `fingerprint` covers every user and
/// assistant entry with its content and identity, in order, so a missing, altered or
/// appended entry changes it; the count and last ID are for the message shown to the user.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(super) struct SdkPosition {
    pub assistant_messages: u64,
    pub last_assistant_id: Option<String>,
    pub fingerprint: String,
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
    /// The SDK's confirmed position. `None` when none was confirmed at the step this record
    /// was written at: a tool batch is open (the transcript is still being written) or the
    /// transcript did not yet hold the whole of the response the host confirmed. Such a
    /// record is never resumed.
    pub sdk: Option<SdkPosition>,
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
    /// What the refusal found, when it is one a boundary reports against its restart.
    pub finding: Option<crate::sdk_boundary::Finding>,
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
        finding: None,
    }
}

fn refuse_found(
    finding: crate::sdk_boundary::Finding,
    reason: impl Into<String>,
    recovery: &'static str,
) -> Refusal {
    Refusal {
        finding: Some(finding),
        ..refuse(reason, recovery)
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
        if !self.versions.same_transcript_writer(now.versions) {
            return Err(refuse_found(
                crate::sdk_boundary::Finding::VersionDifference(
                    self.versions.differs_from(now.versions),
                ),
                format!(
                    "The session of {run} was written by {:?}, this build runs {:?}.",
                    self.versions, now.versions
                ),
                RECOVER_VERSION,
            ));
        }
        if self.catalog_digest != now.catalog_digest {
            return Err(refuse(
                format!(
                    "The tool catalog of {run} differs from the one its session was started with (this build ships other tool schemas). A resumed Claude Code keeps the catalog saved in its own transcript, so the model would be shown the old schemas while the host runs the new ones; the resume is refused before anything is sent."
                ),
                RECOVER_NEW_RUN,
            ));
        }
        if self.model != now.model
            || self.system_digest != now.system_digest
            || self.max_output_tokens != now.max_output_tokens
            || self.effort.as_deref() != now.effort
        {
            return Err(refuse(
                format!(
                    "The model, instructions, output limit or reasoning effort of {run} differ from the session's."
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
    pub(super) fn check_host(&self, contents: &[String]) -> Result<(), Refusal> {
        let run = &self.run_id;
        if contents.len() < self.host.messages {
            return Err(refuse(
                format!(
                    "The host history of {run} has {} messages but the session confirmed {}: the record is newer than the host (it was rolled back or the last step was never saved).",
                    contents.len(),
                    self.host.messages
                ),
                RECOVER_NEW_RUN,
            ));
        }
        if fingerprint(&contents[..self.host.messages]) != self.host.fingerprint {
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
    pub(super) fn check_transcript(&self, transcript: &Transcript) -> Result<(), Refusal> {
        let run = &self.run_id;
        let Some(confirmed) = &self.sdk else {
            return Err(refuse(
                format!(
                    "The record of {run} holds no confirmed SDK position: it was saved at a step whose response the SDK's own transcript did not yet hold in full, so the copy cannot be vouched for."
                ),
                RECOVER_NEW_RUN,
            ));
        };
        let found = match transcript {
            Transcript::Missing => {
                return Err(refuse_found(
                    crate::sdk_boundary::Finding::CopyMissing,
                    format!("The SDK transcript copy of {run} is missing."),
                    RECOVER_NEW_RUN,
                ));
            }
            Transcript::Unreadable(why) => {
                return Err(refuse(
                    format!("The SDK transcript copy of {run} cannot be read: {why}."),
                    RECOVER_NEW_RUN,
                ));
            }
            Transcript::Found(found) => found,
        };
        if found != confirmed {
            return Err(refuse(
                format!(
                    "The SDK transcript copy of {run} (fingerprint {}, {} assistant messages ending at {:?}) is not the one the host confirmed (fingerprint {}, {} ending at {:?}): an entry is missing, altered or was added after the last confirmed step, so the copy and the host disagree about the conversation.",
                    short(&found.fingerprint),
                    found.assistant_messages,
                    found.last_assistant_id,
                    short(&confirmed.fingerprint),
                    confirmed.assistant_messages,
                    confirmed.last_assistant_id
                ),
                RECOVER_NEW_RUN,
            ));
        }
        Ok(())
    }
}

fn short(fingerprint: &str) -> &str {
    fingerprint.get(..12).unwrap_or(fingerprint)
}

/// Digest of the shapes the host confirmed, in order.
pub(super) fn fingerprint(shapes: &[String]) -> String {
    super::convert::digest(&shapes.iter().map(String::as_str).collect::<Vec<_>>())
}

/// The refusal for a record that is older than the host's history: the host holds input the
/// session never saw, which cannot be replayed into it.
pub(super) fn stale_record(run_id: &str, detail: &str) -> Refusal {
    refuse(
        format!(
            "The session record of {run_id} is older than the host's conversation: the host went on without it ({detail})."
        ),
        RECOVER_NEW_RUN,
    )
}

/// The refusal for a run that has history but no record at all.
pub(super) fn missing_record(run_id: &str) -> Refusal {
    refuse_found(
        crate::sdk_boundary::Finding::CopyMissing,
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

/// What reading the transcript copy of a session found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Transcript {
    Missing,
    /// The file exists but is not a transcript the host can vouch for.
    Unreadable(String),
    Found(SdkPosition),
}

/// Reads the transcript copy of `session_id` under `config_dir`. The CLI writes one JSON
/// object per line; every line must parse, since a truncated or damaged line means the
/// copy is not what the SDK wrote.
fn transcript_text(config_dir: &Path, session_id: &str) -> Result<String, Transcript> {
    let file = format!("{session_id}.jsonl");
    let projects = config_dir.join("projects");
    let Ok(entries) = std::fs::read_dir(projects) else {
        return Err(Transcript::Missing);
    };
    let Some(path) = entries
        .flatten()
        .map(|entry| entry.path().join(&file))
        .find(|path| path.is_file())
    else {
        return Err(Transcript::Missing);
    };
    std::fs::read_to_string(&path).map_err(|error| Transcript::Unreadable(error.to_string()))
}

pub(super) fn read_transcript(config_dir: &Path, session_id: &str) -> Transcript {
    match transcript_text(config_dir, session_id) {
        Ok(text) => position_of(&text).map_or_else(Transcript::Unreadable, Transcript::Found),
        Err(other) => other,
    }
}

/// The position of the transcript copy, if it holds the whole of the assistant message
/// `message_id` (the response the host just confirmed) as its last one. One assistant message
/// is written as several lines, one per content block, so the ID of the last line alone does
/// not say the message is complete: its blocks must be the ones the SDK reported.
pub(super) fn confirmed_position(
    config_dir: &Path,
    session_id: &str,
    message_id: &str,
    blocks: &[String],
) -> Result<SdkPosition, String> {
    // One read: the fingerprint and the blocks are of the same bytes.
    let text = transcript_text(config_dir, session_id)
        .map_err(|_| "the transcript copy is missing or unreadable".to_owned())?;
    let found = position_of(&text)?;
    if found.last_assistant_id.as_deref() != Some(message_id) {
        return Err(format!(
            "the copy ends at {:?}, the confirmed response is {message_id}",
            found.last_assistant_id
        ));
    }
    let held = blocks_in(&text, message_id);
    if held != blocks {
        return Err(format!(
            "the copy holds {} of the {} blocks of {message_id}",
            held.len(),
            blocks.len()
        ));
    }
    Ok(found)
}

/// The content blocks of assistant message `message_id`, in file order, as the keys
/// `convert::block_key` gives them.
fn blocks_in(transcript: &str, message_id: &str) -> Vec<String> {
    transcript
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| entry["type"] == "assistant" && entry["message"]["id"] == message_id)
        .flat_map(|entry| {
            entry["message"]["content"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter_map(|block| super::convert::block_key(&block))
        .collect()
}

/// The conversation of a transcript: its user and assistant entries, each by identity
/// (`uuid`, API message ID) and full content, in file order. Bookkeeping entries
/// (queue operations, attachments, request shapes) are not part of the conversation.
fn position_of(transcript: &str) -> Result<SdkPosition, String> {
    let mut ids: Vec<String> = Vec::new();
    let mut entries: Vec<String> = Vec::new();
    for (index, line) in transcript.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let entry: serde_json::Value = serde_json::from_str(line)
            .map_err(|error| format!("line {} is not valid JSON ({error})", index + 1))?;
        let kind = entry["type"].as_str().unwrap_or_default();
        if kind != "assistant" && kind != "user" {
            continue;
        }
        let message = &entry["message"];
        if message.is_null() {
            return Err(format!(
                "line {} is a {kind} entry without a message",
                index + 1
            ));
        }
        if kind == "assistant" {
            let id = message["id"]
                .as_str()
                .ok_or_else(|| format!("line {} is an assistant entry without an ID", index + 1))?;
            if !ids.iter().any(|seen| seen == id) {
                ids.push(id.to_owned());
            }
        }
        let identity = serde_json::json!({
            "type": kind,
            "uuid": entry["uuid"],
            "id": message["id"],
            "role": message["role"],
            "content": message["content"],
        });
        entries.push(super::convert::canonical(&identity));
    }
    Ok(SdkPosition {
        assistant_messages: ids.len() as u64,
        last_assistant_id: ids.pop(),
        fingerprint: super::convert::digest(
            &entries.iter().map(String::as_str).collect::<Vec<_>>(),
        ),
    })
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
            sdk: Some(SdkPosition {
                assistant_messages: 2,
                last_assistant_id: Some("msg_2".into()),
                fingerprint: "transcript-fp".into(),
            }),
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
        assert_eq!(
            b.check_transcript(&Transcript::Found(b.sdk.clone().unwrap())),
            Ok(())
        );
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
        for other in [
            Versions {
                sdk: "9".into(),
                ..versions()
            },
            Versions {
                node: "9".into(),
                ..versions()
            },
            // A different protocol does not excuse a different writer.
            Versions {
                protocol: PROTOCOL_VERSION - 1,
                claude_code: "9".into(),
                ..versions()
            },
        ] {
            assert!(reason(b.check_owner(&now(&other, &alive))).contains("written by"));
        }
        let mut other = now(&v, &alive);
        other.model = "n";
        assert!(reason(b.check_owner(&other)).contains("differ"));
    }

    // Given: records refused for a missing copy, for each part of the version record, for an
    // unreadable copy, and for another account
    // When: the refusals are read
    // Then: only the missing copy and the version differences carry a finding, naming exactly
    // the parts that differ; an unreadable copy is not a missing one
    #[test]
    fn only_a_missing_copy_and_a_version_difference_carry_a_finding() {
        use crate::sdk_boundary::{Finding, VersionField};
        let alive = |_: u32| false;
        let b = binding();
        let found = |result: Result<(), Refusal>| result.unwrap_err().finding;
        for (other, fields) in [
            (
                Versions {
                    protocol: versions().protocol + 1,
                    sdk: "9".into(),
                    node: "9".into(),
                    ..versions()
                },
                vec![VersionField::Sdk, VersionField::Node],
            ),
            (
                Versions {
                    claude_code: "9".into(),
                    ..versions()
                },
                vec![VersionField::ClaudeCode],
            ),
        ] {
            assert_eq!(
                found(b.check_owner(&now(&other, &alive))),
                Some(Finding::VersionDifference(fields))
            );
        }
        let protocol_only = Versions {
            protocol: versions().protocol + 1,
            ..versions()
        };
        assert!(
            b.check_owner(&now(&protocol_only, &alive)).is_ok(),
            "a record of another frame protocol still resumes, with no finding"
        );
        assert_eq!(
            found(b.check_transcript(&Transcript::Missing)),
            Some(Finding::CopyMissing)
        );
        assert_eq!(missing_record("run-1").finding, Some(Finding::CopyMissing));
        assert_eq!(
            found(b.check_transcript(&Transcript::Unreadable("EACCES".into()))),
            None
        );
        let v = versions();
        let mut other = now(&v, &alive);
        other.account = "acct-b";
        assert_eq!(found(b.check_owner(&other)), None);
    }

    #[test]
    fn a_record_of_an_earlier_frame_protocol_still_resumes() {
        let alive = |_: u32| false;
        let mut b = binding();
        b.versions.protocol = PROTOCOL_VERSION - 1;
        let v = versions();
        assert_eq!(b.check_owner(&now(&v, &alive)), Ok(()));
        assert_eq!(b.check_host(&shapes(4)), Ok(()));
        assert_eq!(
            b.check_transcript(&Transcript::Found(b.sdk.clone().unwrap())),
            Ok(())
        );
        // Every other check still holds for such a record.
        b.pending = vec!["toolu_1".into()];
        assert!(reason(b.check_owner(&now(&v, &alive))).contains("unanswered"));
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
    fn a_transcript_that_is_missing_unreadable_or_different_is_refused() {
        let b = binding();
        assert!(reason(b.check_transcript(&Transcript::Missing)).contains("missing"));
        assert!(
            reason(b.check_transcript(&Transcript::Unreadable("line 3".into())))
                .contains("cannot be read")
        );
        for (count, last, fingerprint) in [
            (3, "msg_3", "transcript-fp"),
            (1, "msg_1", "transcript-fp"),
            (2, "msg_other", "transcript-fp"),
            // Same count and same last ID, other content.
            (2, "msg_2", "an-edited-transcript"),
        ] {
            let found = SdkPosition {
                assistant_messages: count,
                last_assistant_id: Some(last.into()),
                fingerprint: fingerprint.into(),
            };
            assert!(
                reason(b.check_transcript(&Transcript::Found(found))).contains("disagree"),
                "{count} {last} {fingerprint}"
            );
        }
    }

    fn transcript(lines: &[&str]) -> String {
        lines.join("\n")
    }

    const USER_1: &str =
        r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"hello"}}"#;
    const ASSISTANT_1: &str = r#"{"type":"assistant","uuid":"a1","message":{"id":"msg_1","role":"assistant","content":[{"type":"text","text":"hi"}]}}"#;
    const NOISE: &str = r#"{"type":"queue-operation","operation":"enqueue"}"#;

    #[test]
    fn a_message_split_over_lines_counts_once_and_bookkeeping_is_not_the_conversation() {
        let split = r#"{"type":"assistant","uuid":"a2","message":{"id":"msg_1","role":"assistant","content":[{"type":"text","text":"more"}]}}"#;
        let found = position_of(&transcript(&[USER_1, NOISE, ASSISTANT_1, split])).unwrap();
        assert_eq!(found.assistant_messages, 1);
        assert_eq!(found.last_assistant_id.as_deref(), Some("msg_1"));
        let without_noise = position_of(&transcript(&[USER_1, ASSISTANT_1, split])).unwrap();
        assert_eq!(found, without_noise);
    }

    #[test]
    fn a_missing_altered_appended_or_damaged_entry_changes_what_is_found() {
        let whole = position_of(&transcript(&[USER_1, ASSISTANT_1])).unwrap();
        let altered = ASSISTANT_1.replace("\"hi\"", "\"bye\"");
        let appended = r#"{"type":"user","uuid":"u2","message":{"role":"user","content":"more"}}"#;
        for other in [
            transcript(&[USER_1]),
            transcript(&[USER_1, &altered]),
            transcript(&[USER_1, ASSISTANT_1, appended]),
            transcript(&[ASSISTANT_1, USER_1]),
        ] {
            assert_ne!(position_of(&other).unwrap(), whole, "{other}");
        }
        let truncated = &ASSISTANT_1[..ASSISTANT_1.len() - 9];
        let error = position_of(&transcript(&[USER_1, truncated])).unwrap_err();
        assert!(error.contains("line 2"), "{error}");
        assert!(position_of(&transcript(&[r#"{"type":"assistant","uuid":"x"}"#])).is_err());
    }

    fn copy_with(lines: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects").join("-work");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("s.jsonl"), lines.join("\n")).unwrap();
        dir
    }

    const ASSISTANT_2_TEXT: &str = r#"{"type":"assistant","uuid":"a2","message":{"id":"msg_2","role":"assistant","content":[{"type":"text","text":"first block"}]}}"#;
    const ASSISTANT_2_MORE: &str = r#"{"type":"assistant","uuid":"a3","message":{"id":"msg_2","role":"assistant","content":[{"type":"text","text":"second block"}]}}"#;
    const USER_2: &str =
        r#"{"type":"user","uuid":"u2","message":{"role":"user","content":"again"}}"#;

    fn reported_blocks() -> Vec<String> {
        ["first block", "second block"]
            .iter()
            .map(|text| {
                super::super::convert::block_key(&serde_json::json!({"type":"text","text":text}))
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn a_position_is_confirmed_only_when_the_copy_holds_the_whole_response() {
        let whole = copy_with(&[
            USER_1,
            ASSISTANT_1,
            USER_2,
            ASSISTANT_2_TEXT,
            ASSISTANT_2_MORE,
        ]);
        let found = confirmed_position(whole.path(), "s", "msg_2", &reported_blocks()).unwrap();
        assert_eq!(found.last_assistant_id.as_deref(), Some("msg_2"));
        assert_eq!(found.assistant_messages, 2);
        // Syntactically sound, the same ID, but the last block line has not been written.
        let missing_last = copy_with(&[USER_1, ASSISTANT_1, USER_2, ASSISTANT_2_TEXT]);
        let why =
            confirmed_position(missing_last.path(), "s", "msg_2", &reported_blocks()).unwrap_err();
        assert!(why.contains("1 of the 2 blocks"), "{why}");
        // The copy of the step before.
        let previous = copy_with(&[USER_1, ASSISTANT_1]);
        let why =
            confirmed_position(previous.path(), "s", "msg_2", &reported_blocks()).unwrap_err();
        assert!(why.contains("msg_1"), "{why}");
        // An empty copy, and one without any assistant entry.
        for lines in [&[][..], &[USER_1][..]] {
            let copy = copy_with(lines);
            assert!(confirmed_position(copy.path(), "s", "msg_2", &reported_blocks()).is_err());
        }
        // A line cut in the middle.
        let cut = &ASSISTANT_2_MORE[..ASSISTANT_2_MORE.len() - 9];
        let torn = copy_with(&[USER_1, ASSISTANT_1, USER_2, ASSISTANT_2_TEXT, cut]);
        assert!(confirmed_position(torn.path(), "s", "msg_2", &reported_blocks()).is_err());
        // No copy at all.
        let nothing = tempfile::tempdir().unwrap();
        assert!(confirmed_position(nothing.path(), "s", "msg_2", &reported_blocks()).is_err());
    }

    #[test]
    fn an_opaque_block_of_the_response_must_be_in_the_copy_too() {
        const OPAQUE: &str = r#"{"type":"assistant","uuid":"a2","message":{"id":"msg_2","role":"assistant","content":[{"type":"redacted_thinking","data":"opaque-payload"}]}}"#;
        const TEXT: &str = r#"{"type":"assistant","uuid":"a3","message":{"id":"msg_2","role":"assistant","content":[{"type":"text","text":"the answer"}]}}"#;
        let reported: Vec<String> = [
            serde_json::json!({"type":"redacted_thinking","data":"opaque-payload"}),
            serde_json::json!({"type":"text","text":"the answer"}),
        ]
        .iter()
        .map(|block| super::super::convert::block_key(block).unwrap())
        .collect();
        let whole = copy_with(&[USER_1, ASSISTANT_1, USER_2, OPAQUE, TEXT]);
        assert!(confirmed_position(whole.path(), "s", "msg_2", &reported).is_ok());
        // Valid JSONL, the right ID, the visible block present: only the opaque line is missing.
        let without = copy_with(&[USER_1, ASSISTANT_1, USER_2, TEXT]);
        let why = confirmed_position(without.path(), "s", "msg_2", &reported).unwrap_err();
        assert!(why.contains("1 of the 2 blocks"), "{why}");
        // The payload is part of the match.
        let other = copy_with(&[
            USER_1,
            ASSISTANT_1,
            USER_2,
            &OPAQUE.replace("opaque-payload", "another"),
            TEXT,
        ]);
        assert!(confirmed_position(other.path(), "s", "msg_2", &reported).is_err());
    }

    #[test]
    fn a_record_without_a_confirmed_position_is_never_resumed() {
        let mut b = binding();
        b.sdk = None;
        let found = Transcript::Found(SdkPosition {
            assistant_messages: 2,
            last_assistant_id: Some("msg_2".into()),
            fingerprint: "transcript-fp".into(),
        });
        assert!(reason(b.check_transcript(&found)).contains("no confirmed SDK position"));
    }

    #[test]
    fn the_diagnosis_of_a_damaged_record_cannot_panic_on_any_digest() {
        assert_eq!(short("abc"), "abc");
        assert_eq!(short("0123456789abcdef"), "0123456789ab");
        // Eleven ASCII characters and a multi-byte one: byte 12 is inside it.
        assert_eq!(short("0123456789aあ"), "0123456789aあ");
    }

    #[test]
    fn the_host_fingerprint_covers_content_not_only_ids() {
        let a = vec!["m1".to_owned(), "m2".to_owned()];
        let b = vec!["m1".to_owned(), "m2-edited".to_owned()];
        assert_ne!(fingerprint(&a), fingerprint(&b));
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
