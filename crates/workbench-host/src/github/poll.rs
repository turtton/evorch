//! Polling `gh` for the new issues, pull requests and discussions of each binding.
//!
//! One task per host makes one `gh` call at a time, so polling holds at most one of the
//! client's permits and tools keep the rest. A round reads one binding within a deadline and
//! commits what it read in one transaction, fenced by the binding state it started under. No
//! lock is held while `gh` runs. Only host facts are kept: never a title, a body or a URL.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use config::GithubBinding;
use serde::Deserialize;
use serde_json::Value;
use storage::github_binding::GithubExpect;
use storage::github_notice::{
    GITHUB_PENDING_MAX, GithubItemKind, GithubNoticeInput, GithubRoundOutcome, GithubRoundPlan,
    GithubScanRow, RoundCommit, github_author_withheld,
};
use tokio::time::Instant;

use super::gh::{
    self, GhClient, GhFailure, POLL_DEADLINE, POLL_STDOUT_LIMIT, VIEWER_DEADLINE,
    VIEWER_STDOUT_LIMIT,
};
use super::host::GithubHost;
use super::observe::GithubObservation;
use super::read::{author_key, usable_cursor};

const PAGE_MAX: usize = 50;
const PAGES_PER_TARGET: usize = 2;
const ROUND_DEADLINE_MAX: Duration = Duration::from_secs(300);
/// The longest the loop sleeps, so that a changed file is seen without a nudge.
const IDLE_WAIT: Duration = Duration::from_secs(60);
/// Polling stops while the account has fewer requests left than this.
const RATE_RESERVE: u64 = 1000;
const PAUSE_MAX: Duration = Duration::from_secs(3600);
/// The pause when `gh` does not say when the limit ends.
const PAUSE_UNKNOWN: Duration = Duration::from_secs(900);

const KINDS: [GithubItemKind; 3] = [
    GithubItemKind::Issue,
    GithubItemKind::PullRequest,
    GithubItemKind::Discussion,
];

macro_rules! page_query {
    ($connection:literal) => {
        concat!(
            "query($owner:String!,$name:String!,$first:Int!,$after:String){",
            "rateLimit{remaining resetAt} repository(owner:$owner,name:$name){",
            $connection,
            "(first:$first,after:$after,orderBy:{field:CREATED_AT,direction:ASC}){",
            "pageInfo{hasNextPage endCursor} ",
            "nodes{number url createdAt author{__typename login}}}}}"
        )
    };
}

macro_rules! baseline_query {
    ($connection:literal) => {
        concat!(
            "query($owner:String!,$name:String!){",
            "rateLimit{remaining resetAt} repository(owner:$owner,name:$name){",
            $connection,
            "(last:1,orderBy:{field:CREATED_AT,direction:ASC}){",
            "pageInfo{hasNextPage endCursor} ",
            "nodes{number url createdAt author{__typename login}}}}}"
        )
    };
}

pub(super) const VIEWER_QUERY: &str = "query{viewer{login} rateLimit{remaining resetAt}}";
pub(super) const ISSUES_PAGE_QUERY: &str = page_query!("issues");
pub(super) const PULL_REQUESTS_PAGE_QUERY: &str = page_query!("pullRequests");
pub(super) const DISCUSSIONS_PAGE_QUERY: &str = page_query!("discussions");
pub(super) const ISSUES_BASELINE_QUERY: &str = baseline_query!("issues");
pub(super) const PULL_REQUESTS_BASELINE_QUERY: &str = baseline_query!("pullRequests");
pub(super) const DISCUSSIONS_BASELINE_QUERY: &str = baseline_query!("discussions");

/// How one kind of item is queried, found in the answer and addressed.
struct Kind {
    page: &'static str,
    baseline: &'static str,
    connection: &'static str,
    path: &'static str,
}

const fn kind_of(kind: GithubItemKind) -> Kind {
    match kind {
        GithubItemKind::Issue => Kind {
            page: ISSUES_PAGE_QUERY,
            baseline: ISSUES_BASELINE_QUERY,
            connection: "issues",
            path: "issues",
        },
        GithubItemKind::PullRequest => Kind {
            page: PULL_REQUESTS_PAGE_QUERY,
            baseline: PULL_REQUESTS_BASELINE_QUERY,
            connection: "pullRequests",
            path: "pull",
        },
        GithubItemKind::Discussion => Kind {
            page: DISCUSSIONS_PAGE_QUERY,
            baseline: DISCUSSIONS_BASELINE_QUERY,
            connection: "discussions",
            path: "discussions",
        },
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection {
    page_info: PageInfo,
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    number: u64,
    url: String,
    created_at: Option<Value>,
    author: Option<Author>,
}

#[derive(Deserialize)]
struct Author {
    #[serde(rename = "__typename")]
    typename: Option<String>,
    login: Option<String>,
}

/// One repository and kind.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Target {
    /// `owner/name` in lower case.
    repo: String,
    kind: GithubItemKind,
}

/// The targets of `repos` in their fixed order.
fn targets(repos: &[String]) -> Vec<Target> {
    let mut repos: Vec<String> = repos.iter().map(|repo| repo.to_ascii_lowercase()).collect();
    repos.sort();
    repos.dedup();
    repos
        .iter()
        .flat_map(|repo| {
            KINDS.map(|kind| Target {
                repo: repo.clone(),
                kind,
            })
        })
        .collect()
}

/// A binding that is polled, as one observation saw it.
struct Eligible {
    expect: GithubExpect,
    thread: String,
    binding: GithubBinding,
}

/// The enabled, usable bindings that name an intake thread and are stored and not removed.
fn eligible(observation: &GithubObservation) -> BTreeMap<String, Eligible> {
    observation
        .settings
        .bindings
        .iter()
        .filter(|(_, binding)| binding.enabled)
        .filter_map(|(key, binding)| {
            let thread = binding.intake_thread.clone()?;
            let row = observation
                .rows
                .iter()
                .find(|row| row.binding_key == *key && !row.removed)?;
            let found = Eligible {
                expect: GithubExpect {
                    binding_key: key.clone(),
                    generation: row.generation,
                    config_revision: row.config_revision,
                },
                thread,
                binding: binding.clone(),
            };
            Some((key.clone(), found))
        })
        .collect()
}

/// Why a call gave nothing.
enum CallError {
    /// The round's deadline passed.
    RoundOver,
    GhUnavailable,
    RateLimited,
    /// An answer that cannot be used.
    Failed,
}

/// What a target's visit means for the round.
#[derive(PartialEq, Eq)]
enum Visit {
    Next,
    End,
}

/// What a round has read so far.
struct Reading {
    deadline: Instant,
    /// How many more notices the binding's store takes.
    room: usize,
    viewer: Option<String>,
    scans: Vec<GithubScanRow>,
    notices: Vec<GithubNoticeInput>,
}

/// What one iteration of the loop did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    /// One round ran.
    Ran,
    /// Nothing is due before this instant, unless the host is nudged.
    Sleep(Instant),
}

/// The poll task's state. All of it is lost with the process.
pub(super) struct Poller {
    host: Arc<GithubHost>,
    gh: GhClient,
    next_due: BTreeMap<String, Instant>,
    paused_until: Option<Instant>,
    /// Targets whose failure has been reported, by binding.
    failing: HashSet<(String, String)>,
    gh_unavailable: bool,
    unobservable: bool,
    commit_failed: bool,
    /// Told each time the loop goes to sleep, and until when.
    #[cfg(test)]
    pub(super) sleeping: Option<tokio::sync::mpsc::UnboundedSender<Instant>>,
}

impl Poller {
    pub(super) fn new(host: Arc<GithubHost>, gh: GhClient) -> Self {
        Self {
            host,
            gh,
            next_due: BTreeMap::new(),
            paused_until: None,
            failing: HashSet::new(),
            gh_unavailable: false,
            unobservable: false,
            commit_failed: false,
            #[cfg(test)]
            sleeping: None,
        }
    }

    /// Polls until the future is dropped.
    pub(super) async fn run(mut self) {
        loop {
            if let Step::Sleep(until) = self.step().await {
                #[cfg(test)]
                if let Some(sleeping) = &self.sleeping {
                    let _ = sleeping.send(until);
                }
                tokio::select! {
                    () = tokio::time::sleep_until(until) => {}
                    () = self.host.wake.notified() => {}
                }
            }
        }
    }

    /// Observes, then runs the round of the binding that has been due longest, or says until
    /// when nothing is to be done. A round moves its binding's due time into the future, so
    /// the loop cannot spin.
    pub(super) async fn step(&mut self) -> Step {
        let host = self.host.clone();
        let observed = tokio::task::spawn_blocking(move || host.observe()).await;
        let now = Instant::now();
        let Ok(Ok(observation)) = observed else {
            if !std::mem::replace(&mut self.unobservable, true) {
                self.host.report("github_poll_unobservable", "settings");
            }
            return Step::Sleep(now + IDLE_WAIT);
        };
        self.unobservable = false;
        let mut eligible = eligible(&observation);
        self.next_due.retain(|key, _| eligible.contains_key(key));
        for key in eligible.keys() {
            self.next_due.entry(key.clone()).or_insert(now);
        }
        if let Some(until) = self.paused_until.filter(|until| *until > now) {
            return Step::Sleep(until);
        }
        self.paused_until = None;
        let earliest = self
            .next_due
            .iter()
            .min_by_key(|(key, due)| (**due, (*key).clone()))
            .map(|(key, due)| (key.clone(), *due));
        match earliest {
            Some((key, due)) if due <= now => {
                if let Some(found) = eligible.remove(&key) {
                    let interval = Duration::from_secs(
                        u64::from(found.binding.poll_interval_minutes.max(1)) * 60,
                    );
                    self.round(&key, found, now + interval.min(ROUND_DEADLINE_MAX))
                        .await;
                    // Whatever the round's outcome.
                    self.next_due.insert(key, now + interval);
                }
                Step::Ran
            }
            Some((_, due)) => Step::Sleep(due.min(now + IDLE_WAIT)),
            None => Step::Sleep(now + IDLE_WAIT),
        }
    }

    fn paused(&self) -> bool {
        self.paused_until.is_some()
    }

    async fn round(&mut self, key: &str, found: Eligible, deadline: Instant) {
        let storage = self.host.storage.clone();
        let binding_key = key.to_owned();
        let planned =
            tokio::task::spawn_blocking(move || storage.github_round_plan(binding_key)).await;
        let Ok(Ok(plan)) = planned else {
            self.commit_failure(key);
            return;
        };
        let names_me = found
            .binding
            .ignore
            .iter()
            .chain(&found.binding.blocked)
            .any(|entry| entry == "@me");
        let mut reading = Reading {
            deadline,
            room: GITHUB_PENDING_MAX.saturating_sub(plan.pending),
            viewer: None,
            scans: Vec::new(),
            notices: Vec::new(),
        };
        // `@me` is resolved at every round, also of a binding that has no room, so that a
        // full store can still be delivered.
        let mut readable = true;
        if names_me {
            reading.viewer = self.resolve_viewer(key, deadline).await;
            readable = reading.viewer.is_some();
        }
        let mut rotation = plan.rotation;
        if readable {
            rotation = self.visit_all(key, &found, &plan, &mut reading).await;
        }
        self.commit(key, found, reading, rotation).await;
    }

    /// Visits the targets from the head, wrapping, and returns the next head.
    async fn visit_all(
        &mut self,
        key: &str,
        found: &Eligible,
        plan: &GithubRoundPlan,
        reading: &mut Reading,
    ) -> u64 {
        let targets = targets(&found.binding.repos);
        let count = targets.len() as u64;
        if count == 0 {
            return plan.rotation;
        }
        let head = plan.rotation % count;
        let mut visited = false;
        for target in targets
            .iter()
            .cycle()
            .skip(head as usize)
            .take(targets.len())
        {
            if reading.room == 0 || Instant::now() >= reading.deadline || self.paused() {
                break;
            }
            visited = true;
            let scan = plan
                .scans
                .iter()
                .find(|scan| scan.repo == target.repo && scan.kind == target.kind);
            if self.visit(key, found, target, scan, reading).await == Visit::End {
                break;
            }
        }
        if visited {
            (head + 1) % count
        } else {
            plan.rotation
        }
    }

    /// Baselines a target that has no scan row, or reads what is new after its cursor.
    async fn visit(
        &mut self,
        key: &str,
        found: &Eligible,
        target: &Target,
        scan: Option<&GithubScanRow>,
        reading: &mut Reading,
    ) -> Visit {
        let kind = kind_of(target.kind);
        let Some((owner, name)) = target.repo.split_once('/') else {
            return Visit::Next;
        };
        let label = format!("{}:{}", target.repo, target.kind.as_str());
        let mut cursor = scan.and_then(|scan| scan.cursor.clone());
        let pages = if scan.is_some() { PAGES_PER_TARGET } else { 1 };
        for _ in 0..pages {
            let first = reading.room.min(PAGE_MAX);
            let mut strings = vec![("owner", owner), ("name", name)];
            let (query, ints) = if scan.is_some() {
                if let Some(cursor) = cursor.as_deref() {
                    strings.push(("after", cursor));
                }
                (kind.page, vec![("first", first as u64)])
            } else {
                (kind.baseline, Vec::new())
            };
            let answer = self
                .call(query, &strings, &ints, reading.deadline, false)
                .await;
            let page = answer.and_then(|answer| {
                let limit = if scan.is_some() { first } else { 1 };
                page_of(&answer, &kind, &target.repo, limit, cursor.as_deref())
                    .ok_or(CallError::Failed)
            });
            let (connection, next) = match page {
                Ok(page) => page,
                Err(error) => return self.failed(key, &label, error),
            };
            self.failing.remove(&(key.to_owned(), label.clone()));
            let found_any = !connection.nodes.is_empty();
            if scan.is_some() {
                if !found_any {
                    break;
                }
                for node in connection.nodes {
                    judge(found, target, node, reading);
                }
            }
            cursor = next;
            reading
                .scans
                .retain(|scan| scan.repo != target.repo || scan.kind != target.kind);
            reading.scans.push(GithubScanRow {
                repo: target.repo.clone(),
                kind: target.kind,
                cursor: cursor.clone(),
            });
            if !connection.page_info.has_next_page
                || reading.room == 0
                || Instant::now() >= reading.deadline
                || self.paused()
            {
                break;
            }
        }
        Visit::Next
    }

    /// Who `@me` stands for now. `None` ends the round before any page: the answer is judged
    /// like a page's, and a reserve reached here pauses first.
    async fn resolve_viewer(&mut self, key: &str, deadline: Instant) -> Option<String> {
        let answer = self.call(VIEWER_QUERY, &[], &[], deadline, true).await;
        let login = answer.and_then(|answer| {
            answer
                .pointer("/data/viewer/login")
                .and_then(Value::as_str)
                .filter(|login| {
                    (1..=39).contains(&login.len())
                        && login
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
                .map(str::to_owned)
                .ok_or(CallError::Failed)
        });
        match login {
            Ok(login) => {
                self.failing.remove(&(key.to_owned(), "viewer".to_owned()));
                self.host.set_viewer(&login);
                (!self.paused()).then_some(login)
            }
            Err(error) => {
                self.failed(key, "viewer", error);
                None
            }
        }
    }

    /// Notes a failed call of `label` and says whether the round goes on.
    fn failed(&mut self, key: &str, label: &str, error: CallError) -> Visit {
        match error {
            CallError::RoundOver => Visit::End,
            CallError::GhUnavailable => {
                if !std::mem::replace(&mut self.gh_unavailable, true) {
                    self.host.report("github_gh_unavailable", key);
                }
                Visit::End
            }
            CallError::RateLimited => {
                self.pause(PAUSE_UNKNOWN);
                Visit::End
            }
            CallError::Failed => {
                if self.failing.insert((key.to_owned(), label.to_owned())) {
                    self.host
                        .report("github_poll_target_failed", &format!("{key} {label}"));
                }
                Visit::Next
            }
        }
    }

    fn pause(&mut self, length: Duration) {
        let until = Instant::now() + length.min(PAUSE_MAX);
        if self.paused_until.is_none() {
            self.host.report("github_poll_paused", "rate limit");
        }
        self.paused_until = Some(self.paused_until.map_or(until, |paused| paused.max(until)));
    }

    /// One `gh` call under the round's deadline, which also covers the wait for a permit.
    async fn call(
        &mut self,
        query: &str,
        strings: &[(&str, &str)],
        ints: &[(&str, u64)],
        deadline: Instant,
        viewer: bool,
    ) -> Result<Value, CallError> {
        let (call_deadline, limit) = if viewer {
            (VIEWER_DEADLINE, VIEWER_STDOUT_LIMIT)
        } else {
            (POLL_DEADLINE, POLL_STDOUT_LIMIT)
        };
        let gh = &self.gh;
        let made = tokio::time::timeout_at(deadline, async {
            let permit = gh.poll_permit().await?;
            Some(
                gh.graphql(permit, query, strings, ints, call_deadline, limit)
                    .await,
            )
        })
        .await;
        let stdout = match made {
            Err(_elapsed) => return Err(CallError::RoundOver),
            Ok(None) => return Err(CallError::GhUnavailable),
            Ok(Some(Err(error))) => {
                return Err(match gh::gh_failure(&error) {
                    GhFailure::RateLimited => CallError::RateLimited,
                    GhFailure::GhUnavailable => CallError::GhUnavailable,
                    GhFailure::Unavailable => CallError::Failed,
                });
            }
            Ok(Some(Ok(stdout))) => stdout,
        };
        self.gh_unavailable = false;
        let answer: Value = serde_json::from_slice(&stdout).map_err(|_| CallError::Failed)?;
        if gh::carries_errors(&answer) {
            return Err(CallError::Failed);
        }
        if let Some(pause) = reserve_pause(&answer) {
            self.pause(pause);
        }
        Ok(answer)
    }

    /// Commits the round and asks for a delivery to the binding's intake.
    async fn commit(&mut self, key: &str, found: Eligible, reading: Reading, rotation: u64) {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|since| i64::try_from(since.as_nanos()).ok())
            .unwrap_or(0);
        let commit = RoundCommit {
            expect: found.expect,
            intake_thread: found.thread.clone(),
            scans: reading.scans,
            notices: reading.notices,
            rotation,
            now_ns,
        };
        let storage = self.host.storage.clone();
        let committed =
            tokio::task::spawn_blocking(move || storage.github_commit_round(commit)).await;
        let Ok(Ok(tx)) = committed else {
            self.commit_failure(key);
            return;
        };
        self.commit_failed = false;
        for diagnostic in &tx.diagnostics {
            self.host.report(diagnostic.code, &diagnostic.detail());
        }
        if matches!(tx.outcome, GithubRoundOutcome::Committed { .. })
            && let Some(runtime) = self.host.parts.runtime.upgrade()
        {
            runtime.schedule_github_delivery(&found.thread);
        }
    }

    fn commit_failure(&mut self, key: &str) {
        if !std::mem::replace(&mut self.commit_failed, true) {
            self.host.report("github_poll_commit_failed", key);
        }
    }
}

/// The nodes of an answer and the cursor that follows them, or `None` when the answer cannot
/// be trusted: more nodes than asked for, nodes without a cursor that moves forward, or a
/// node of another repository (a renamed one answers under its old name).
fn page_of(
    answer: &Value,
    kind: &Kind,
    repo: &str,
    limit: usize,
    after: Option<&str>,
) -> Option<(Connection, Option<String>)> {
    let connection = answer.pointer(&format!("/data/repository/{}", kind.connection))?;
    let connection: Connection = serde_json::from_value(connection.clone()).ok()?;
    if connection.nodes.len() > limit {
        return None;
    }
    for node in &connection.nodes {
        let url = format!("https://github.com/{repo}/{}/{}", kind.path, node.number);
        let numbered = i32::try_from(node.number).is_ok_and(|number| number > 0);
        if !numbered || !node.url.eq_ignore_ascii_case(&url) {
            return None;
        }
    }
    if connection.nodes.is_empty() {
        return Some((connection, None));
    }
    let next = connection.page_info.end_cursor.clone()?;
    if !usable_cursor(&next, after) {
        return None;
    }
    Some((connection, Some(next)))
}

/// Keeps `node` as a notice unless the binding's lists withhold its author.
fn judge(found: &Eligible, target: &Target, node: Node, reading: &mut Reading) {
    let author = node
        .author
        .and_then(|author| author_key(author.typename.as_deref(), author.login.as_deref()));
    if github_author_withheld(
        author.as_deref(),
        &found.binding.ignore,
        &found.binding.blocked,
        reading.viewer.as_deref(),
    ) {
        return;
    }
    let Ok(number) = u32::try_from(node.number) else {
        return;
    };
    let created_at = node
        .created_at
        .as_ref()
        .and_then(Value::as_str)
        .filter(|text| chrono::DateTime::parse_from_rfc3339(text).is_ok())
        .map(str::to_owned);
    reading.notices.push(GithubNoticeInput {
        repo: target.repo.clone(),
        kind: target.kind,
        number,
        created_at,
        author_login: author,
    });
    reading.room = reading.room.saturating_sub(1);
}

/// How long to pause because the answer says the reserve is reached.
fn reserve_pause(answer: &Value) -> Option<Duration> {
    let remaining = answer
        .pointer("/data/rateLimit/remaining")
        .and_then(Value::as_u64)?;
    if remaining >= RATE_RESERVE {
        return None;
    }
    let reset = answer
        .pointer("/data/rateLimit/resetAt")
        .and_then(Value::as_str)
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .and_then(|reset| {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
            let reset = Duration::from_secs(u64::try_from(reset.timestamp()).ok()?);
            Some(reset.saturating_sub(now))
        });
    Some(reset.unwrap_or(PAUSE_UNKNOWN))
}

#[cfg(test)]
#[path = "poll_tests.rs"]
mod tests;
