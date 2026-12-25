//! The judgement of the two-session cache check (P2-CACHE), from the usage of each call and
//! nothing else. No token count is derived from sizes; a count the service did not report is
//! missing, never 0.
//!
//! Sessions A and B open with the same tokens in another order ([`super::fixture`]). With `T`
//! the total input of a first call and `read` what it read from the cache:
//!
//! * the pair can be judged only if `T_A == T_B`, `S` (B1's read) is below `T - 32` for both
//!   and A1's own read `R_A < T_A - 32`: an equality would let the control reach the passing
//!   line. An observed zero says nothing about whether either session cached its own input, so
//!   the follow-up thresholds remain the evidence for that claim;
//! * a follow-up passes if it read at least `T - 32` of its session's first input, and the
//!   normalized answer contains the session's own marker value, not the other's.

use super::fixture::{Lines, Side, expected_answer, first_line};

/// How many tokens a follow-up may read less than the first call's whole input.
pub const TOLERANCE: u64 = 32;

/// The four counts of one call's usage as reported; `None` is "not reported".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Reported {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub read: Option<u64>,
    pub creation: Option<u64>,
}

/// A call whose usage was complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Call {
    /// Uncached input + cache creation + cache read, each counted once.
    pub total_input: u64,
    pub read: u64,
    pub creation: u64,
    pub output: u64,
}

impl Reported {
    /// # Errors
    /// The names of the counts that were not reported (or whose sum overflows).
    pub fn complete(self) -> Result<Call, Vec<&'static str>> {
        let missing: Vec<&'static str> = [
            ("input_tokens", self.input),
            ("output_tokens", self.output),
            ("cache_read_input_tokens", self.read),
            ("cache_creation_input_tokens", self.creation),
        ]
        .iter()
        .filter(|(_, value)| value.is_none())
        .map(|(name, _)| *name)
        .collect();
        if !missing.is_empty() {
            return Err(missing);
        }
        let (input, output, read, creation) = (
            self.input.unwrap_or_default(),
            self.output.unwrap_or_default(),
            self.read.unwrap_or_default(),
            self.creation.unwrap_or_default(),
        );
        let total = input
            .checked_add(read)
            .and_then(|sum| sum.checked_add(creation))
            .ok_or_else(|| vec!["total_input_overflow"])?;
        Ok(Call {
            total_input: total,
            read,
            creation,
            output,
        })
    }
}

/// Why the pair of first calls cannot tell a reuse of the whole input from a hit on what the two
/// sessions share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unjudgeable {
    /// `T_A != T_B`: the two inputs were not counted as the same length.
    TotalsDiffer,
    /// `S >= T - 32` for `side`: the shared part alone would reach the passing line.
    SharedHitReachesTheLine(Side),
    /// `R_A >= T_A - 32`: A's own identifier was already in the cache.
    FirstReadReachesTheLine,
}

/// Judges the first calls: `Ok` if the follow-ups may be sent.
///
/// # Errors
/// Every reason the pair cannot be judged.
pub fn judge_pair(a1: &Call, b1: &Call) -> Result<(), Vec<Unjudgeable>> {
    let mut why = Vec::new();
    if a1.total_input != b1.total_input {
        why.push(Unjudgeable::TotalsDiffer);
    }
    let s = b1.read;
    if s > 0 {
        for (side, call) in [(Side::A, a1), (Side::B, b1)] {
            if s >= line(call) {
                why.push(Unjudgeable::SharedHitReachesTheLine(side));
            }
        }
    }
    if a1.read >= line(a1) {
        why.push(Unjudgeable::FirstReadReachesTheLine);
    }
    if why.is_empty() { Ok(()) } else { Err(why) }
}

/// The passing line of a session: its first call's total input less the tolerance.
pub const fn line(first: &Call) -> u64 {
    first.total_input.saturating_sub(TOLERANCE)
}

/// What one follow-up showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowUp {
    /// Its read reached `T - 32` of its own session.
    pub read_reaches_the_line: bool,
    /// How many tokens its read was short of the line (0 when it reached it).
    pub short_by: u64,
    /// The answer contains this session's marker value.
    pub own_value_present: bool,
    /// The answer contains the other session's marker value.
    pub other_value_present: bool,
}

impl FollowUp {
    pub const fn passes(self) -> bool {
        self.read_reaches_the_line
            && AnswerClassification {
                own_value_present: self.own_value_present,
                other_value_present: self.other_value_present,
            }
            .is_own()
    }
}

/// What a turn after the second showed of its own session's history: how much of the previous
/// request's input it read, and whether it read past the first request's.
///
/// The second turn's check ([`judge_follow_up`]) asks for `T1 - 32` of the first call. Where the
/// CLI re-serializes the message that holds the cache breakpoint at the third request, a cache
/// hit on the first entry alone reaches that line, so the third turn is held to its own: the
/// previous request's whole input less the same tolerance, and more than the first request's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaterTurn {
    /// Its read reached `T_previous - 32`.
    pub reaches_previous_line: bool,
    /// Its read is more than the first call's whole input.
    pub reads_past_first_entry: bool,
    /// How many tokens its read was short of the previous request's line (0 when it reached it).
    pub short_by_previous: u64,
}

impl LaterTurn {
    pub const fn holds(self) -> bool {
        self.reaches_previous_line && self.reads_past_first_entry
    }
}

/// Judges a turn after the second from the usage of the session's calls alone: `previous` is the
/// call before it, `first` the session's first call.
pub const fn judge_later_turn(previous: &Call, first: &Call, call: &Call) -> LaterTurn {
    let needed = line(previous);
    LaterTurn {
        reaches_previous_line: call.read >= needed,
        reads_past_first_entry: call.read > first.total_input,
        short_by_previous: needed.saturating_sub(call.read),
    }
}

/// Which session values are present in one answer. The answer itself is never retained here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AnswerClassification {
    pub own_value_present: bool,
    pub other_value_present: bool,
}

impl AnswerClassification {
    pub const fn is_own(self) -> bool {
        self.own_value_present && !self.other_value_present
    }
}

fn marker_value(marker_line: &str) -> &str {
    marker_line.strip_prefix("marker: ").unwrap_or(marker_line)
}

fn normalize_answer(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut pending_space = false;
    for character in text.chars() {
        if character.is_whitespace() || character == '\u{00a0}' {
            pending_space = !normalized.is_empty();
        } else {
            if pending_space {
                normalized.push(' ');
                pending_space = false;
            }
            normalized.extend(character.to_lowercase());
        }
    }
    normalized
}

/// Classifies an answer by the two marker values, not by their `marker:` lines.
pub fn classify_answer(side: Side, lines: Lines, answer: &str) -> AnswerClassification {
    let normalized_answer = normalize_answer(answer);
    let own_value = normalize_answer(marker_value(expected_answer(side, lines)));
    let other_value = normalize_answer(marker_value(first_line(side.other(), lines)));
    AnswerClassification {
        own_value_present: normalized_answer.contains(&own_value),
        other_value_present: normalized_answer.contains(&other_value),
    }
}

pub fn judge_follow_up(
    first: &Call,
    follow_up: &Call,
    side: Side,
    lines: Lines,
    answer: &str,
) -> FollowUp {
    let needed = line(first);
    let classification = classify_answer(side, lines, answer);
    FollowUp {
        read_reaches_the_line: follow_up.read >= needed,
        short_by: needed.saturating_sub(follow_up.read),
        own_value_present: classification.own_value_present,
        other_value_present: classification.other_value_present,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::claude_agent_sdk::measure::fixture::PRIMARY;

    fn call(total: u64, read: u64) -> Call {
        Call {
            total_input: total,
            read,
            creation: total - read,
            output: 4,
        }
    }

    // Given: first calls of equal total whose control hit is small and non-zero
    // Then: the pair is judgeable
    #[test]
    fn a_pair_with_a_small_nonzero_shared_hit_is_judgeable() {
        assert_eq!(judge_pair(&call(5000, 0), &call(5000, 600)), Ok(()));
        assert_eq!(judge_pair(&call(5000, 100), &call(5000, 600)), Ok(()));
    }

    // A zero control read is absence of shared-prefix evidence, not proof against per-session
    // reuse; the harness must let the two follow-up measurements decide.
    #[test]
    fn a_zero_shared_hit_does_not_make_the_pair_unjudgeable() {
        assert_eq!(judge_pair(&call(5000, 0), &call(5000, 0)), Ok(()));
    }

    // Given: each way the control can lose its power
    // Then: the pair is unjudgeable for exactly that reason, the equalities included
    #[test]
    fn every_way_the_control_loses_its_power_makes_the_pair_unjudgeable() {
        let why = |a, b| judge_pair(&a, &b).unwrap_err();
        assert_eq!(
            why(call(5000, 0), call(5001, 600)),
            vec![Unjudgeable::TotalsDiffer]
        );
        // The line is T - 32 = 4968: the shared hit at the line is not below it.
        assert_eq!(
            why(call(5000, 0), call(5000, 4968)),
            vec![
                Unjudgeable::SharedHitReachesTheLine(Side::A),
                Unjudgeable::SharedHitReachesTheLine(Side::B)
            ]
        );
        assert!(judge_pair(&call(5000, 0), &call(5000, 4967)).is_ok());
        // A's own read at the line (equality) or above it.
        assert_eq!(
            why(call(5000, 4968), call(5000, 600)),
            vec![Unjudgeable::FirstReadReachesTheLine]
        );
        assert!(judge_pair(&call(5000, 4967), &call(5000, 600)).is_ok());
    }

    // Given: a follow-up one token short of the line, on the line, and above it
    // Then: only the first fails, by one token
    #[test]
    fn a_follow_up_one_token_short_fails_and_the_line_itself_passes() {
        let first = call(5000, 0);
        let own = "lantern-cedar-4172";
        let check = |read| judge_follow_up(&first, &call(5100, read), Side::A, PRIMARY, own);
        assert!(!check(4967).passes());
        assert_eq!(check(4967).short_by, 1);
        assert!(check(4968).passes());
        assert!(check(5000).passes());
    }

    // Given: the four required answer forms
    // Then: presence is classified by value, case-insensitively, and crossing never passes
    #[test]
    fn answers_are_classified_by_marker_value() {
        let first = call(5000, 0);
        let good = call(5100, 5000);
        let cases = [
            ("lantern-cedar-4172", true, false, true),
            ("LANTERN-CEDAR-4172", true, false, true),
            ("harbor-quartz-9305", false, true, false),
            (
                "lantern-cedar-4172 and harbor-quartz-9305",
                true,
                true,
                false,
            ),
        ];
        for (answer, own_value_present, other_value_present, passes) in cases {
            let judged = judge_follow_up(&first, &good, Side::A, PRIMARY, answer);
            assert_eq!(judged.own_value_present, own_value_present, "{answer}");
            assert_eq!(judged.other_value_present, other_value_present, "{answer}");
            assert_eq!(judged.passes(), passes, "{answer}");
        }
    }

    // Given: a session whose second request is longer than its first by a hundred tokens
    // When: the third turn read the whole second input, only the first input, the second less
    //       the tolerance and one token less than that
    // Then: only a read that reaches the second input's line, and that is more than the first
    //       input, holds; a read of the first input alone passes the second turn's own line and
    //       still fails here
    #[test]
    fn a_third_turn_must_read_past_the_first_entry_to_the_previous_line() {
        let (first, previous) = (call(5000, 0), call(5100, 5000));
        let later = |read| judge_later_turn(&previous, &first, &call(5200, read));
        let whole = later(5100);
        assert!(whole.reaches_previous_line && whole.reads_past_first_entry && whole.holds());
        assert_eq!(whole.short_by_previous, 0);
        // The first input alone: the second turn's line (T1 - 32) is reached, this one is not.
        let only_first = later(5000);
        assert!(
            judge_follow_up(&first, &call(5200, 5000), Side::A, PRIMARY, "x").read_reaches_the_line
        );
        assert!(!only_first.reaches_previous_line && !only_first.reads_past_first_entry);
        assert!(!only_first.holds());
        assert_eq!(only_first.short_by_previous, 68);
        // The line itself is the second input less the tolerance, and one below it fails by one.
        assert!(later(5068).holds());
        let short = later(5067);
        assert!(!short.reaches_previous_line && short.reads_past_first_entry);
        assert_eq!(short.short_by_previous, 1);
        assert!(!short.holds());
    }

    // Given: a second request only twenty tokens longer than the first, so that a read of the
    //        first input alone is above the second input's line
    // Then: reading past the first entry is its own criterion, strict at the first input
    #[test]
    fn reading_past_the_first_entry_is_strict_at_the_first_input() {
        let (first, previous) = (call(5000, 0), call(5020, 5000));
        let later = |read| judge_later_turn(&previous, &first, &call(5100, read));
        let at_first = later(5000);
        assert!(at_first.reaches_previous_line && !at_first.reads_past_first_entry);
        assert!(!at_first.holds());
        assert!(later(5001).holds());
        assert!(!later(4987).reaches_previous_line);
        assert!(later(4988).reaches_previous_line);
    }

    // Given: usage with each count missing in turn
    // Then: it is incomplete and names the count, never read as 0
    #[test]
    fn a_missing_count_is_missing_and_never_zero() {
        let full = Reported {
            input: Some(2),
            output: Some(3),
            read: Some(4),
            creation: Some(5),
        };
        assert_eq!(full.complete().unwrap().total_input, 11);
        for (mutate, name) in [
            (
                Reported {
                    input: None,
                    ..full
                },
                "input_tokens",
            ),
            (
                Reported {
                    output: None,
                    ..full
                },
                "output_tokens",
            ),
            (Reported { read: None, ..full }, "cache_read_input_tokens"),
            (
                Reported {
                    creation: None,
                    ..full
                },
                "cache_creation_input_tokens",
            ),
        ] {
            assert_eq!(mutate.complete().unwrap_err(), vec![name]);
        }
        assert!(Reported::default().complete().is_err());
        assert!(
            Reported {
                input: Some(u64::MAX),
                read: Some(1),
                ..full
            }
            .complete()
            .is_err()
        );
    }
}
