//! How a new run's first choice walks the stages (pools) of a chain.
//!
//! This is a pure state machine: no I/O, no async. The caller feeds the members in scan order,
//! each already judged, and the machine says whether to take one, where to wait, or that the run
//! cannot start. What a stage does when none of its candidates is usable lives here and nowhere
//! else: a stage that waits holds the run there, a stage that moves on records what it saw and
//! hands the run to the next stage, and the last stage always waits.

/// What one member of the chain is, for a first request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MemberState {
    /// It cannot serve the request at all (unlisted, unverified, cooling down, not capable).
    Ineligible,
    /// Its quota rule stops new runs. Carries `profile: reason`.
    Stopped(String),
    /// It could serve the request but has no free slot.
    Full,
    /// It could serve the request and a slot is free (and, where one is taken, taken).
    Open,
}

/// One member as the scan meets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    /// Position of the member in the chain.
    pub(super) position: usize,
    /// The chain entry (stage) the member belongs to.
    pub(super) entry: usize,
    /// The route the stage is named after.
    pub(super) route: String,
    /// Whether the stage moves on to the next one instead of waiting.
    pub(super) move_on: bool,
    pub(super) state: MemberState,
}

/// What the scan decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ScanResult {
    /// Send to this member.
    Take(usize),
    /// Every eligible member of the stage is full: wait on this one.
    WaitOn(usize),
    /// Nothing is usable and some member is stopped by its quota rule.
    QuotaStopped {
        route: String,
        /// `profile: reason` of every stopped member.
        stopped: Vec<String>,
    },
    /// No member is eligible.
    NoChoice,
}

#[derive(Debug)]
struct Stage {
    entry: usize,
    route: String,
    move_on: bool,
    first_full: Option<usize>,
    stopped: Vec<String>,
}

/// The state of a scan in progress.
#[derive(Debug, Default)]
pub(super) struct StageScan {
    stage: Option<Stage>,
    recorded_full: Option<usize>,
    recorded_stopped: Vec<String>,
    stopped_route: Option<String>,
}

impl StageScan {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Feeds the next member. `Some` ends the scan.
    pub(super) fn feed(&mut self, candidate: Candidate) -> Option<ScanResult> {
        if self
            .stage
            .as_ref()
            .is_some_and(|stage| stage.entry != candidate.entry)
            && let Some(result) = self.end_stage()
        {
            return Some(result);
        }
        let stage = self.stage.get_or_insert_with(|| Stage {
            entry: candidate.entry,
            route: candidate.route.clone(),
            move_on: candidate.move_on,
            first_full: None,
            stopped: Vec::new(),
        });
        match candidate.state {
            MemberState::Ineligible => {}
            MemberState::Open => return Some(ScanResult::Take(candidate.position)),
            MemberState::Full => {
                stage.first_full.get_or_insert(candidate.position);
            }
            MemberState::Stopped(reason) => stage.stopped.push(reason),
        }
        None
    }

    /// Ends the scan after the last member.
    pub(super) fn finish(mut self) -> ScanResult {
        if let Some(result) = self.end_stage() {
            return result;
        }
        if let Some(position) = self.recorded_full {
            return ScanResult::WaitOn(position);
        }
        match self.stopped_route {
            Some(route) if !self.recorded_stopped.is_empty() => ScanResult::QuotaStopped {
                route,
                stopped: self.recorded_stopped,
            },
            _ => ScanResult::NoChoice,
        }
    }

    /// Closes the stage being scanned. A stage that waits ends the scan when it has an eligible
    /// member that is full or stopped; one that moves on only records what it saw.
    fn end_stage(&mut self) -> Option<ScanResult> {
        let stage = self.stage.take()?;
        if let Some(position) = stage.first_full {
            if !stage.move_on {
                return Some(ScanResult::WaitOn(position));
            }
            self.recorded_full.get_or_insert(position);
        }
        if stage.first_full.is_none() && !stage.stopped.is_empty() && !stage.move_on {
            return Some(ScanResult::QuotaStopped {
                route: stage.route,
                stopped: stage.stopped,
            });
        }
        if !stage.stopped.is_empty() {
            self.stopped_route.get_or_insert(stage.route);
            self.recorded_stopped.extend(stage.stopped);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::MemberState::{Full, Ineligible, Open};
    use super::*;

    fn stopped(reason: &str) -> MemberState {
        MemberState::Stopped(reason.to_owned())
    }

    /// Members as `(entry, move_on, state)` in scan order; positions count from 0.
    fn scan(members: &[(usize, bool, MemberState)]) -> ScanResult {
        let mut scan = StageScan::new();
        for (position, (entry, move_on, state)) in members.iter().enumerate() {
            let candidate = Candidate {
                position,
                entry: *entry,
                route: format!("r{entry}"),
                move_on: *move_on,
                state: state.clone(),
            };
            if let Some(result) = scan.feed(candidate) {
                return result;
            }
        }
        scan.finish()
    }

    #[test]
    fn an_open_member_is_taken_at_once_in_its_stage() {
        assert_eq!(
            scan(&[(0, false, stopped("a")), (0, false, Open), (1, false, Open)]),
            ScanResult::Take(1)
        );
    }

    #[test]
    fn a_waiting_stage_holds_the_run_on_its_first_full_member() {
        assert_eq!(
            scan(&[(0, false, Full), (0, false, Full), (1, false, Open)]),
            ScanResult::WaitOn(0)
        );
        assert_eq!(
            scan(&[(0, false, stopped("a")), (0, false, Full), (1, false, Open)]),
            ScanResult::WaitOn(1)
        );
    }

    #[test]
    fn a_waiting_stage_with_only_stopped_members_ends_the_scan() {
        assert_eq!(
            scan(&[
                (0, false, stopped("a")),
                (0, false, stopped("b")),
                (1, false, Open)
            ]),
            ScanResult::QuotaStopped {
                route: "r0".into(),
                stopped: vec!["a".into(), "b".into()],
            }
        );
    }

    #[test]
    fn a_stage_without_eligible_members_hands_over_to_the_next() {
        assert_eq!(
            scan(&[(0, false, Ineligible), (1, false, Open)]),
            ScanResult::Take(1)
        );
        assert_eq!(scan(&[(0, false, Ineligible)]), ScanResult::NoChoice);
        assert_eq!(scan(&[]), ScanResult::NoChoice);
    }

    #[test]
    fn a_moving_stage_passes_on_full_and_stopped_members() {
        assert_eq!(
            scan(&[(0, true, Full), (1, false, Open)]),
            ScanResult::Take(1)
        );
        assert_eq!(
            scan(&[(0, true, stopped("a")), (1, false, Open)]),
            ScanResult::Take(1)
        );
    }

    #[test]
    fn a_moving_stage_still_takes_an_open_member_before_moving() {
        assert_eq!(
            scan(&[(0, true, Full), (0, true, Open), (1, false, Open)]),
            ScanResult::Take(1)
        );
    }

    #[test]
    fn what_the_moving_stages_saw_decides_when_nothing_is_taken() {
        // Full wins over stopped, as in a waiting stage with both.
        assert_eq!(
            scan(&[
                (0, true, stopped("a")),
                (1, true, Full),
                (2, false, Ineligible)
            ]),
            ScanResult::WaitOn(1)
        );
        assert_eq!(
            scan(&[(0, true, stopped("a")), (1, true, stopped("b"))]),
            ScanResult::QuotaStopped {
                route: "r0".into(),
                stopped: vec!["a".into(), "b".into()],
            }
        );
    }

    #[test]
    fn the_last_stage_waits_even_when_the_run_came_through_moving_stages() {
        assert_eq!(
            scan(&[(0, true, Full), (1, false, Full)]),
            ScanResult::WaitOn(1)
        );
        assert_eq!(
            scan(&[(0, true, Full), (1, false, stopped("b"))]),
            ScanResult::QuotaStopped {
                route: "r1".into(),
                stopped: vec!["b".into()],
            }
        );
    }

    #[test]
    fn a_waiting_stage_with_full_and_stopped_members_waits_for_the_full_one() {
        assert_eq!(
            scan(&[(0, false, stopped("a")), (0, false, Full)]),
            ScanResult::WaitOn(1)
        );
    }
}
