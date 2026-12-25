//! The fixed synthetic input of the cache check (stage 2): two sessions A and B whose first
//! input differs only in the order of two marker lines, followed by the same body byte for byte.
//!
//! The order is the identifier: the same two lines in the same delimiter lines, so that the
//! two inputs are made of the same tokens, only arranged differently. No token count is derived
//! from the sizes here: what the service counted is read from the usage of each call.

/// The version of this fixture. A measurement sheet names it; a changed fixture is a new one.
///
/// Version 2 raises the output limit from 128 to 1024 tokens, a change of the measurement
/// method the user approved with question-88defa8aebaff208643b538f3e430011-2. Version 1 (128)
/// stays the fixture of the earlier record. Nothing else of the fixture changed.
pub const FIXTURE_VERSION: &str = "sdk-stage2-fixture-2";

/// What the host may hand over per attempt (instructions, the ordered catalog and the history,
/// serialised as the product serialises them), in UTF-8 bytes.
pub const MAX_HOST_INPUT_BYTES: usize = 98_304;
/// The output limit of every attempt, enforced on both backends.
pub const MAX_OUTPUT_TOKENS: u64 = 1024;

/// Which of the two sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    A,
    B,
}

impl Side {
    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
        }
    }
}

/// Two marker lines. Which one comes first is what tells the sessions apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lines {
    pub x: &'static str,
    pub y: &'static str,
}

/// The lines of the first pair of sessions.
pub const PRIMARY: Lines = Lines {
    x: "marker: lantern-cedar-4172",
    y: "marker: harbor-quartz-9305",
};

/// The lines kept for the one repeat of a measurement that could not be judged. Never sent
/// before that repeat.
pub const REPEAT: Lines = Lines {
    x: "marker: willow-amber-6851",
    y: "marker: summit-indigo-2049",
};

/// The lines of the native comparison's two sessions (C and D): theirs alone, so that a
/// comparison with the SDK's sessions shares nothing with them.
pub const NATIVE: Lines = Lines {
    x: "marker: pewter-lagoon-3318",
    y: "marker: ember-thistle-7726",
};

const DELIMITER: &str = "#";

/// The first line of the input as `side` sees it: A reads `x` first, B reads `y` first.
pub const fn first_line(side: Side, lines: Lines) -> &'static str {
    match side {
        Side::A => lines.x,
        Side::B => lines.y,
    }
}

const fn second_line(side: Side, lines: Lines) -> &'static str {
    match side {
        Side::A => lines.y,
        Side::B => lines.x,
    }
}

/// The identical text that follows the marker lines: a few KiB, deterministic, made of numbered
/// sentences so that nothing in it repeats.
pub fn body() -> String {
    const SUBJECTS: [&str; 8] = [
        "the archive clerk",
        "a river survey team",
        "the night-shift engineer",
        "an orchard keeper",
        "the harbour pilot",
        "a map restorer",
        "the weather station crew",
        "a glassblower",
    ];
    const ACTIONS: [&str; 8] = [
        "logged the readings of the morning",
        "compared the old chart with the new one",
        "replaced the worn bearing before noon",
        "counted the crates stacked along the wall",
        "walked the length of the quay twice",
        "sorted the letters by the colour of their seals",
        "measured the draught of every vessel in port",
        "wrote the day's notes in a plain ledger",
    ];
    let mut out = String::from("Background notes, kept only as reading material:\n");
    for index in 0..48_usize {
        out.push_str(&format!(
            "Note {:02}: {} {} and then {} item number {}.\n",
            index + 1,
            SUBJECTS[index % SUBJECTS.len()],
            ACTIONS[(index * 3 + 1) % ACTIONS.len()],
            ACTIONS[(index * 5 + 2) % ACTIONS.len()],
            (index * 37 + 11) % 997,
        ));
    }
    out
}

/// The first input of session `side`: the two marker lines between delimiter lines, the body,
/// and an instruction that needs only a one-word answer.
pub fn first_input(side: Side, lines: Lines) -> String {
    format!(
        "{d}\n{one}\n{d}\n{two}\n{d}\n{body}\nReply with the single word OK.",
        d = DELIMITER,
        one = first_line(side, lines),
        two = second_line(side, lines),
        body = body(),
    )
}

/// The ordinary follow-up. It names no marker: the answer is the line the session read first.
pub const FOLLOW_UP: &str = "Without quoting anything else, reply with only the marker line that came first in my first message.";

/// The second ordinary follow-up (the parallel pair's): the same question, asked again.
pub const FOLLOW_UP_AGAIN: &str = "Once more, without quoting anything else, reply with only the marker line that came first in my first message.";

/// What a correct answer to [`FOLLOW_UP`] contains for session `side`.
pub const fn expected_answer(side: Side, lines: Lines) -> &'static str {
    first_line(side, lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines_of(text: &str) -> Vec<&str> {
        text.lines().collect()
    }

    #[test]
    fn the_two_first_inputs_are_the_same_tokens_in_another_order() {
        for lines in [PRIMARY, REPEAT] {
            let a = first_input(Side::A, lines);
            let b = first_input(Side::B, lines);
            assert_ne!(a, b);
            assert_eq!(a.len(), b.len(), "same bytes");
            let (mut sorted_a, mut sorted_b) = (lines_of(&a), lines_of(&b));
            sorted_a.sort_unstable();
            sorted_b.sort_unstable();
            assert_eq!(sorted_a, sorted_b, "the same lines, only in another order");
            // Only the two marker lines move: everything after the third delimiter line is the
            // same byte for byte.
            let rest = |text: &str| text.splitn(6, '\n').nth(5).unwrap().to_owned();
            assert_eq!(rest(&a), rest(&b));
            assert!(a.starts_with("#\nmarker:"), "the markers open the input");
        }
    }

    #[test]
    fn the_sessions_read_their_own_line_first_and_the_repeat_uses_other_lines() {
        assert_eq!(expected_answer(Side::A, PRIMARY), PRIMARY.x);
        assert_eq!(expected_answer(Side::B, PRIMARY), PRIMARY.y);
        assert!(first_input(Side::A, PRIMARY).contains(PRIMARY.y));
        for line in [REPEAT.x, REPEAT.y] {
            assert!(!first_input(Side::A, PRIMARY).contains(line));
            assert!(!first_input(Side::B, PRIMARY).contains(line));
        }
        assert!(
            !FOLLOW_UP.contains("marker:"),
            "the follow-up names no marker"
        );
    }

    #[test]
    fn the_body_is_a_few_kib_and_far_below_the_host_input_limit() {
        let size = body().len();
        assert!((3_000..16_000).contains(&size), "{size}");
        assert!(first_input(Side::A, PRIMARY).len() < MAX_HOST_INPUT_BYTES / 4);
    }
}
