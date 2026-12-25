//! The allowance of one measurement (K11) and its reservation: before anything is sent the count,
//! the time, the input bytes, the output tokens and the input tokens of the send are reserved,
//! and a send that does not fit is not made. Two sends that run together (the parallel pair)
//! reserve both or neither. A send that failed unknown, was cancelled or was refused keeps its
//! reservation: it is part of the denominator.

use std::time::{Duration, Instant};

use super::fixture::{MAX_HOST_INPUT_BYTES, MAX_OUTPUT_TOKENS};

/// Which backend a send goes to; each has its own count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Sdk,
    Native,
}

/// Most inference attempts of the SDK; with the native comparison the total is [`TOTAL_WITH_NATIVE`].
pub const SDK_ATTEMPTS: u32 = 6;
pub const NATIVE_ATTEMPTS: u32 = 4;
pub const TOTAL_WITH_NATIVE: u32 = SDK_ATTEMPTS + NATIVE_ATTEMPTS;
/// Sends that may be in flight together.
pub const MAX_CONCURRENT: u32 = 2;
/// The whole measurement.
pub const WINDOW: Duration = Duration::from_secs(20 * 60);
/// A send that has less than this left is not started.
pub const CALL_TIME: Duration = Duration::from_secs(90);
/// The stop line of one call's total input, applied once its usage is known.
pub const INPUT_TOKEN_LINE_PER_CALL: u64 = 24_576;
/// The stop line of the whole measurement's input: 10 calls, or 6 without the native comparison.
pub const fn input_token_line(attempts: u32) -> u64 {
    INPUT_TOKEN_LINE_PER_CALL * attempts as u64
}
/// The most requests the pinned CLI sends again by itself after a refused credential: it
/// refreshes the token and sends the request up to twice more (a pinned maximum measured offline
/// where every one of them was refused; no setting prevents it). They are no inference attempts:
/// the allowance of six counts one per permission. The host cannot see how many arrive: the
/// measurement records the refusals it confirmed (`refusals_confirmed`) and this maximum for
/// each of them (`resends_max_expected`), never a count of arrivals, and the first confirmed
/// refusal ends the whole measurement.
pub const REFUSED_CREDENTIAL_RESENDS: u32 = 2;
/// The most refused arrivals one measurement can show: the three of each side of the parallel
/// pair (the first send of each and its two resends).
pub const MAX_REFUSED_ARRIVALS: u32 = 2 * (1 + REFUSED_CREDENTIAL_RESENDS);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The backend's attempts, or the total, are used up.
    NoAttemptsLeft,
    /// Less than [`CALL_TIME`] of the window is left.
    NoTimeLeft,
    /// The request is over the host input limit.
    InputBytesOver { bytes: usize },
    /// The output limit asked for is over the call limit.
    OutputOverLimit,
    /// The input token line would be passed if every reserved call used its whole line.
    InputTokensReserved,
    /// Not allowed to send: the measurement was stopped.
    Stopped,
}

/// What is left to reserve and what has been.
#[derive(Debug, Clone)]
pub struct Budget {
    sdk_left: u32,
    native_left: u32,
    deadline: Instant,
    started: Instant,
    /// Input tokens reserved by calls that have not reported, at the per-call line each.
    reserved_tokens: u64,
    /// Total input of the calls that reported.
    used_tokens: u64,
    token_line: u64,
    attempts_total: u32,
    stopped: bool,
    sent: u32,
    /// Refusals of the credential the host confirmed (a call that failed with 401, or told of a
    /// 401 the CLI then sent again).
    refusals_confirmed: u32,
    /// The most resends of the CLI those refusals can have caused (a maximum, not a count).
    resends_max_expected: u32,
}

impl Budget {
    /// `native` says whether the native comparison is part of what was permitted.
    pub fn new(native: bool, now: Instant, window: Duration) -> Self {
        let attempts_total = SDK_ATTEMPTS + if native { NATIVE_ATTEMPTS } else { 0 };
        Self {
            sdk_left: SDK_ATTEMPTS,
            native_left: if native { NATIVE_ATTEMPTS } else { 0 },
            deadline: now + window.min(WINDOW),
            started: now,
            reserved_tokens: 0,
            used_tokens: 0,
            token_line: input_token_line(attempts_total),
            attempts_total,
            stopped: false,
            sent: 0,
            refusals_confirmed: 0,
            resends_max_expected: 0,
        }
    }

    pub const fn left(&self, backend: Backend) -> u32 {
        match backend {
            Backend::Sdk => self.sdk_left,
            Backend::Native => self.native_left,
        }
    }

    pub const fn sent(&self) -> u32 {
        self.sent
    }

    pub const fn attempts_total(&self) -> u32 {
        self.attempts_total
    }

    pub fn elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.started)
    }

    pub fn remaining(&self, now: Instant) -> Duration {
        self.deadline.saturating_duration_since(now)
    }

    /// Whether `count` more sends of `backend` fit, now. Reserves nothing.
    ///
    /// # Errors
    /// Why not.
    pub fn check(
        &self,
        backend: Backend,
        count: u32,
        bytes: &[usize],
        output_limit: u64,
        now: Instant,
    ) -> Result<(), Refused> {
        if self.stopped {
            return Err(Refused::Stopped);
        }
        if self.left(backend) < count {
            return Err(Refused::NoAttemptsLeft);
        }
        if self.remaining(now) < CALL_TIME {
            return Err(Refused::NoTimeLeft);
        }
        if let Some(&bytes) = bytes.iter().find(|&&b| b > MAX_HOST_INPUT_BYTES) {
            return Err(Refused::InputBytesOver { bytes });
        }
        if output_limit > MAX_OUTPUT_TOKENS {
            return Err(Refused::OutputOverLimit);
        }
        let worst = self
            .used_tokens
            .saturating_add(self.reserved_tokens)
            .saturating_add(INPUT_TOKEN_LINE_PER_CALL * u64::from(count));
        if worst > self.token_line {
            return Err(Refused::InputTokensReserved);
        }
        Ok(())
    }

    /// Reserves `count` sends together (both or neither).
    ///
    /// # Errors
    /// Why the reservation was refused; nothing is reserved then.
    pub fn reserve(
        &mut self,
        backend: Backend,
        count: u32,
        bytes: &[usize],
        output_limit: u64,
        now: Instant,
    ) -> Result<Reservation, Refused> {
        debug_assert!((1..=MAX_CONCURRENT).contains(&count));
        self.check(backend, count, bytes, output_limit, now)?;
        match backend {
            Backend::Sdk => self.sdk_left -= count,
            Backend::Native => self.native_left -= count,
        }
        self.reserved_tokens += INPUT_TOKEN_LINE_PER_CALL * u64::from(count);
        self.sent += count;
        Ok(Reservation { backend, count })
    }

    /// A reserved call reported its total input: the reservation shrinks to what was used.
    /// Returns whether the stop line is passed (per call or in total).
    pub fn report(&mut self, total_input: u64) -> bool {
        self.reserved_tokens = self
            .reserved_tokens
            .saturating_sub(INPUT_TOKEN_LINE_PER_CALL);
        self.used_tokens = self.used_tokens.saturating_add(total_input);
        total_input >= INPUT_TOKEN_LINE_PER_CALL || self.used_tokens >= self.token_line
    }

    /// The host confirmed a refusal of the credential in one send. The attempts left do not
    /// change (the send stays reserved, as every send does); the refusal is counted apart with
    /// the most resends the pinned CLI can have made after it.
    pub fn note_refusal(&mut self, resends_at_most: u32) {
        self.refusals_confirmed += 1;
        self.resends_max_expected += resends_at_most;
    }

    /// The refusals the host confirmed so far.
    pub const fn refusals_confirmed(&self) -> u32 {
        self.refusals_confirmed
    }

    /// The most resends of the CLI the confirmed refusals can have caused (not a count seen).
    pub const fn resends_max_expected(&self) -> u32 {
        self.resends_max_expected
    }

    /// Nothing more is reserved.
    pub fn stop(&mut self) {
        self.stopped = true;
    }

    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }
}

/// The right to send `count` calls of `backend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reservation {
    pub backend: Backend,
    pub count: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(native: bool) -> (Budget, Instant) {
        let now = Instant::now();
        (Budget::new(native, now, WINDOW), now)
    }

    // Given: the allowance with and without the native comparison
    // Then: the attempts and the input line follow K11 (6 + 4 and 245,760 / 147,456)
    #[test]
    fn the_allowance_is_the_one_that_was_asked_for() {
        let (with, _) = budget(true);
        assert_eq!(
            (with.left(Backend::Sdk), with.left(Backend::Native)),
            (6, 4)
        );
        let (without, _) = budget(false);
        assert_eq!(
            (without.left(Backend::Sdk), without.left(Backend::Native)),
            (6, 0)
        );
        assert_eq!(input_token_line(10), 245_760);
        assert_eq!(input_token_line(6), 147_456);
    }

    // Given: one attempt left
    // When: a pair is reserved
    // Then: neither is reserved and the count did not move; a single one is
    #[test]
    fn a_pair_is_reserved_whole_or_not_at_all() {
        let (mut budget, now) = budget(false);
        for _ in 0..5 {
            budget.reserve(Backend::Sdk, 1, &[1000], 128, now).unwrap();
        }
        assert_eq!(budget.left(Backend::Sdk), 1);
        assert_eq!(
            budget.reserve(Backend::Sdk, 2, &[1000, 1000], 128, now),
            Err(Refused::NoAttemptsLeft)
        );
        assert_eq!(budget.left(Backend::Sdk), 1);
        assert!(budget.reserve(Backend::Sdk, 1, &[1000], 128, now).is_ok());
        assert_eq!(
            budget.reserve(Backend::Sdk, 1, &[1000], 128, now),
            Err(Refused::NoAttemptsLeft)
        );
    }

    // Given: a request one byte over, an output limit over, and a window nearly used
    // Then: each is refused before anything is reserved
    #[test]
    fn a_send_over_a_limit_is_refused_and_reserves_nothing() {
        let (mut budget, now) = budget(false);
        assert_eq!(
            budget.reserve(Backend::Sdk, 1, &[MAX_HOST_INPUT_BYTES + 1], 128, now),
            Err(Refused::InputBytesOver {
                bytes: MAX_HOST_INPUT_BYTES + 1
            })
        );
        assert!(
            budget
                .reserve(Backend::Sdk, 1, &[MAX_HOST_INPUT_BYTES], 128, now)
                .is_ok()
        );
        assert_eq!(
            budget.reserve(Backend::Sdk, 1, &[10], MAX_OUTPUT_TOKENS + 1, now),
            Err(Refused::OutputOverLimit)
        );
        let late = now + WINDOW - CALL_TIME + Duration::from_secs(1);
        assert_eq!(
            budget.reserve(Backend::Sdk, 1, &[10], 128, late),
            Err(Refused::NoTimeLeft)
        );
        assert_eq!(
            budget.left(Backend::Sdk),
            5,
            "only the one send was reserved"
        );
    }

    // Given: a call whose usage reaches the per-call line, and calls that add up to the total
    // Then: the stop line is reported, and a stopped budget reserves nothing
    #[test]
    fn the_input_lines_stop_after_the_usage_is_known() {
        let (mut budget, now) = budget(false);
        budget.reserve(Backend::Sdk, 1, &[10], 128, now).unwrap();
        assert!(!budget.report(INPUT_TOKEN_LINE_PER_CALL - 1));
        budget.reserve(Backend::Sdk, 1, &[10], 128, now).unwrap();
        assert!(
            budget.report(INPUT_TOKEN_LINE_PER_CALL),
            "the per-call line is reached, not only passed"
        );
        budget.stop();
        assert_eq!(
            budget.reserve(Backend::Sdk, 1, &[10], 128, now),
            Err(Refused::Stopped)
        );
    }

    #[test]
    fn the_total_input_line_is_checked_against_the_reserved_worst_case() {
        let (mut budget, now) = budget(false);
        for _ in 0..6 {
            budget.reserve(Backend::Sdk, 1, &[10], 128, now).unwrap();
        }
        assert_eq!(budget.left(Backend::Sdk), 0);
        // Six calls just under the per-call line stay under the total line too (6 x 24,575 <
        // 147,456); a seventh could not have been reserved.
        for _ in 0..6 {
            assert!(!budget.report(INPUT_TOKEN_LINE_PER_CALL - 1));
        }
    }

    // Given: a refused credential
    // When: it is noted
    // Then: the CLI's resends are counted apart and the attempts left do not change: the six of
    //       the allowance are the sends the service processes, one per permission
    #[test]
    fn a_refused_credentials_resends_are_counted_apart_and_are_no_attempts() {
        let (mut budget, now) = budget(false);
        budget.reserve(Backend::Sdk, 1, &[10], 128, now).unwrap();
        assert_eq!(budget.refusals_confirmed(), 0);
        budget.note_refusal(REFUSED_CREDENTIAL_RESENDS);
        assert_eq!(budget.refusals_confirmed(), 1);
        assert_eq!(budget.resends_max_expected(), 2);
        assert_eq!(budget.left(Backend::Sdk), 5);
        assert_eq!(budget.sent(), 1);
        budget.note_refusal(REFUSED_CREDENTIAL_RESENDS);
        assert_eq!(budget.refusals_confirmed(), 2);
        assert_eq!(
            budget.resends_max_expected(),
            2 * REFUSED_CREDENTIAL_RESENDS
        );
        assert_eq!(MAX_REFUSED_ARRIVALS, 6);
    }
}
