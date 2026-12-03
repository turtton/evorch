//! Branches in the thread view (ADR 0045 E8): the footer under each completed turn that
//! branches the conversation there and chooses between the versions of the turn, and the
//! history a branch inherits from the conversation it was made from.
//!
//! Everything here is read from the core's projection: a thread's `branch_origin` names its
//! parent and the completed turn it starts after, and the turn's boundary row
//! (`MessageRole::TurnBoundary`) names the run and message count a branch of it is made
//! from. The versions of a turn are the thread that owns it and the forks made from it, so
//! choosing one is only a selection.
//!
//! A branch shows its parent's own history through the branch point, read page by page like
//! any thread's: no row of the parent after the point is ever shown, and a late page of
//! another thread never lands in this one because the rows are picked from the cache by
//! thread and boundary each frame.
use std::collections::BTreeMap;

use egui::Ui;
use workbench_protocol::{ids::*, views::*, wire::MessageCount};

use workbench_protocol::commands::ForkSeed;

use crate::core_client::branches::{BranchRequest, BranchView, Point};
use crate::core_client::cache::Cache;
use crate::core_client::connection::Action;
use crate::core_client::features::Navigation;
use crate::core_client::shell::Effect;
use crate::model::failure_text::english;
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::*;
use crate::theme::widgets::{accessible, ghost, icon_button};

/// A page of a thread's history the inherited rows wait for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::core_client) enum Pull {
    First(ThreadId),
    Older(ThreadId),
}

impl Pull {
    pub(in crate::core_client) fn action(self) -> Action {
        match self {
            Self::First(thread) => Action::History(thread, None, false),
            Self::Older(thread) => Action::History(thread, None, true),
        }
    }
}

/// What a thread shows above its own rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::core_client) enum Inheritance<'a> {
    /// Not a branch.
    None,
    /// A branch whose own first page is not here yet.
    Waiting,
    /// A branch whose own history has older pages not read yet. What it inherits would sit
    /// above the oldest of its own rows, so it is shown once those are read (scrolling up
    /// reads them); the parent's pages are read meanwhile, apart from the scrolling.
    OwnUnread,
    /// The rows of the ancestors through the branch point, and the thread whose older
    /// pages lie above them.
    Ready {
        rows: Vec<&'a CommittedMessage>,
        top: &'a ThreadId,
    },
    /// The page to ask for now, unless one is on its way.
    Reading(Option<Pull>),
    Unreadable {
        why: String,
        retry: Option<Pull>,
    },
}

enum Blocked {
    Reading(Option<Pull>),
    Unreadable(String, Option<Pull>),
}

struct Prefix<'a> {
    rows: Vec<&'a CommittedMessage>,
    top: &'a ThreadId,
}

fn origin_of<'a>(cache: &'a Cache, thread: &ThreadId) -> Option<&'a BranchOrigin> {
    cache.threads.get(thread.as_str())?.branch_origin.as_ref()
}

/// Whether `thread` was made by branching another.
pub(in crate::core_client) fn is_branch(cache: &Cache, thread: &ThreadId) -> bool {
    origin_of(cache, thread).is_some()
}

/// The snapshot can rule out inheritance before any history pages arrive.
pub(in crate::core_client) fn unavailable_ancestry<'a>(
    cache: &'a Cache,
    mut thread: &'a ThreadId,
) -> bool {
    let mut visited = std::collections::BTreeSet::new();
    while let Some(origin) = origin_of(cache, thread) {
        thread = &origin.parent_thread;
        if !cache.threads.contains_key(thread.as_str()) || !visited.insert(thread) {
            return true;
        }
    }
    false
}

fn own<'a>(cache: &'a Cache, thread: &ThreadId) -> Vec<&'a CommittedMessage> {
    cache
        .history
        .get(thread.as_str())
        .into_iter()
        .flatten()
        .filter(|message| cache.shows_in_thread(message))
        .collect()
}

fn is_point(message: &CommittedMessage, point: &ForkSeed) -> bool {
    message.role == MessageRole::TurnBoundary
        && message.run == point.source_run_id
        && message.context_len == Some(point.context_len)
}

/// The thread's first page is in; else why it is not.
fn first_page(cache: &Cache, thread: &ThreadId) -> Result<(), Blocked> {
    let key = thread.as_str();
    if cache.history_loading(key) {
        return Err(Blocked::Reading(None));
    }
    if cache.older.contains_key(key) {
        return Ok(());
    }
    if cache.history_read_failed(key) {
        return Err(Blocked::Unreadable(
            "the history could not be read".into(),
            Some(Pull::First(thread.clone())),
        ));
    }
    Err(Blocked::Reading(
        cache.want_history(key).then(|| Pull::First(thread.clone())),
    ))
}

fn has_older(cache: &Cache, thread: &ThreadId) -> bool {
    matches!(cache.older.get(thread.as_str()), Some(Some(_)))
}

/// The next older page of a thread that has one: asked for, or why it is not.
fn older_page(cache: &Cache, thread: &ThreadId) -> Blocked {
    let key = thread.as_str();
    if cache.older_loading(key) {
        Blocked::Reading(None)
    } else if cache.older_read_failed(key) {
        // The cursor may no longer be valid (the core refuses one whose history changed, as
        // when the thread gained a lane), so the way back is from the newest page, and the
        // search for the point starts again from there.
        Blocked::Unreadable(
            "earlier messages could not be read".into(),
            Some(Pull::First(thread.clone())),
        )
    } else {
        Blocked::Reading(Some(Pull::Older(thread.clone())))
    }
}

/// The rows of `owner`'s conversation through `point`: what it inherited, then its own rows
/// up to and including the boundary row. A branch's own rows are read whole first, so that
/// what it inherited sits directly above them.
fn prefix<'a>(
    cache: &'a Cache,
    owner: &'a ThreadId,
    point: &ForkSeed,
    visited: &mut Vec<&'a ThreadId>,
) -> Result<Prefix<'a>, Blocked> {
    if visited.contains(&owner) {
        return Err(Blocked::Unreadable("the branches form a loop".into(), None));
    }
    visited.push(owner);
    if !cache.threads.contains_key(owner.as_str()) {
        return Err(Blocked::Unreadable(
            "the conversation this was branched from is not available".into(),
            None,
        ));
    }
    first_page(cache, owner)?;
    let origin = origin_of(cache, owner);
    if origin.is_some() && has_older(cache, owner) {
        return Err(older_page(cache, owner));
    }
    let (mut rows, top) = match origin {
        Some(origin) => {
            let inherited = prefix(cache, &origin.parent_thread, &origin.point, visited)?;
            (inherited.rows, inherited.top)
        }
        None => (Vec::new(), owner),
    };
    let own = own(cache, owner);
    match own.iter().position(|message| is_point(message, point)) {
        Some(at) => {
            rows.extend(&own[..=at]);
            Ok(Prefix { rows, top })
        }
        None if has_older(cache, owner) => Err(older_page(cache, owner)),
        None => Err(Blocked::Unreadable(
            "the branch point is not in the conversation it was made from".into(),
            None,
        )),
    }
}

/// What the ancestors of `thread` hold through its branch point, whether or not the
/// thread's own history is all read.
fn resolve<'a>(cache: &'a Cache, thread: &'a ThreadId) -> Inheritance<'a> {
    let Some(origin) = origin_of(cache, thread) else {
        return Inheritance::None;
    };
    match prefix(
        cache,
        &origin.parent_thread,
        &origin.point,
        &mut vec![thread],
    ) {
        Ok(Prefix { rows, top }) => Inheritance::Ready { rows, top },
        Err(Blocked::Reading(pull)) => Inheritance::Reading(pull),
        Err(Blocked::Unreadable(why, retry)) => Inheritance::Unreadable { why, retry },
    }
}

/// What `thread` shows above its own rows.
pub(in crate::core_client) fn inheritance<'a>(
    cache: &'a Cache,
    thread: &'a ThreadId,
) -> Inheritance<'a> {
    if origin_of(cache, thread).is_none() {
        return Inheritance::None;
    }
    match cache.older.get(thread.as_str()) {
        None => Inheritance::Waiting,
        Some(Some(_)) => Inheritance::OwnUnread,
        Some(None) => resolve(cache, thread),
    }
}

/// The page of an ancestor's history `thread`'s inherited rows wait for, to be asked for
/// without the person's help: once the thread's own first page is in, however much of its
/// own history is still unread.
pub(in crate::core_client) fn pull(cache: &Cache, thread: &ThreadId) -> Option<Pull> {
    cache.older.get(thread.as_str())?;
    // A branch's own older read failed and its history was read again from the newest page:
    // its own pages are read back by themselves, as far as they had been.
    if is_branch(cache, thread) && cache.regains(thread.as_str()) {
        return Some(Pull::Older(thread.clone()));
    }
    match resolve(cache, thread) {
        Inheritance::Reading(pull) => pull,
        // The rows are shown; what was read before a failure and a read from the newest page
        // again is read back by itself, as far as it had been.
        Inheritance::Ready { top, .. } => cache
            .regains(top.as_str())
            .then(|| Pull::Older(top.clone())),
        _ => None,
    }
}

/// A line above a branch's own rows while its inherited rows are not shown.
pub(super) fn inheritance_status(
    ui: &mut Ui,
    inheritance: &Inheritance<'_>,
    effects: &mut Vec<Effect>,
) {
    match inheritance {
        Inheritance::Reading(_) => {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0));
                ui.label(muted("Loading inherited history…"));
            });
        }
        Inheritance::Unreadable { why, retry } => {
            ui.horizontal(|ui| {
                ui.label(muted(format!("Could not read inherited history: {why}")));
                if let Some(retry) = retry
                    && ui.add(ghost("Retry")).clicked()
                {
                    effects.push(Effect::send(retry.clone().action()));
                }
            });
        }
        Inheritance::OwnUnread => {
            ui.label(muted(
                "Scroll up to load earlier messages in this conversation. Inherited history will appear above them.",
            ));
        }
        Inheritance::None | Inheritance::Waiting | Inheritance::Ready { .. } => {}
    }
}

/// A number that differs when what `inheritance_status` or the footers draw changes height.
pub(super) fn layout_key(inheritance: &Inheritance<'_>, footers: Option<&Footers<'_>>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::mem::discriminant(inheritance).hash(&mut hasher);
    if let Some(footers) = footers {
        footers.view.branching.refusals().hash(&mut hasher);
    }
    hasher.finish()
}

/// The footers of one thread view: which completed turns offer a branch, and the versions
/// of each.
pub(super) struct Footers<'a> {
    cache: &'a Cache,
    view: BranchView<'a>,
    /// The thread whose screen this is.
    shown: &'a ThreadId,
    /// The forks of each completed turn, by the thread that owns it, in thread id order.
    forks: BTreeMap<(&'a ThreadId, &'a RunId, MessageCount), Vec<&'a ThreadSummary>>,
}

impl<'a> Footers<'a> {
    pub(super) fn new(cache: &'a Cache, view: BranchView<'a>, shown: &'a ThreadId) -> Self {
        let mut forks: BTreeMap<_, Vec<&ThreadSummary>> = BTreeMap::new();
        for thread in cache.threads.values() {
            if let Some(origin) = &thread.branch_origin {
                forks
                    .entry((
                        &origin.parent_thread,
                        &origin.point.source_run_id,
                        origin.point.context_len,
                    ))
                    .or_default()
                    .push(thread);
            }
        }
        Self {
            cache,
            view,
            shown,
            forks,
        }
    }

    /// Whether the boundary row `message` gets a footer: a completed turn of a root chat run
    /// of the Worker or the Orchestrator, in a conversation that is not a lane's.
    pub(super) fn wants(&self, message: &CommittedMessage) -> bool {
        message.role == MessageRole::TurnBoundary
            && message.context_len.is_some()
            && self
                .cache
                .runs
                .get(message.run.as_str())
                .is_some_and(|run| {
                    run.parent_run.is_none()
                        && matches!(run.role, RunRole::Worker | RunRole::Orchestrator)
                })
            && self
                .cache
                .threads
                .get(message.thread.as_str())
                .is_some_and(|owner| &owner.project == self.view.project)
            && !self.view.is_lane(self.cache, &message.thread)
    }

    /// The conversation that owns the turn (unless it is an old rewind, which is never a
    /// version), then the forks of it.
    pub(super) fn versions(&self, owner: &ThreadId, point: &Point) -> Vec<&'a ThreadSummary> {
        let Some(owner_summary) = self.cache.threads.get(owner.as_str()) else {
            return Vec::new();
        };
        let mut versions = Vec::new();
        if self.view.is_original(self.cache, owner) {
            versions.push(owner_summary);
        }
        if let Some(forks) = self.forks.get(&(owner, &point.run, point.context_len)) {
            versions.extend(
                forks
                    .iter()
                    .copied()
                    .filter(|fork| fork.project == owner_summary.project && fork.id != *owner),
            );
        }
        versions
    }

    /// Whether the versions of a turn are offered in the view of `self.shown`: two or more
    /// are a choice. A lone one is a choice only when the owner is not among the versions (an
    /// old rewind, which is never one) and it is not the thread shown: its forks are then the
    /// only way over, from the rewind itself and from any thread that inherits the turn.
    /// With the owner listed, a lone version is the owner, and nothing is offered.
    pub(super) fn offers_versions(&self, owner: &ThreadId, versions: &[&ThreadSummary]) -> bool {
        let owner_listed = versions.iter().any(|version| &version.id == owner);
        versions.len() > 1
            || (!owner_listed && versions.iter().any(|version| &version.id != self.shown))
    }

    /// The footer under the completed turn `message` ends.
    pub(super) fn draw(&self, ui: &mut Ui, message: &CommittedMessage, effects: &mut Vec<Effect>) {
        let Some(context_len) = message.context_len else {
            return;
        };
        let owner = &message.thread;
        let point = Point {
            run: message.run.clone(),
            context_len,
        };
        let versions = self.versions(owner, &point);
        let branching = self.view.branching;
        let creating = branching.creating(owner, &point);
        ui.horizontal(|ui| {
            const BRANCH_LABEL: &str = "Branch from here";
            let button = ui.add_enabled(
                !creating,
                ghost(muted(icons::with_icon(icons::GIT_BRANCH, BRANCH_LABEL))),
            );
            accessible(&button, BRANCH_LABEL);
            if button
                .on_hover_text("Start a new conversation with the history through this turn.")
                .clicked()
            {
                effects.push(Effect::Branch(BranchRequest {
                    project: self.view.project.clone(),
                    from: self.shown.clone(),
                    parent: owner.clone(),
                    point: point.clone(),
                }));
            }
            if creating {
                ui.add(egui::Spinner::new().size(14.0));
                ui.label(muted("Creating branch…"));
            }
            if self.offers_versions(owner, &versions) {
                self.version_controls(ui, owner, &versions, effects);
            }
        });
        if let Some(reason) = branching.refusal(owner, &point) {
            let shown = english(reason);
            let response = ui.add(
                egui::Label::new(
                    egui::RichText::new(format!("Branch not confirmed: {shown}"))
                        .color(palette().ERROR_FG)
                        .size(FONT_SMALL),
                )
                .wrap(),
            );
            if shown != reason {
                response.on_hover_text(reason);
            }
        }
        if let Some(origin) = self
            .cache
            .threads
            .get(self.shown.as_str())
            .and_then(|shown| shown.branch_origin.as_ref())
            .filter(|origin| {
                &origin.parent_thread == owner
                    && origin.point.source_run_id == point.run
                    && origin.point.context_len == point.context_len
            })
        {
            self.branch_point(ui, origin);
        }
    }

    /// `‹ Version 2/3 ›` and the list of the versions by title. Which one is current: the thread
    /// shown if it is one of them, else the one that owns the turn (what the rows above are).
    /// When neither is a version (the thread shown is an old rewind that owns the turn) none
    /// is current: the arrows reach the last and the first.
    fn version_controls(
        &self,
        ui: &mut Ui,
        owner: &ThreadId,
        versions: &[&ThreadSummary],
        effects: &mut Vec<Effect>,
    ) {
        let current = versions
            .iter()
            .position(|version| &version.id == self.shown)
            .or_else(|| versions.iter().position(|version| &version.id == owner));
        let select = |version: &ThreadSummary| {
            Effect::Navigate(Navigation::SelectThread {
                project: version.project.clone(),
                thread: version.id.clone(),
            })
        };
        let before = match current {
            Some(current) => current.checked_sub(1),
            None => versions.len().checked_sub(1),
        };
        let after = match current {
            Some(current) => (current + 1 < versions.len()).then_some(current + 1),
            None => (!versions.is_empty()).then_some(0),
        };
        let previous = ui.add_enabled_ui(before.is_some(), |ui| {
            icon_button(ui, icons::CARET_LEFT, "Previous version")
        });
        if let Some(before) = before
            && previous.inner.clicked()
        {
            effects.push(select(versions[before]));
        }
        let place = current.map_or_else(|| "-".to_owned(), |current| (current + 1).to_string());
        ui.menu_button(muted(format!("Version {place}/{}", versions.len())), |ui| {
            for (at, version) in versions.iter().enumerate() {
                let label = if &version.id == owner {
                    format!("Version {} (original): {}", at + 1, version.title)
                } else {
                    format!("Version {}: {}", at + 1, version.title)
                };
                if ui.selectable_label(Some(at) == current, label).clicked() {
                    effects.push(select(version));
                    ui.close();
                }
            }
        });
        let next = ui.add_enabled_ui(after.is_some(), |ui| {
            icon_button(ui, icons::CARET_RIGHT, "Next version")
        });
        if let Some(after) = after
            && next.inner.clicked()
        {
            effects.push(select(versions[after]));
        }
    }

    /// Where this branch leaves the conversation it was made from.
    fn branch_point(&self, ui: &mut Ui, origin: &BranchOrigin) {
        let parent = self
            .cache
            .threads
            .get(origin.parent_thread.as_str())
            .map_or("", |parent| parent.title.as_str());
        ui.separator();
        ui.label(muted(format!(
            "Branch point: history above is from “{parent}”. This conversation continues below."
        )));
    }
}

#[cfg(test)]
mod tests;
