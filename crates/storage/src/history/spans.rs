//! Where a delivered input goes relative to the tool calls that were running when it was
//! accepted: after the last of them to complete. A call that began later neither delays it
//! nor moves it. The live fold and the index decide this with the same function.
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// A `ToolStarted`, by its event id.
    Start(i64),
    /// A completion, by the event id of the start it matched.
    Done(i64),
}

/// The position of an input accepted just before a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// No call was running: the input stays ahead of the row.
    Here,
    /// The input follows this completion, the last one of the calls that were running.
    After(i64),
    /// A call that was running has not completed yet: the input stays ahead of the row.
    Open,
}

/// The place after each step, in step id order.
#[derive(Debug, Default)]
pub struct Spans(Vec<(i64, Place)>);

impl Spans {
    /// `steps` are in id order and begin where no live call is open. A start in `dead`
    /// can no longer complete and is ignored, as is a completion whose start is not among
    /// `steps`. Adds the number of steps read to `visited`.
    pub fn build(steps: &[(i64, Step)], dead: &BTreeSet<i64>, visited: &mut u64) -> Self {
        *visited += steps.len() as u64;
        let completions: BTreeMap<i64, i64> = steps
            .iter()
            .filter_map(|(id, step)| match step {
                Step::Done(start) => Some((*start, *id)),
                Step::Start(_) => None,
            })
            .collect();
        // The completion ids of the open calls, and how many open calls have none.
        let mut running = BTreeSet::new();
        let mut unfinished = 0u64;
        Self(
            steps
                .iter()
                .map(|(id, step)| {
                    match step {
                        Step::Start(start) if !dead.contains(start) => {
                            match completions.get(start) {
                                Some(completion) => {
                                    running.insert(*completion);
                                }
                                None => unfinished += 1,
                            }
                        }
                        Step::Start(_) => {}
                        Step::Done(_) => {
                            running.remove(id);
                        }
                    }
                    let place = if unfinished > 0 {
                        Place::Open
                    } else {
                        running
                            .last()
                            .map_or(Place::Here, |completion| Place::After(*completion))
                    };
                    (*id, place)
                })
                .collect(),
        )
    }

    /// The place of an input ahead of row `e`: the one left by the last step before it.
    pub fn place(&self, e: i64) -> Place {
        let before = self.0.partition_point(|(id, _)| *id < e);
        before
            .checked_sub(1)
            .map_or(Place::Here, |last| self.0[last].1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(id: i64) -> (i64, Step) {
        (id, Step::Start(id))
    }
    fn done(id: i64, start: i64) -> (i64, Step) {
        (id, Step::Done(start))
    }
    /// The place of an input ahead of each of `rows`.
    fn places(steps: &[(i64, Step)], dead: &[i64], rows: &[i64]) -> Vec<Place> {
        let mut visited = 0;
        let spans = Spans::build(steps, &dead.iter().copied().collect(), &mut visited);
        assert_eq!(visited, steps.len() as u64);
        rows.iter().map(|row| spans.place(*row)).collect()
    }

    #[test]
    fn place_is_after_the_last_call_that_was_running() {
        use Place::{After, Here, Open};
        // One call: a row at its start is not inside it, its completion row is.
        assert_eq!(
            places(&[start(10), done(20, 10)], &[], &[10, 11, 20, 21]),
            [Here, After(20), After(20), Here]
        );
        // Both parallel calls had started: the later completion decides.
        assert_eq!(
            places(
                &[start(10), start(11), done(20, 10), done(30, 11)],
                &[],
                &[15, 25, 31]
            ),
            [After(30), After(30), Here]
        );
        // A sibling started after the row does not extend the boundary.
        assert_eq!(
            places(
                &[start(10), start(16), done(20, 10), done(30, 16)],
                &[],
                &[15, 17]
            ),
            [After(20), After(30)]
        );
        // Nor does a later call that never completes, which only holds rows after it.
        assert_eq!(
            places(&[start(10), start(16), done(20, 10)], &[], &[15, 17, 21]),
            [After(20), Open, Open]
        );
        // Successive calls.
        assert_eq!(
            places(
                &[start(10), done(20, 10), start(30), done(40, 30)],
                &[],
                &[15, 25, 35]
            ),
            [After(20), Here, After(40)]
        );
        // A dead call holds nothing.
        assert_eq!(places(&[start(10)], &[10], &[15]), [Here]);
        assert_eq!(
            places(&[start(10), start(11), done(20, 11)], &[10], &[15, 25]),
            [After(20), Here]
        );
        // A reused call id: the completion names the second start, the first stays open.
        assert_eq!(
            places(&[start(10), start(11), done(20, 11)], &[], &[11, 15]),
            [Open, Open]
        );
        // A call that was running has not completed.
        assert_eq!(places(&[start(10)], &[], &[10, 15]), [Here, Open]);
        // A completion whose start is elsewhere is ignored.
        assert_eq!(places(&[done(20, 5)], &[], &[15, 25]), [Here, Here]);
    }
}
