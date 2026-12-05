//! What the filter of the Usage tab can be set to: the models, roles, purposes and projects
//! the ledger holds in the period.
//!
//! The choices depend on the connection and the period, never on the filter, the cost basis
//! or a new request: one set is kept for the period shown. The summary the Overview reads
//! carries it, so that view hands it over for free. A view that reads no summary (Analysis,
//! Request events, Live) asks for it once, with the same question and no filter, when none is held.
//! It is asked again only after the connection was made again, or when the period or the
//! ledger's day changed.
use workbench_protocol::namespaces::diagnostics::{
    GetUsageSummary, UsageFacets, UsageFilter, UsageRange,
};

use super::read::{Phase, Read};

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    /// Nothing is held for the period: ask when a view that needs it is drawn.
    Unfetched,
    /// Asked, not answered.
    Fetching,
    /// Held for `range` as of the ledger's local `day`; an empty set is a valid answer.
    Fetched { range: UsageRange, day: String },
    /// The ask failed; it is made again when the reader says so, not on every frame.
    Failed(String),
}

pub(super) struct Choices {
    facets: UsageFacets,
    state: State,
    read: Read,
    request: Option<GetUsageSummary>,
}

impl Default for Choices {
    fn default() -> Self {
        Self {
            facets: UsageFacets::default(),
            state: State::Unfetched,
            read: Read::default(),
            request: None,
        }
    }
}

impl Choices {
    pub(super) fn facets(&self) -> &UsageFacets {
        &self.facets
    }

    pub(super) fn read(&mut self) -> &mut Read {
        &mut self.read
    }

    /// The text of a failed ask, to show beside the filter with a way to ask again.
    pub(super) fn failure(&self) -> Option<&str> {
        match &self.state {
            State::Failed(text) => Some(text),
            _ => None,
        }
    }

    /// The connection was made again: nothing held belongs to it any more, and what the old
    /// one still answers is not wanted.
    pub(super) fn reset(&mut self) {
        *self = Self {
            read: std::mem::take(&mut self.read),
            ..Self::default()
        };
        self.read.forget();
    }

    /// The period changed: the choices of another period are not offered for this one.
    pub(super) fn range_changed(&mut self, range: UsageRange) {
        let held = matches!(&self.state, State::Fetched { range: held, .. } if *held == range);
        if !held {
            self.facets = UsageFacets::default();
            self.state = State::Unfetched;
            self.request = None;
            self.read.forget();
        }
    }

    /// A summary of `range` as of `day` was read by a view: its choices are the ones held.
    pub(super) fn adopt(&mut self, range: UsageRange, day: &str, facets: &UsageFacets) {
        self.facets = facets.clone();
        self.state = State::Fetched {
            range,
            day: day.to_owned(),
        };
        self.request = None;
        // An ask of this view still on its way is not needed any more.
        self.read.forget();
    }

    /// A read saw the ledger's local day: choices held for an earlier day are asked again.
    pub(super) fn observe_day(&mut self, day: &str) {
        if matches!(&self.state, State::Fetched { day: held, .. } if held != day) {
            self.state = State::Unfetched;
        }
    }

    /// The reader asked again after a failure.
    pub(super) fn retry(&mut self) {
        if matches!(self.state, State::Failed(_)) {
            self.state = State::Unfetched;
        }
    }

    /// The question to ask now, if the choices of `range` are not held and not asked for.
    pub(super) fn due(&mut self, range: UsageRange) -> Option<GetUsageSummary> {
        if self.state != State::Unfetched {
            return None;
        }
        self.state = State::Fetching;
        let request = GetUsageSummary {
            operation_id: self.read.begin("diagnostics-choices"),
            range,
            filter: UsageFilter::default(),
        };
        self.request = Some(request.clone());
        Some(request)
    }

    /// The same question again, once the operation of the last ask settled.
    pub(super) fn ask_again(&mut self) -> Option<GetUsageSummary> {
        if self.state == State::Fetching && self.read.take_ask_again() {
            return self.request.clone();
        }
        None
    }

    pub(super) fn generation(&self) -> u64 {
        self.read.generation()
    }

    /// The answer of the ask made at `generation`; `data` is the summary's choices and day.
    pub(super) fn answered(
        &mut self,
        generation: u64,
        view: &workbench_protocol::operation::OperationView,
        data: Option<(UsageRange, String, UsageFacets)>,
    ) {
        let Some((range, day, facets)) = self.read.accept(generation, view, data) else {
            self.settle_failure();
            return;
        };
        self.adopt(range, &day, &facets);
    }

    /// The ask itself was refused or lost.
    pub(super) fn refused(&mut self, generation: u64, message: String) {
        self.read.fail(generation, message);
        self.settle_failure();
    }

    fn settle_failure(&mut self) {
        if self.state == State::Fetching
            && let Phase::Failed(text) = self.read.phase()
        {
            self.state = State::Failed(text.clone());
        }
    }
}
