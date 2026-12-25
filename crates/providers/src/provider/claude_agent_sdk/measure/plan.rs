//! The measurement itself (ADR 0048 stage 2): which calls are made, in which order, under which
//! reservation, and what ends it. Nothing here sends anything without a [`Start`] that a person
//! filled in, and nothing sends twice: a failed call is a stop, never a retry.
//!
//! Order: A1 → B1 (serial, new independent sessions). If the pair can be judged, A2 → B2 (serial).
//! If it cannot (and only then, before any follow-up is sent) one repeat of the whole pair with
//! unused markers in new sessions is allowed, when the K11 answer included it and four more SDK
//! attempts and the time for them are left. A pair that cannot be judged and is not repeated, a
//! repeated pair that cannot be judged either, and every failed or short follow-up end the whole
//! measurement: no parallel pair and no native comparison follows. After a passing pair the two
//! sessions get one ordinary follow-up each at the same time, and then, if permitted, the native
//! comparison runs serially.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    ChatRequest, ContentBlock, Message, ProviderError, Role, provider::claude_agent_sdk::AccountId,
};

use super::{
    budget::{Backend, Budget, CALL_TIME, Refused, SDK_ATTEMPTS, WINDOW},
    driver::{CallOutput, Done, Driver},
    fixture::{self, FIXTURE_VERSION, FOLLOW_UP, FOLLOW_UP_AGAIN, Lines, MAX_OUTPUT_TOKENS, Side},
    judge::{self, Call, LaterTurn, Reported},
    sheet::{Record, Sheet, SheetError},
    stop::{self, StopReason},
};

/// What the person who allowed the measurement filled in. Nothing starts without all of it.
#[derive(Debug, Clone)]
pub struct Start {
    /// The question the allowance was given in (`question-` and hex digits).
    pub question_id: String,
    /// The dedicated profile's credential store.
    pub store: PathBuf,
    /// The account chosen for this measurement (`acct-` and 32 hex digits).
    pub expected_account: String,
    /// Where the private sheet goes.
    pub sheet_dir: PathBuf,
    /// When the window of the allowance began: the first official connection made for it, the
    /// login that was made for it included. The measurement ends `window` after this, and
    /// the time already used is not given back.
    pub began_at: SystemTime,
    /// The length of the allowance, at most [`WINDOW`].
    pub window: Duration,
    /// The native comparison was permitted.
    pub native: bool,
    /// The one repeat of a pair that cannot be judged was included in the allowance.
    pub repeat: bool,
    /// The person confirmed on the contract screen that Extra Usage is off for the account.
    pub extra_usage_off_confirmed: bool,
    /// What the ordinary window's `allowed_warning` does: stop (the default) or, when the person
    /// chose it for this measurement, only be recorded.
    pub quota_warning: stop::QuotaWarningPolicy,
}

#[derive(Debug, thiserror::Error)]
pub enum StartRefusal {
    #[error("the allowance names no question: {0:?} is not a question id")]
    NoQuestion(String),
    #[error("the credential store {0} is not an absolute path")]
    StoreNotAbsolute(PathBuf),
    #[error("the expected account is not an account digest")]
    NoAccount,
    #[error("the person has not confirmed that Extra Usage is off for the account")]
    ExtraUsageNotConfirmed,
    #[error("the window of {0:?} is empty or longer than the allowance, or began in the future")]
    Window(Duration),
    #[error("{0:?} of the window is left, which is not enough for a call")]
    Expired(Duration),
    #[error(transparent)]
    Sheet(#[from] SheetError),
}

/// A start that was checked: the account, the sheet, and the budget exist.
pub struct Armed {
    pub account: AccountId,
    start: Start,
    sheet: Sheet,
}

#[cfg(test)]
impl Armed {
    /// An armed start over a sheet the test made, skipping the checks of [`Start::arm`].
    pub(super) fn over(start: Start, sheet: Sheet) -> Self {
        Self {
            account: AccountId::parse(&start.expected_account).expect("a digest"),
            start,
            sheet,
        }
    }
}

impl Start {
    /// What is left of the window now.
    pub fn remaining(&self) -> Duration {
        (self.began_at + self.window)
            .duration_since(SystemTime::now())
            .unwrap_or_default()
    }

    /// Checks everything a measurement needs before it may start, and creates its sheet.
    /// `keep_out` are the paths the sheet may not be inside (the transcripts, the temporary
    /// directory); the credential store is always one.
    ///
    /// # Errors
    /// The first thing that is missing or wrong; nothing was started.
    pub fn arm(self, keep_out: &[&Path]) -> Result<Armed, StartRefusal> {
        let hex = self.question_id.strip_prefix("question-");
        if !hex
            .is_some_and(|h| h.len() >= 8 && h.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        {
            return Err(StartRefusal::NoQuestion(self.question_id));
        }
        if !self.store.is_absolute() {
            return Err(StartRefusal::StoreNotAbsolute(self.store));
        }
        let account = AccountId::parse(&self.expected_account).ok_or(StartRefusal::NoAccount)?;
        if !self.extra_usage_off_confirmed {
            return Err(StartRefusal::ExtraUsageNotConfirmed);
        }
        if self.window.is_zero()
            || self.window > WINDOW
            || self.began_at > SystemTime::now() + Duration::from_secs(5)
        {
            return Err(StartRefusal::Window(self.window));
        }
        let remaining = self.remaining();
        if remaining < CALL_TIME {
            return Err(StartRefusal::Expired(remaining));
        }
        let mut forbidden = vec![self.store.as_path()];
        forbidden.extend_from_slice(keep_out);
        let mut sheet = Sheet::create(
            &self.sheet_dir,
            &format!("{}.jsonl", self.question_id),
            &forbidden,
        )?;
        sheet.append(&Record::Start {
            question: self.question_id.clone(),
            fixture: FIXTURE_VERSION,
            sdk_attempts: SDK_ATTEMPTS,
            native_attempts: if self.native {
                super::budget::NATIVE_ATTEMPTS
            } else {
                0
            },
            window_secs: self.window.as_secs(),
            began_unix_secs: self
                .began_at
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            remaining_secs: remaining.as_secs(),
            repeat_permitted: self.repeat,
            quota_warning: self.quota_warning.word(),
        })?;
        Ok(Armed {
            account,
            start: self,
            sheet,
        })
    }
}

/// How the measurement ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    /// Everything that was permitted ran.
    Completed,
    /// Stopped by `reason`; nothing was sent after it.
    Stopped(StopReason),
    /// The sheet could not be written; nothing was sent after.
    SheetFailed,
}

/// One call of the report.
#[derive(Debug, Clone)]
pub struct CallLine {
    pub label: String,
    pub backend: Backend,
    pub completed: bool,
    pub stop: Option<StopReason>,
    pub total_input: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_creation: Option<u64>,
    pub output: Option<u64>,
    pub first_delta: Option<Duration>,
    pub total: Duration,
}

/// What the measurement did.
#[derive(Debug)]
pub struct Report {
    pub ending: Ending,
    pub calls: Vec<CallLine>,
    pub sdk_left: u32,
    pub native_left: u32,
    pub unmeasured: Vec<&'static str>,
    /// The cache check passed: A2 and B2 each read what their line asks, with their own answers.
    pub cache_passed: Option<bool>,
    /// The parallel pair, as far as it was sent.
    pub parallel: Option<Parallel>,
    /// Every session of the measurement was ended and the retirement of each confirmed its
    /// processes gone (not: the session table is empty).
    pub reclaimed: bool,
    /// The refusals of the credential the host confirmed.
    pub refusals_confirmed: u32,
    /// The most resends of the CLI those refusals can have caused: a maximum, not a count.
    pub resends_max_expected: u32,
    pub sheet: PathBuf,
}

/// What the parallel pair showed. It is never a "2/2": whether the service processed the two
/// calls together is not something the host can observe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parallel {
    /// Both calls came back.
    pub completed: bool,
    /// Each answer contains its own session's marker value (and neither contains the other's).
    pub not_crossed: bool,
    pub upstream_overlap: UpstreamOverlap,
    /// What A3 read of A's history (`None` when it did not come back).
    pub a_third_turn: Option<LaterTurn>,
    /// What B3 read of B's history (`None` when it did not come back).
    pub b_third_turn: Option<LaterTurn>,
}

impl Parallel {
    /// Both third turns came back and each read past its session's first entry to the line of
    /// its previous request: the part of the cache check the second turns cannot show.
    pub fn third_turns_hold(&self) -> bool {
        matches!(
            (self.a_third_turn, self.b_third_turn),
            (Some(a), Some(b)) if a.holds() && b.holds()
        )
    }
}

/// Whether the two calls of the parallel pair were processed together at the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamOverlap {
    /// The pair was sent and nothing observes the service's processing: the host's own waiting
    /// times are not evidence of it.
    Unconfirmed,
    /// The pair was not sent.
    NotMeasured,
}

/// One session of a pair: its run and its conversation so far.
struct Session {
    run: String,
    side: Side,
    lines: Lines,
    conversation: Vec<Message>,
    first: Option<Call>,
    /// The follow-up's call (A2, B2), kept for the judgement of the turn after it.
    second: Option<Call>,
}

fn user(text: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: text.to_owned(),
        }],
    }
}

/// How the harness paces itself.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// The least time between two serial sends (the first send of a pair excepted).
    pub gap: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            gap: Duration::from_secs(30),
        }
    }
}

pub struct Harness<'a> {
    start: Start,
    sheet: Sheet,
    budget: Budget,
    sdk: &'a dyn Driver,
    native: Option<&'a dyn Driver>,
    pace: Pace,
    seq: u32,
    last_send: Option<Instant>,
    /// The cumulative total input the planned model had at the end of each run's last call.
    model_totals: HashMap<String, u64>,
    calls: Vec<CallLine>,
    unmeasured: Vec<&'static str>,
    ended: Option<Ending>,
    /// The agreed end of the measurement; no call outlives it.
    deadline: Instant,
    /// The runs that hold a session, until they are ended.
    runs: Vec<(Backend, String)>,
    reclaimed: bool,
}

impl<'a> Harness<'a> {
    pub fn new(
        armed: Armed,
        sdk: &'a dyn Driver,
        native: Option<&'a dyn Driver>,
        pace: Pace,
    ) -> Self {
        let Armed { start, sheet, .. } = armed;
        let now = Instant::now();
        let remaining = start.remaining();
        let budget = Budget::new(start.native, now, remaining);
        Self {
            deadline: now + remaining.min(WINDOW),
            runs: Vec::new(),
            reclaimed: true,
            start,
            sheet,
            budget,
            sdk,
            native,
            pace,
            seq: 0,
            last_send: None,
            model_totals: HashMap::new(),
            calls: Vec::new(),
            unmeasured: Vec::new(),
            ended: None,
        }
    }

    /// Runs the measurement to its end.
    pub async fn run(mut self) -> Report {
        if self.start.native && self.native.is_none() {
            self.unmeasured.push("native");
            let _ = self.note_unmeasured("native", "the native driver was not given");
            self.start.native = false;
            self.budget = Budget::new(false, Instant::now(), self.start.remaining());
        }
        let cache = if self.local_check().await {
            self.cache_check().await
        } else {
            CacheOutcome {
                passed: None,
                verdict: None,
            }
        };
        let mut parallel = None;
        if let Some(sessions) = cache.passed {
            parallel = self.parallel(sessions).await;
            if self.ended.is_none() && self.start.native {
                self.native_comparison().await;
            } else if self.ended.is_none() {
                self.unmeasured.push("native");
            }
        }
        // Whatever ended the measurement, the sessions are ended and their processes confirmed gone
        // before anything of the run's directory is removed.
        self.reclaim(None, "end").await;
        let ending = self.ended.clone().unwrap_or(Ending::Completed);
        let reason = match &ending {
            Ending::Completed => "completed".to_owned(),
            Ending::Stopped(reason) => format!("{reason:?}"),
            Ending::SheetFailed => "sheet_failed".to_owned(),
        };
        let _ = self.sheet.append(&Record::End {
            reason,
            sent: self.budget.sent(),
            sdk_left: self.budget.left(Backend::Sdk),
            native_left: self.budget.left(Backend::Native),
            refusals_confirmed: self.budget.refusals_confirmed(),
            resends_max_expected: self.budget.resends_max_expected(),
        });
        Report {
            reclaimed: self.reclaimed,
            refusals_confirmed: self.budget.refusals_confirmed(),
            resends_max_expected: self.budget.resends_max_expected(),
            ending,
            calls: self.calls,
            sdk_left: self.budget.left(Backend::Sdk),
            native_left: self.budget.left(Backend::Native),
            unmeasured: self.unmeasured,
            cache_passed: cache.verdict,
            parallel,
            sheet: self.sheet.path().to_path_buf(),
        }
    }

    /// The host side of each backend that will be used is checked locally, and the result is
    /// written to the sheet, before anything is reserved. A missing piece ends the measurement
    /// with nothing reserved and nothing sent.
    async fn local_check(&mut self) -> bool {
        let mut problem = self.sdk.preflight().await.err();
        if problem.is_none()
            && self.start.native
            && let Some(native) = self.native
        {
            problem = native.preflight().await.err();
        }
        let written = self.sheet.append(&Record::Preflight {
            passed: problem.is_none(),
            problem,
        });
        if written.is_err() {
            self.ended = Some(Ending::SheetFailed);
            self.budget.stop();
            return false;
        }
        match problem {
            Some(word) => {
                self.end(StopReason::LocalCheck(word));
                false
            }
            None => true,
        }
    }

    fn note_unmeasured(&mut self, what: &'static str, why: &str) -> Result<(), SheetError> {
        self.sheet.append(&Record::Unmeasured {
            what,
            why: why.to_owned(),
        })
    }

    /// Ends the whole measurement: nothing more is reserved.
    fn end(&mut self, reason: StopReason) {
        self.budget.stop();
        if self.ended.is_none() {
            self.ended = Some(Ending::Stopped(reason));
        }
    }

    /// Ends the sessions of the runs that start with `prefix` (all of them without one) and waits
    /// until their processes are gone. A session that cannot be confirmed gone is reported, and
    /// nothing new is started after it.
    async fn reclaim(&mut self, prefix: Option<&str>, when: &'static str) -> bool {
        let (mut sdk, mut native) = (Vec::new(), Vec::new());
        self.runs.retain(|(backend, run)| {
            if prefix.is_some_and(|p| !run.starts_with(p)) {
                return true;
            }
            match backend {
                Backend::Sdk => sdk.push(run.clone()),
                Backend::Native => native.push(run.clone()),
            }
            false
        });
        let runs = sdk.len() + native.len();
        let mut unconfirmed = Vec::new();
        if !sdk.is_empty() {
            unconfirmed.extend(self.sdk.release(&sdk).await);
        }
        if !native.is_empty() {
            unconfirmed.extend(self.driver(Backend::Native).release(&native).await);
        }
        let confirmed = unconfirmed.is_empty();
        if runs > 0 {
            if !confirmed {
                self.reclaimed = false;
            }
            if self
                .sheet
                .append(&Record::Reclaimed {
                    when,
                    runs,
                    confirmed,
                    unconfirmed,
                })
                .is_err()
            {
                self.ended.get_or_insert(Ending::SheetFailed);
                self.budget.stop();
            }
        }
        confirmed
    }

    fn note_run(&mut self, backend: Backend, run: &str) {
        if !self.runs.iter().any(|(b, r)| *b == backend && r == run) {
            self.runs.push((backend, run.to_owned()));
        }
    }

    /// One send that does not outlive the agreed end of the measurement. A call cut by it has
    /// an outcome nobody knows: it is reported as a timeout and stays in the denominator.
    async fn send_bounded(
        driver: &dyn Driver,
        deadline: Instant,
        request: &ChatRequest,
    ) -> CallOutput {
        let began = Instant::now();
        match tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            driver.send(request),
        )
        .await
        {
            Ok(output) => output,
            Err(_) => CallOutput {
                result: Err(ProviderError::Timeout),
                signals: Vec::new(),
                signals_lost: false,
                first_delta: None,
                total: began.elapsed(),
                began,
                ended: Instant::now(),
                cut: true,
                launch_failure: None,
            },
        }
    }

    async fn pause(&mut self) {
        if let Some(last) = self.last_send {
            let wait = self
                .pace
                .gap
                .saturating_sub(last.elapsed())
                .min(self.budget.remaining(Instant::now()));
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
    }

    /// The cache check: the first pair, its one repeat when allowed, and the follow-ups.
    async fn cache_check(&mut self) -> CacheOutcome {
        let first = self.pair(1, fixture::PRIMARY).await;
        match first {
            PairResult::Passed(sessions) => CacheOutcome {
                passed: Some(*sessions),
                verdict: Some(true),
            },
            PairResult::Failed => CacheOutcome {
                passed: None,
                verdict: Some(false),
            },
            PairResult::Stopped => CacheOutcome {
                passed: None,
                verdict: None,
            },
            PairResult::Unjudgeable => {
                // Only before any follow-up was sent, only once, only if it was allowed and the
                // four calls and their time are left.
                let time_needed = super::budget::CALL_TIME * 4;
                let can_repeat = self.start.repeat
                    && self.budget.left(Backend::Sdk) >= 4
                    && self.budget.remaining(Instant::now()) >= time_needed;
                if !can_repeat {
                    self.unmeasured.push("cache");
                    self.end(StopReason::Unjudgeable);
                    return CacheOutcome {
                        passed: None,
                        verdict: None,
                    };
                }
                // The first pair is ended and confirmed gone before the second one starts: the
                // resident sessions are never more than the two that are being measured.
                if !self.reclaim(Some("stage2-1-"), "before_repeat").await {
                    self.unmeasured.push("cache");
                    self.end(StopReason::NotReclaimed);
                    return CacheOutcome {
                        passed: None,
                        verdict: None,
                    };
                }
                match self.pair(2, fixture::REPEAT).await {
                    PairResult::Passed(sessions) => CacheOutcome {
                        passed: Some(*sessions),
                        verdict: Some(true),
                    },
                    PairResult::Failed => CacheOutcome {
                        passed: None,
                        verdict: Some(false),
                    },
                    PairResult::Stopped => CacheOutcome {
                        passed: None,
                        verdict: None,
                    },
                    PairResult::Unjudgeable => {
                        self.unmeasured.push("cache");
                        self.end(StopReason::UnjudgeableTwice);
                        CacheOutcome {
                            passed: None,
                            verdict: None,
                        }
                    }
                }
            }
        }
    }

    fn session(attempt: u32, side: Side, lines: Lines) -> Session {
        Session {
            run: format!("stage2-{attempt}-{}", side.label()),
            side,
            lines,
            conversation: vec![user(&fixture::first_input(side, lines))],
            first: None,
            second: None,
        }
    }

    async fn pair(&mut self, attempt: u32, lines: Lines) -> PairResult {
        let mut a = Self::session(attempt, Side::A, lines);
        let mut b = Self::session(attempt, Side::B, lines);
        for session in [&mut a, &mut b] {
            let label = format!("{}1", session.side.label());
            self.pause().await;
            match self.serial(Backend::Sdk, &label, session).await {
                Some(call) => session.first = Some(call),
                None => return PairResult::Stopped,
            }
        }
        let (Some(a1), Some(b1)) = (a.first, b.first) else {
            return PairResult::Stopped;
        };
        let judged = judge::judge_pair(&a1, &b1);
        let reasons: Vec<String> = judged
            .as_ref()
            .err()
            .map(|why| why.iter().map(|w| format!("{w:?}")).collect())
            .unwrap_or_default();
        if self
            .sheet
            .append(&Record::Pair {
                attempt,
                judgeable: judged.is_ok(),
                reasons,
                total_a: a1.total_input,
                total_b: b1.total_input,
                read_a1: a1.read,
                shared_hit_b1: b1.read,
            })
            .is_err()
        {
            self.ended = Some(Ending::SheetFailed);
            self.budget.stop();
            return PairResult::Stopped;
        }
        if judged.is_err() {
            return PairResult::Unjudgeable;
        }
        // A2 first; a follow-up that falls short or answers with the other session's marker
        // ends the whole measurement before B2 is sent.
        for (session, first) in [(&mut a, a1), (&mut b, b1)] {
            self.pause().await;
            let label = format!("{}2", session.side.label());
            let Some((call, answer)) = self
                .follow_up(Backend::Sdk, &label, session, FOLLOW_UP)
                .await
            else {
                return PairResult::Stopped;
            };
            session.second = Some(call);
            let judged =
                judge::judge_follow_up(&first, &call, session.side, session.lines, &answer);
            if self
                .sheet
                .append(&Record::FollowUp {
                    attempt,
                    side: session.side.label(),
                    read: call.read,
                    short_by: judged.short_by,
                    own_value_present: judged.own_value_present,
                    other_value_present: judged.other_value_present,
                })
                .is_err()
            {
                self.ended = Some(Ending::SheetFailed);
                self.budget.stop();
                return PairResult::Stopped;
            }
            if !judged.passes() {
                self.end(StopReason::CacheFailed);
                return PairResult::Failed;
            }
        }
        PairResult::Passed(Box::new((a, b)))
    }

    /// One serial call that opens a session.
    async fn serial(
        &mut self,
        backend: Backend,
        label: &str,
        session: &mut Session,
    ) -> Option<Call> {
        let conversation = session.conversation.clone();
        let outcome = self
            .one(backend, label, &session.run, &conversation)
            .await?;
        session.conversation.push(outcome.1.message.clone());
        Some(outcome.0)
    }

    /// One serial follow-up of a session; returns its call and the text of its answer.
    async fn follow_up(
        &mut self,
        backend: Backend,
        label: &str,
        session: &mut Session,
        text: &str,
    ) -> Option<(Call, String)> {
        session.conversation.push(user(text));
        let conversation = session.conversation.clone();
        let (call, done) = self
            .one(backend, label, &session.run, &conversation)
            .await?;
        session.conversation.push(done.message.clone());
        Some((call, done.text))
    }

    fn driver(&self, backend: Backend) -> &'a dyn Driver {
        match backend {
            Backend::Sdk => self.sdk,
            Backend::Native => self.native.unwrap_or(self.sdk),
        }
    }

    /// Reserves, writes the sheet, sends, writes the sheet again and judges what came back.
    async fn one(
        &mut self,
        backend: Backend,
        label: &str,
        run: &str,
        conversation: &[Message],
    ) -> Option<(Call, Done)> {
        let driver = self.driver(backend);
        let request = driver.request(run, conversation);
        let bytes = serde_json::to_vec(&request).map_or(usize::MAX, |v| v.len());
        let started = Instant::now();
        if !self.reserve(backend, &[label], &[bytes], MAX_OUTPUT_TOKENS, started) {
            return None;
        }
        self.note_run(backend, run);
        self.last_send = Some(started);
        let output = Self::send_bounded(driver, self.deadline, &request).await;
        let seq = self.seq;
        self.settle(seq, backend, label, run, driver, output)
    }

    /// Reserves `labels.len()` sends together and writes each its `Reserved` record.
    fn reserve(
        &mut self,
        backend: Backend,
        labels: &[&str],
        bytes: &[usize],
        output_limit: u64,
        now: Instant,
    ) -> bool {
        let count = u32::try_from(labels.len()).unwrap_or(u32::MAX);
        match self
            .budget
            .reserve(backend, count, bytes, output_limit, now)
        {
            Ok(_) => {}
            Err(refused) => {
                let reason = match refused {
                    Refused::InputBytesOver { .. } => StopReason::InputBytesOver,
                    Refused::Stopped => return false,
                    _ => StopReason::BudgetUsed,
                };
                self.end(reason);
                return false;
            }
        }
        for (label, bytes) in labels.iter().zip(bytes) {
            self.seq += 1;
            let record = Record::Reserved {
                seq: self.seq,
                label: (*label).to_owned(),
                backend: backend_word(backend),
                slots: count,
                input_bytes: *bytes,
                output_limit,
                attempts_left_after: self.budget.left(backend),
                elapsed_ms: millis(self.budget.elapsed(now)),
            };
            if self.sheet.append(&record).is_err() {
                // Reserved but not written: the send is not made.
                self.ended = Some(Ending::SheetFailed);
                self.budget.stop();
                return false;
            }
        }
        true
    }

    /// Judges what came back of one send, writes its record, and stops on anything it shows.
    fn settle(
        &mut self,
        seq: u32,
        backend: Backend,
        label: &str,
        run: &str,
        driver: &dyn Driver,
        output: CallOutput,
    ) -> Option<(Call, Done)> {
        // What did not arrive is recorded for a failed call as for a finished one.
        let mut not_observed: Vec<&'static str> = if driver.reports_signals() {
            stop::unobserved(&output.signals)
        } else {
            vec![
                "rate_limit_window",
                "overage",
                "model_usage",
                "retry_notice",
            ]
        };
        let mut missing = Vec::new();
        let (began_ms, ended_ms) = (
            millis(self.budget.elapsed(output.began)),
            millis(self.budget.elapsed(output.ended)),
        );
        let observed = if driver.reports_signals() {
            stop::observed(&output.signals)
        } else {
            stop::Observed::default()
        };
        let mut refusal: Option<&'static str> = None;
        let cut = output.cut;
        let mut line = CallLine {
            label: label.to_owned(),
            backend,
            completed: false,
            stop: None,
            total_input: None,
            cache_read: None,
            cache_creation: None,
            output: None,
            first_delta: output.first_delta,
            total: output.total,
        };
        let mut judged: Option<(Call, Done)> = None;
        let mut stop = None;
        let mut failure_class = None;
        let mut launch_word = None;
        let outcome;
        match output.result {
            Err(error) => {
                failure_class = Some(stop::failure_class(&error, cut));
                launch_word = output.launch_failure.map(|note| note.failure.word());
                // A launch that failed before any process of it existed cannot have sent
                // anything. A cut call is not one: its outcome is not known.
                let not_sent = !cut
                    && output
                        .launch_failure
                        .is_some_and(|note| !note.spawn_attempted);
                let reason = if cut {
                    StopReason::Deadline
                } else if not_sent {
                    StopReason::NotSent
                } else {
                    stop::from_error(&error)
                };
                if reason == StopReason::Unauthorized {
                    // What the host confirmed is a refusal. The CLI's own resends are no attempts
                    // (the allowance counts one per permission) and the host cannot count them:
                    // the pinned maximum is noted for the refusal, and the refusal ends the
                    // whole measurement below.
                    self.budget
                        .note_refusal(super::budget::REFUSED_CREDENTIAL_RESENDS);
                    refusal = Some("final_401");
                }
                outcome = match reason {
                    StopReason::NotSent => "failed_not_sent",
                    StopReason::Failed(None) | StopReason::Deadline => "unknown",
                    _ => "failed",
                };
                stop = Some(reason);
            }
            Ok(done) => {
                outcome = "completed";
                let signals_ok = driver.reports_signals();
                if signals_ok {
                    // A 401 the CLI told of is a refusal even when the send went through the
                    // second time: success does not undo it.
                    if observed
                        .retry_notice
                        .as_ref()
                        .is_some_and(|notice| notice.error_status == Some(401))
                    {
                        self.budget
                            .note_refusal(super::budget::REFUSED_CREDENTIAL_RESENDS);
                        refusal = Some("retried_401");
                    }
                    if output.signals_lost {
                        stop = Some(StopReason::SignalLost);
                    }
                    if stop.is_none() {
                        stop = output.signals.iter().find_map(|signal| {
                            stop::from_signal_with(signal, driver.model(), self.start.quota_warning)
                        });
                    }
                }
                let reported = if signals_ok {
                    stop::reported_of(&output.signals)
                } else if done.host_usage_reported {
                    // The native client's usage has no way to say a count is missing.
                    not_observed.push("missing_count_detection");
                    Some(Reported {
                        input: Some(done.host_total_input.saturating_sub(done.host_cache_read)),
                        output: Some(done.host_output),
                        read: Some(done.host_cache_read),
                        creation: Some(0),
                    })
                } else {
                    None
                };
                let call = match reported {
                    None => {
                        missing.push("usage");
                        stop.get_or_insert(StopReason::UsageMissing(vec!["usage"]));
                        None
                    }
                    Some(reported) => match reported.complete() {
                        Err(names) => {
                            missing.extend(names.iter().copied());
                            stop.get_or_insert(StopReason::UsageMissing(names));
                            None
                        }
                        Ok(call) => Some(call),
                    },
                };
                if let Some(call) = call {
                    line.total_input = Some(call.total_input);
                    line.cache_read = Some(call.read);
                    line.cache_creation = Some(call.creation);
                    line.output = Some(call.output);
                    if signals_ok && call.total_input != done.host_total_input {
                        stop.get_or_insert(StopReason::UsageMismatch);
                    }
                    if signals_ok {
                        match stop::model_total(&output.signals, driver.model()) {
                            Some(cumulative) => {
                                let before = self
                                    .model_totals
                                    .insert(run.to_owned(), cumulative)
                                    .unwrap_or(0);
                                if cumulative.checked_sub(before) != Some(call.total_input) {
                                    stop.get_or_insert(StopReason::AuxiliaryInference);
                                }
                            }
                            // The models arrived without the counts the check needs.
                            None if !not_observed.contains(&"model_usage") => {
                                not_observed.push("model_usage_counts");
                            }
                            None => {}
                        }
                    }
                    if done.asks_for_tool {
                        stop.get_or_insert(StopReason::UnexpectedToolCall);
                    }
                    if call.output > MAX_OUTPUT_TOKENS {
                        stop.get_or_insert(StopReason::OutputOverLimit);
                    }
                    if self.budget.report(call.total_input) {
                        stop.get_or_insert(StopReason::InputLine);
                    }
                    if stop.is_none() {
                        line.completed = true;
                        judged = Some((call, done));
                    }
                }
            }
        }
        line.stop.clone_from(&stop);
        let record = Record::Result {
            seq,
            label: label.to_owned(),
            outcome,
            stop: stop.as_ref().map(|s| format!("{s:?}")),
            failure_class,
            launch_failure: launch_word,
            total_input: line.total_input,
            cache_read: line.cache_read,
            cache_creation: line.cache_creation,
            output: line.output,
            first_delta_ms: line.first_delta.map(millis),
            total_ms: Some(millis(line.total)),
            missing,
            not_observed,
            began_ms,
            ended_ms,
            refusal,
            resends_max_expected: if refusal.is_some() {
                super::budget::REFUSED_CREDENTIAL_RESENDS
            } else {
                0
            },
            arrivals_observed: None,
            observed: Box::new(observed),
        };
        self.calls.push(line);
        if self.sheet.append(&record).is_err() {
            self.ended = Some(Ending::SheetFailed);
            self.budget.stop();
            return None;
        }
        if let Some(reason) = stop {
            self.end(reason);
            return None;
        }
        judged
    }

    /// The parallel pair: one more ordinary follow-up of each passing session, sent together.
    async fn parallel(&mut self, (mut a, mut b): (Session, Session)) -> Option<Parallel> {
        if self.budget.left(Backend::Sdk) < 2 {
            self.unmeasured.push("parallel");
            let _ = self.note_unmeasured("parallel", "fewer than two SDK attempts are left");
            return None;
        }
        self.pause().await;
        a.conversation.push(user(FOLLOW_UP_AGAIN));
        b.conversation.push(user(FOLLOW_UP_AGAIN));
        let driver = self.sdk;
        let (request_a, request_b) = (
            driver.request(&a.run, &a.conversation),
            driver.request(&b.run, &b.conversation),
        );
        let bytes =
            [request_a, request_b].map(|r| serde_json::to_vec(&r).map_or(usize::MAX, |v| v.len()));
        let (request_a, request_b) = (
            driver.request(&a.run, &a.conversation),
            driver.request(&b.run, &b.conversation),
        );
        let now = Instant::now();
        if !self.reserve(Backend::Sdk, &["A3", "B3"], &bytes, MAX_OUTPUT_TOKENS, now) {
            return None;
        }
        self.last_send = Some(now);
        let deadline = self.deadline;
        let (out_a, out_b) = futures_util::future::join(
            Self::send_bounded(driver, deadline, &request_a),
            Self::send_bounded(driver, deadline, &request_b),
        )
        .await;
        // The host's own waiting times: from the host's send to the host's receipt. They are
        // recorded as that and rest no verdict: they include the host's waiting, and the
        // service may have processed the calls one after the other whatever they show.
        let together = out_a
            .ended
            .min(out_b.ended)
            .saturating_duration_since(out_a.began.max(out_b.began));
        let spans = [out_a.began, out_a.ended, out_b.began, out_b.ended]
            .map(|at| millis(self.budget.elapsed(at)));
        // Both were sent: both are settled (and stay in the denominator) whatever the first shows.
        let done_a = self.settle(self.seq - 1, Backend::Sdk, "A3", &a.run, driver, out_a);
        let done_b = self.settle(self.seq, Backend::Sdk, "B3", &b.run, driver, out_b);
        // Each side's own answer, judged before anything is written of the pair.
        let answer_a = done_a
            .as_ref()
            .map(|(_, done)| judge::classify_answer(Side::A, a.lines, &done.text))
            .unwrap_or_default();
        let answer_b = done_b
            .as_ref()
            .map(|(_, done)| judge::classify_answer(Side::B, b.lines, &done.text))
            .unwrap_or_default();
        let completed = done_a.is_some() && done_b.is_some();
        let not_crossed = completed && answer_a.is_own() && answer_b.is_own();
        // What each third turn read of its own session's history, from the usage alone.
        let third = |session: &Session, done: &Option<(Call, Done)>| {
            let ((Some(first), Some(second)), Some((call, _))) =
                ((session.first, session.second), done.as_ref())
            else {
                return None;
            };
            Some(judge::judge_later_turn(&second, &first, call))
        };
        let (third_a, third_b) = (third(&a, &done_a), third(&b, &done_b));
        // Sent, and nothing observes the service's processing of the two.
        self.unmeasured.push("parallel_upstream_overlap");
        let result = Parallel {
            completed,
            not_crossed,
            upstream_overlap: UpstreamOverlap::Unconfirmed,
            a_third_turn: third_a,
            b_third_turn: third_b,
        };
        if self
            .sheet
            .append(&Record::Parallel {
                host_a_began_ms: spans[0],
                host_a_ended_ms: spans[1],
                host_b_began_ms: spans[2],
                host_b_ended_ms: spans[3],
                host_overlap_ms: millis(together),
                completed,
                a_own_value_present: answer_a.own_value_present,
                a_other_value_present: answer_a.other_value_present,
                b_own_value_present: answer_b.own_value_present,
                b_other_value_present: answer_b.other_value_present,
                a_third_reaches_previous_line: third_a.map(|t| t.reaches_previous_line),
                a_third_reads_past_first_entry: third_a.map(|t| t.reads_past_first_entry),
                a_third_short_by_previous: third_a.map(|t| t.short_by_previous),
                b_third_reaches_previous_line: third_b.map(|t| t.reaches_previous_line),
                b_third_reads_past_first_entry: third_b.map(|t| t.reads_past_first_entry),
                b_third_short_by_previous: third_b.map(|t| t.short_by_previous),
                upstream_overlap: "unconfirmed",
            })
            .is_err()
        {
            self.ended.get_or_insert(Ending::SheetFailed);
            self.budget.stop();
            return Some(result);
        }
        let _ = self.note_unmeasured(
            "parallel_upstream_overlap",
            "no observation of the service's processing of the two calls exists",
        );
        if completed && !(not_crossed && result.third_turns_hold()) {
            self.end(StopReason::CacheFailed);
        }
        Some(result)
    }

    /// The native comparison: two sessions of their own, each a first call and an ordinary
    /// follow-up, one after the other.
    async fn native_comparison(&mut self) {
        for side in [Side::A, Side::B] {
            let mut session = Self::session(0, side, fixture::NATIVE);
            session.run = format!("stage2-native-{}", side.label());
            let (first, second) = if side == Side::A {
                ("C1", "C2")
            } else {
                ("D1", "D2")
            };
            self.pause().await;
            if self
                .serial(Backend::Native, first, &mut session)
                .await
                .is_none()
            {
                return;
            }
            self.pause().await;
            if self
                .follow_up(Backend::Native, second, &mut session, FOLLOW_UP)
                .await
                .is_none()
            {
                return;
            }
        }
    }
}

struct CacheOutcome {
    passed: Option<(Session, Session)>,
    verdict: Option<bool>,
}

enum PairResult {
    Passed(Box<(Session, Session)>),
    Unjudgeable,
    Failed,
    Stopped,
}

const fn backend_word(backend: Backend) -> &'static str {
    match backend {
        Backend::Sdk => "sdk",
        Backend::Native => "native",
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
