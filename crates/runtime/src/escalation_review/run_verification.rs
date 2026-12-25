//! Values the harness parsed from a run's own `gh pr view` and `gh pr checks` results, offered to
//! the automatic review of the `gh pr merge --match-head-commit` that follows (ADR 0033,
//! amendment 2026-12-XX; #1848).
//!
//! The only inputs are the arguments the executor normalized and ran, and the result as it was
//! prepared for the agent. Conversation history, agent-written text and `run_js` child calls are
//! never read. The record is in memory, per run, bounded, and dropped when the run ends.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock},
    time::{Duration, Instant},
};

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tools::{ToolResult, tools::shell_escalation::ShellAccess};

use crate::{RunId, policy::is_meta_op};

const MAX_COMMAND_BYTES: usize = 4096;
const MAX_REPO_BYTES: usize = 256;
const MAX_JSON_FIELDS_BYTES: usize = 512;
const MAX_CWD_BYTES: usize = 4096;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_CHECK_LINES: usize = 500;
const MAX_OUTSTANDING: usize = 256;
/// How long a viewed head may be trusted by the merge that follows it.
pub(crate) const MAX_AGE: Duration = Duration::from_secs(300);

const SOURCE: &str = "harness parse of this run's own latest gh pr view and gh pr checks results";

/// Tools that cannot change what a `gh pr view` / `gh pr checks` result says about the pull
/// request, so they may sit between the checks and the merge.
pub(crate) fn is_neutral(name: &str) -> bool {
    matches!(name, "read" | "grep" | "code_symbols" | "git_diff") || is_meta_op(name)
}

macro_rules! known {
    ($name:ident { $($variant:ident = $text:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        enum $name { $($variant),+ }
        impl $name {
            fn parse(text: &str) -> Option<Self> {
                match text { $($text => Some(Self::$variant),)+ _ => None }
            }
            fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }
    };
}

known!(State { Open = "OPEN", Closed = "CLOSED", Merged = "MERGED" });
known!(Mergeable { Yes = "MERGEABLE", Conflicting = "CONFLICTING", Unknown = "UNKNOWN" });
known!(MergeState {
    Behind = "BEHIND",
    Blocked = "BLOCKED",
    Clean = "CLEAN",
    Dirty = "DIRTY",
    Draft = "DRAFT",
    HasHooks = "HAS_HOOKS",
    Unknown = "UNKNOWN",
    Unstable = "UNSTABLE",
});
known!(Decision {
    Approved = "APPROVED",
    ChangesRequested = "CHANGES_REQUESTED",
    ReviewRequired = "REVIEW_REQUIRED",
});

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    View,
    Checks,
    Merge,
}

/// What two shell calls must share for one to vouch for the other. Fixed size: the repository
/// and the working directory are kept as digests only.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Target {
    number: u64,
    repo: Option<[u8; 32]>,
    cwd: [u8; 32],
    access: Access,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Access {
    Network,
    Unsandboxed,
}

impl Access {
    fn of(access: ShellAccess) -> Self {
        match access {
            ShellAccess::Host => Self::Unsandboxed,
            ShellAccess::Network => Self::Network,
        }
    }
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// A shell call that may be a `gh pr view` or `gh pr checks` whose result is worth keeping.
/// Mapped to its place in the wave, never to its (possibly repeated) call ID.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Candidate {
    kind: Kind,
    target: Target,
}

const _: () = assert!(size_of::<Candidate>() <= 128);

#[derive(Clone, Copy, Debug)]
struct ViewObs {
    target: Target,
    at: Instant,
    state: State,
    head: [u8; 20],
    is_draft: Option<bool>,
    mergeable: Option<Mergeable>,
    merge_state: Option<MergeState>,
    decision: Option<Decision>,
}

const BUCKETS: [&str; 5] = ["pass", "fail", "pending", "skipping", "cancel"];

/// How bad a bucket is when one check name appears more than once: the worst one is kept.
const SEVERITY: [u8; 5] = [0, 4, 2, 1, 3];

/// The state of one check the operator requires. `name` comes from the operator's configuration,
/// never from `gh` output; `state` is a known bucket, or `missing` when `gh` listed no such check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct RequiredCheck {
    name: String,
    state: &'static str,
}

#[derive(Clone, Debug)]
struct ChecksObs {
    target: Target,
    at: Instant,
    /// pass, fail, pending, skipping, cancel
    counts: [u32; 5],
    /// The configured required checks of the target repository, in name order.
    required: Vec<RequiredCheck>,
}

const _: () = assert!(size_of::<ViewObs>() < 200 && size_of::<ChecksObs>() < 200);

enum Observation {
    View(ViewObs),
    Checks(ChecksObs),
}

/// One word of a `gh` command line, or nothing when the command is not one of the three
/// recognized shapes. Narrow on purpose: anything else is reviewed exactly as before.
struct Parsed {
    kind: Kind,
    number: u64,
    repo: Option<[u8; 32]>,
    head: Option<[u8; 20]>,
}

fn set_once<T>(slot: &mut Option<T>, value: T) -> Option<()> {
    if slot.is_some() {
        return None;
    }
    *slot = Some(value);
    Some(())
}

pub(super) fn repo_digest(value: &str) -> Option<[u8; 32]> {
    let valid = value.len() <= MAX_REPO_BYTES
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
        && (1..=2).contains(&value.bytes().filter(|b| *b == b'/').count());
    valid.then(|| digest(value.as_bytes()))
}

pub(super) fn pull_request_number(value: &str) -> Option<u64> {
    let valid = (1..=10).contains(&value.len())
        && !value.starts_with('0')
        && value.bytes().all(|b| b.is_ascii_digit());
    valid.then(|| value.parse().ok()).flatten()
}

pub(super) fn head_sha(value: &str) -> Option<[u8; 20]> {
    if value.len() != 40 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 20];
    for (slot, pair) in out.iter_mut().zip(value.as_bytes().chunks(2)) {
        *slot = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}

fn hex(bytes: &[u8; 20]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse(command: &str) -> Option<Parsed> {
    if command.len() > MAX_COMMAND_BYTES || command.contains(['\r', '\n']) {
        return None;
    }
    let words = crate::pull_requests::service::observer::simple_command_words(command)?;
    let mut words = words.iter().map(String::as_str);
    if words.next()? != "gh" || words.next()? != "pr" {
        return None;
    }
    let kind = match words.next()? {
        "view" => Kind::View,
        "checks" => Kind::Checks,
        "merge" => Kind::Merge,
        _ => return None,
    };
    let (mut number, mut repo, mut head) = (None, None, None);
    let (mut json, mut method, mut delete) = (None, None, None);
    while let Some(word) = words.next() {
        match word {
            "-R" | "--repo" => set_once(&mut repo, repo_digest(words.next()?)?)?,
            _ if word.starts_with("--repo=") => {
                set_once(&mut repo, repo_digest(&word["--repo=".len()..])?)?;
            }
            "--json" if kind == Kind::View => {
                set_once(&mut json, json_fields(words.next()?)?)?;
            }
            _ if kind == Kind::View && word.starts_with("--json=") => {
                set_once(&mut json, json_fields(&word["--json=".len()..])?)?;
            }
            "-s" | "--squash" | "-m" | "--merge" | "-r" | "--rebase" if kind == Kind::Merge => {
                set_once(&mut method, ())?;
            }
            "-d" | "--delete-branch" if kind == Kind::Merge => set_once(&mut delete, ())?,
            "--match-head-commit" if kind == Kind::Merge => {
                set_once(&mut head, head_sha(words.next()?)?)?;
            }
            _ if kind == Kind::Merge && word.starts_with("--match-head-commit=") => {
                set_once(&mut head, head_sha(&word["--match-head-commit=".len()..])?)?;
            }
            _ if !word.starts_with('-') => set_once(&mut number, pull_request_number(word)?)?,
            _ => return None,
        }
    }
    let complete = match kind {
        Kind::View => json.is_some(),
        Kind::Checks => true,
        Kind::Merge => method.is_some() && head.is_some(),
    };
    complete.then_some(Parsed {
        kind,
        number: number?,
        repo,
        head,
    })
}

fn json_fields(value: &str) -> Option<()> {
    (value.len() <= MAX_JSON_FIELDS_BYTES).then_some(())
}

/// The shell call as the executor will run it, when it may be a view or checks worth keeping.
/// Checked cheapest first and bounded before anything is parsed; copies nothing from `args`.
pub(crate) fn candidate(name: &str, args: &Value) -> Option<Candidate> {
    if name != "shell" {
        return None;
    }
    let object = args.as_object()?;
    let absent = |key: &str| object.get(key).is_none_or(Value::is_null);
    let command = object.get("command")?.as_str()?;
    if command.len() > MAX_COMMAND_BYTES || command.contains(['\r', '\n']) {
        return None;
    }
    if object
        .get("action")
        .is_some_and(|a| !a.is_null() && a != "start")
        || object
            .get("args")
            .is_some_and(|a| !a.is_null() && a.as_array().is_none_or(|a| !a.is_empty()))
        || object
            .get("interactive")
            .is_some_and(|i| !i.is_null() && i != &Value::Bool(false))
        || absent("sandbox_access")
    {
        return None;
    }
    let access = match object.get("sandbox_access")?.as_str()? {
        "network" => Access::Network,
        "unsandboxed" => Access::Unsandboxed,
        _ => return None,
    };
    let cwd = object.get("cwd")?.as_str()?;
    if cwd.len() > MAX_CWD_BYTES || !Path::new(cwd).is_absolute() {
        return None;
    }
    let parsed = parse(command).filter(|parsed| parsed.kind != Kind::Merge)?;
    Some(Candidate {
        kind: parsed.kind,
        target: Target {
            number: parsed.number,
            repo: parsed.repo,
            cwd: digest(cwd.as_bytes()),
            access,
        },
    })
}

/// The body of a complete, unredacted, successful `gh` result, in either result format.
fn complete_body(result: &ToolResult) -> Option<&str> {
    if result.is_error
        || result.has_agent_redactions()
        || result.agent_body_bounded()
        || result.content.len() > MAX_OUTPUT_BYTES
    {
        return None;
    }
    match &result.detail {
        None => result.content.strip_prefix("exit_code: 0\n"),
        Some(detail) => {
            let job = detail.get("shell_job")?;
            let complete = job["status"] == "completed"
                && job["exit_code"].as_i64() == Some(0)
                && job["available_from"].as_u64() == Some(0)
                && job["has_more"] == false
                && job["output_gap"] == false
                && detail.get("output_artifact").is_none_or(Value::is_null);
            let cursor = job["cursor"].as_u64()?;
            if !complete || job["output_end"].as_u64() != Some(cursor) {
                return None;
            }
            result
                .content
                .strip_prefix("shell job: ")?
                .strip_prefix(job["job_id"].as_str()?)?
                .strip_prefix("\nstatus: completed\ncursor: ")?
                .strip_prefix(cursor.to_string().as_str())?
                .strip_prefix("\nexit_code: 0\n")
        }
    }
}

fn parse_view(body: &str, target: Target, at: Instant) -> Option<ViewObs> {
    let value: Value = serde_json::from_str(body).ok()?;
    let object = value.as_object()?;
    if let Some(number) = object.get("number")
        && number.as_u64() != Some(target.number)
    {
        return None;
    }
    // Present but unreadable discards the observation; absent is only absent.
    fn optional<T>(
        object: &serde_json::Map<String, Value>,
        key: &str,
        read: impl FnOnce(&Value) -> Option<T>,
    ) -> Option<Option<T>> {
        match object.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(value) => read(value).map(Some),
        }
    }
    Some(ViewObs {
        target,
        at,
        state: State::parse(object.get("state")?.as_str()?)?,
        head: head_sha(object.get("headRefOid")?.as_str()?)?,
        is_draft: optional(object, "isDraft", Value::as_bool)?,
        mergeable: optional(object, "mergeable", |v| Mergeable::parse(v.as_str()?))?,
        merge_state: optional(object, "mergeStateStatus", |v| {
            MergeState::parse(v.as_str()?)
        })?,
        decision: optional(object, "reviewDecision", |v| match v.as_str()? {
            "" => Some(None),
            other => Decision::parse(other).map(Some),
        })?
        .flatten(),
    })
}

/// Counts the checks `gh` listed. A listed name matters only when it equals, exactly, a name in
/// `required` (the operator's list); no other name is kept.
fn parse_checks(body: &str, target: Target, at: Instant, required: &[String]) -> Option<ChecksObs> {
    let mut counts = [0u32; 5];
    let mut worst: Vec<Option<usize>> = vec![None; required.len()];
    let mut lines = 0usize;
    for line in body.strip_suffix('\n').unwrap_or(body).split('\n') {
        lines += 1;
        let mut columns = line.split('\t');
        let name = columns.next()?;
        let bucket = columns.next()?;
        if lines > MAX_CHECK_LINES || columns.count() != 3 {
            return None;
        }
        let slot = BUCKETS.iter().position(|known| *known == bucket)?;
        counts[slot] += 1;
        for (wanted, seen) in required.iter().zip(&mut worst) {
            if wanted == name && seen.is_none_or(|old| SEVERITY[slot] > SEVERITY[old]) {
                *seen = Some(slot);
            }
        }
    }
    let required = required
        .iter()
        .zip(worst)
        .map(|(name, slot)| RequiredCheck {
            name: name.clone(),
            state: slot.map_or("missing", |slot| BUCKETS[slot]),
        })
        .collect();
    (lines > 0 && !body.is_empty()).then_some(ChecksObs {
        target,
        at,
        counts,
        required,
    })
}

fn observe(
    candidate: Candidate,
    result: &ToolResult,
    now: Instant,
    required: &[String],
) -> Option<Observation> {
    let body = complete_body(result)?;
    match candidate.kind {
        Kind::View => parse_view(body, candidate.target, now).map(Observation::View),
        Kind::Checks => {
            parse_checks(body, candidate.target, now, required).map(Observation::Checks)
        }
        Kind::Merge => None,
    }
}

fn tag(call_id: &str) -> u64 {
    let hash = Sha256::digest(call_id.as_bytes());
    u64::from_be_bytes(hash[..8].try_into().unwrap_or_default())
}

#[derive(Default)]
struct RunLog {
    view: Option<ViewObs>,
    checks: Option<ChecksObs>,
    /// Tags of the latest batch's non-neutral calls that have not settled, in order.
    outstanding: VecDeque<u64>,
    overflow: bool,
}

/// The per-run record. Written only by the run's own loop; read by the gate while that loop is
/// stopped on the call under review.
#[derive(Default)]
pub(crate) struct RunVerifications {
    runs: Mutex<HashMap<RunId, RunLog>>,
    required: RwLock<Arc<RequiredChecks>>,
}

/// The operator's required check names, by the digest of the repository exactly as `--repo`
/// names it. Sorted and without duplicates.
#[derive(Default)]
struct RequiredChecks(HashMap<[u8; 32], Vec<String>>);

impl RunVerifications {
    /// Puts the operator's required checks (`sandbox.merge_required_checks`) in effect for
    /// observations made from now on; an empty list gives counts only.
    pub(crate) fn set_required_checks(&self, config: &BTreeMap<String, Vec<String>>) {
        let table = config
            .iter()
            .filter_map(|(repo, names)| {
                let names: BTreeSet<&String> = names.iter().collect();
                (!names.is_empty())
                    .then(|| Some((repo_digest(repo)?, names.into_iter().cloned().collect())))
                    .flatten()
            })
            .collect();
        *self
            .required
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(RequiredChecks(table));
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<RunId, RunLog>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A batch of direct calls is about to run (`calls`: ID and tool name, in order). A previous
    /// batch call that never settled means the record cannot be trusted any more.
    pub(crate) fn dispatch<'a>(
        &self,
        run: RunId,
        calls: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) {
        let mut tags = Vec::new();
        let mut overflow = false;
        for (id, name) in calls {
            if is_neutral(name) {
                continue;
            }
            if tags.len() == MAX_OUTSTANDING {
                overflow = true;
                break;
            }
            tags.push(tag(id));
        }
        overflow = overflow || tags.iter().collect::<HashSet<_>>().len() != tags.len();
        let mut runs = self.lock();
        if tags.is_empty() && !runs.contains_key(&run) {
            return;
        }
        let log = runs.entry(run).or_default();
        if !log.outstanding.is_empty() || log.overflow {
            log.view = None;
            log.checks = None;
        }
        log.outstanding = if overflow {
            VecDeque::new()
        } else {
            tags.into()
        };
        log.overflow = overflow;
    }

    /// The Claude Agent SDK rejected the whole batch; none of it ran.
    pub(crate) fn reject_batch(&self, run: RunId) {
        self.lock().remove(&run);
    }

    /// A direct call completed and its result was prepared for the agent.
    pub(crate) fn settle(
        &self,
        run: RunId,
        name: &str,
        call_id: &str,
        candidate: Option<Candidate>,
        result: &ToolResult,
        now: Instant,
    ) {
        if is_neutral(name) {
            return;
        }
        let tag = tag(call_id);
        let table = self
            .required
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let observed = candidate.and_then(|candidate| {
            let required = candidate
                .target
                .repo
                .and_then(|repo| table.0.get(&repo))
                .map_or(&[][..], Vec::as_slice);
            observe(candidate, result, now, required)
        });
        let mut runs = self.lock();
        let Some(log) = (if observed.is_some() {
            Some(runs.entry(run).or_default())
        } else {
            runs.get_mut(&run)
        }) else {
            return;
        };
        if let Some(position) = log.outstanding.iter().position(|pending| *pending == tag) {
            log.outstanding.remove(position);
        }
        match observed {
            Some(Observation::View(view)) => {
                log.view = Some(view);
                log.checks = None;
            }
            Some(Observation::Checks(checks))
                if log.checks.is_none()
                    && log.view.is_some_and(|view| view.target == checks.target) =>
            {
                log.checks = Some(checks);
            }
            _ => {
                log.view = None;
                log.checks = None;
            }
        }
    }

    /// The run ended (done, failed or stopped).
    pub(crate) fn clear(&self, run: RunId) {
        self.lock().remove(&run);
    }

    /// The item for the review of `command`, a merge that is the next call the run makes.
    pub(crate) fn item_for(
        &self,
        run: RunId,
        call_id: &str,
        command: &str,
        cwd: &Path,
        access: ShellAccess,
        now: Instant,
    ) -> Option<RunVerification> {
        let merge = parse(command).filter(|parsed| parsed.kind == Kind::Merge)?;
        let cwd = cwd.to_str().filter(|cwd| cwd.len() <= MAX_CWD_BYTES)?;
        if !Path::new(cwd).is_absolute() {
            return None;
        }
        let target = Target {
            number: merge.number,
            repo: merge.repo,
            cwd: digest(cwd.as_bytes()),
            access: Access::of(access),
        };
        let tag = tag(call_id);
        let (view, checks) = {
            let runs = self.lock();
            let log = runs.get(&run)?;
            if log.overflow || log.outstanding.front() != Some(&tag) {
                return None;
            }
            (log.view?, log.checks.clone()?)
        };
        if view.target != target || checks.target != target || Some(view.head) != merge.head {
            return None;
        }
        let age = now.checked_duration_since(view.at)?;
        if age > MAX_AGE {
            return None;
        }
        Some(RunVerification {
            source: SOURCE,
            pull_request: target.number,
            repo: target.repo,
            view: ViewItem {
                age_seconds: age.as_secs(),
                state: view.state.as_str(),
                head_sha: hex(&view.head),
                is_draft: view.is_draft,
                mergeable: view.mergeable.map(Mergeable::as_str),
                merge_state_status: view.merge_state.map(MergeState::as_str),
                review_decision: view.decision.map(Decision::as_str),
            },
            checks: ChecksItem {
                age_seconds: now.saturating_duration_since(checks.at).as_secs(),
                pass: checks.counts[0],
                fail: checks.counts[1],
                pending: checks.counts[2],
                skipping: checks.counts[3],
                cancel: checks.counts[4],
                required_checks: checks.required,
            },
        })
    }
}

/// The `context.run_verification` item of a merge review: fixed keys, values extracted in code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RunVerification {
    source: &'static str,
    pull_request: u64,
    /// The repository the run's view and checks selected. Never sent; it only matches the
    /// final-review item to the same target.
    #[serde(skip)]
    repo: Option<[u8; 32]>,
    view: ViewItem,
    checks: ChecksItem,
}

impl RunVerification {
    /// The explicit repository, pull request and head this verification pins. `None` when the
    /// command named no repository.
    pub(super) fn review_target(&self) -> Option<super::final_reviews::Target> {
        Some(super::final_reviews::Target {
            repo: self.repo?,
            number: self.pull_request,
            head: head_sha(&self.view.head_sha)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ViewItem {
    age_seconds: u64,
    state: &'static str,
    head_sha: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_draft: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mergeable: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_state_status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review_decision: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ChecksItem {
    age_seconds: u64,
    pass: u32,
    fail: u32,
    pending: u32,
    skipping: u32,
    cancel: u32,
    /// Only for a repository with a configured list: each listed name and its state.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    required_checks: Vec<RequiredCheck>,
}

#[cfg(test)]
#[path = "run_verification_tests.rs"]
mod tests;
