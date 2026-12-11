//! The public threads of a source on the host (ADR 0049 §2, §3; DC-2, DC-8).
//!
//! Three things happen here and none of them writes to Discord:
//!
//! - **Discovery** on the tick: the active public threads of the registered parent are listed
//!   with one REST call, the first listing is only a baseline, and a thread created since is
//!   announced once, with its title and its creator's highest role, when everyone it comes
//!   from may be notified. A thread that is not new, or not a public thread of this parent,
//!   leaves nothing behind.
//! - **Subscription**: a wish stored by evorch. A subscribed thread is followed from the newest
//!   message it had when it was subscribed; nothing is delivered after it is unsubscribed.
//! - **Reading**: what the agent may see of a thread, judged afresh at every call. These
//!   entries are reached by the intake's `discord_read` and `discord_subscribe` through the host.
//!
//! A thread comes from its creator and, when it was started from a message, the author of that
//! message. One blocked origin hides the thread everywhere (no title, no cursor, no count, no
//! wake, no reference); one ignored origin keeps it from being announced or counted but leaves it
//! readable to whoever holds a reference. No call lists threads: a reference comes with the
//! announcement of a thread, or with the notices of one that is followed. If an origin cannot be established, the thread is hidden.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use config::{
    AuthorKind, DiscordBinding, DiscordEpochs, DiscordId, OriginAuthor, RefKind, RoleResolution,
    ThreadOrigin, TopRole, Visibility,
};
use runtime::AgentRuntime;
use runtime::discord_delivery::{ScannedMessage, ScannedThread};
use runtime::discord_tools::{DiscordCaller, DiscordToolAnswer};
use serde_json::{Value, json};
use storage::discord_notice::{
    DiscordFloor, DiscordNotice, DiscordThreadRow, DiscordThreadSettlement,
};
use storage::discord_role::DiscordRoleObservation;

use super::{Connection, DiscordHost, Live, TickBudget};
use crate::discord::adapter::{
    Baseline, DiscordAdapter, GuildRoles, MemberFacts, PAGE_LIMIT, PageAnchor, PublicThread,
    StarterMark, snowflake_ms,
};
use crate::discord::read::{self, Floor};
use crate::discord::rest::RestError;

// What a REST request is counted as in the limits below: one HTTP request to Discord, whatever it
// asks for: the list of active threads, one thread, the message a thread started from, the
// thread-starter message of a thread, the guild's roles, one member. Reading one page of
// messages is counted as [`PAGE_REQUESTS`], whatever the page holds (see there).

/// REST requests the threads of one source may spend in one tick: its list, the judgement of the
/// threads it announces or follows, and their pages (per source, per tick).
pub(super) const REQUESTS_PER_TICK: usize = 40;
/// REST requests the threads of all the sources of a host may spend in one tick, together.
pub(super) const REQUESTS_PER_TICK_ALL: usize = 80;
/// New threads one source judges in one tick; the rest wait for the next.
pub const NEW_THREADS_PER_TICK: usize = 10;
/// Pages of one subscribed thread read in one tick.
pub const THREAD_PAGES_PER_TICK: usize = 2;
/// Member lookups one explicit call may make for one thread, or one source when its pending
/// notices are judged.
pub const CALL_LOOKUPS: usize = 50;
/// REST requests one explicit call may make for one thread (`overview`, `messages`, the judgement
/// and the starting page of `subscribe`) and for the pending notices of the threads of one source
/// before they are adopted.
pub const CALL_REQUESTS: usize = 150;
/// Longest overview, in Unicode scalars.
pub const OVERVIEW_SCALARS: usize = 200;

/// The most threads of one parent that `discord_read(sources)` lists.
pub const SOURCE_THREADS_LISTED: usize = 10;
/// Longest answer of an explicit call, after escaping.
const MAX_ANSWER_BYTES: usize = 12 * 1024;
/// What reading one page of messages is counted as: the page and, when it comes back empty, the
/// three requests that make an empty history believable (channel, guild, the bot as a member).
const PAGE_REQUESTS: usize = 4;
/// Messages of a thread one overview page looks through.
const OVERVIEW_PAGE: u8 = 50;
const OVERVIEW_PAGES: usize = 2;

/// What to do when a lookup could not be finished.
#[derive(Debug)]
enum Stop {
    /// Nothing was learned and Discord may say otherwise next time: the caller stops and the
    /// error is handled like a failed page read.
    Transient(RestError),
    /// The allowance of this call or tick is spent.
    Exhausted,
}

fn transient(error: &RestError) -> bool {
    matches!(
        error,
        RestError::Unauthorized
            | RestError::CredentialLost
            | RestError::RateLimited { .. }
            | RestError::Server(_)
            | RestError::TimedOut
            | RestError::NotSent
            | RestError::Interrupted
    )
}

fn finish(stop: Stop) -> Result<(), RestError> {
    match stop {
        Stop::Transient(error) => Err(error),
        Stop::Exhausted => Ok(()),
    }
}

/// What a call or a tick may still spend.
#[derive(Debug, Clone, Copy)]
struct Allowance {
    requests: usize,
    lookups: usize,
}

impl Allowance {
    fn request(&mut self) -> Result<(), Stop> {
        self.requests = self.requests.checked_sub(1).ok_or(Stop::Exhausted)?;
        Ok(())
    }

    /// Room for reading one page of messages: the page, and the three requests an empty answer
    /// needs before it can be believed (the channel, the guild, the bot as a member). Reserved
    /// whole, so that what a page costs never depends on what it holds.
    fn page(&mut self) -> Result<(), Stop> {
        self.requests = self
            .requests
            .checked_sub(PAGE_REQUESTS)
            .ok_or(Stop::Exhausted)?;
        Ok(())
    }
}

/// Judges the people a thread comes from, with the members and the guild roles it asked for
/// kept for the rest of the operation.
struct Judge<'a> {
    adapter: &'a DiscordAdapter,
    binding: &'a DiscordBinding,
    allowance: Allowance,
    roles: Option<Option<GuildRoles>>,
    members: HashMap<DiscordId, Option<MemberFacts>>,
    /// [`DiscordHost::role_epoch`] when the tick this judge belongs to began; `0` for a judge of a
    /// single call, which commits nothing.
    role_epoch: u64,
    /// The host clock (milliseconds) when the tick this judge belongs to began.
    since_ms: i64,
}

impl<'a> Judge<'a> {
    fn new(adapter: &'a DiscordAdapter, binding: &'a DiscordBinding, allowance: Allowance) -> Self {
        Self {
            adapter,
            binding,
            allowance,
            roles: None,
            members: HashMap::new(),
            role_epoch: 0,
            since_ms: 0,
        }
    }

    /// The guild's roles, asked for once. `None` when they cannot be had: no role is guessed.
    async fn roles(&mut self) -> Result<Option<&GuildRoles>, Stop> {
        if self.roles.is_none() {
            self.allowance.request()?;
            self.roles = Some(match self.adapter.guild_roles().await {
                Ok(roles) => Some(roles),
                Err(error) if transient(&error) => return Err(Stop::Transient(error)),
                Err(_) => None,
            });
        }
        Ok(self.roles.as_ref().and_then(Option::as_ref))
    }

    /// A member, asked for once. `None`: Discord does not know the user as a member, or would
    /// not say; the judgement then has to allow for every role rule.
    async fn member(&mut self, user: &DiscordId) -> Result<Option<MemberFacts>, Stop> {
        if let Some(known) = self.members.get(user) {
            return Ok(known.clone());
        }
        if self.allowance.lookups == 0 {
            return Err(Stop::Exhausted);
        }
        self.allowance.request()?;
        self.allowance.lookups -= 1;
        let found = match self.adapter.member_facts(user).await {
            Ok(found) => found,
            Err(error) if transient(&error) => return Err(Stop::Transient(error)),
            Err(_) => None,
        };
        self.members.insert(user.clone(), found.clone());
        Ok(found)
    }

    /// What the member lookups this judge made showed: the roles of the people Discord answered with a
    /// member. A judgement made without a lookup (no rule asks for the roles), a member Discord does not
    /// know, one held for a role change, or a lookup that failed says nothing about what a person holds
    /// and is not among them.
    fn observation(&self, now_ms: i64) -> DiscordRoleObservation {
        DiscordRoleObservation {
            members: self
                .members
                .iter()
                .filter_map(|(user, facts)| {
                    facts.as_ref().map(|facts| {
                        (
                            user.to_string(),
                            facts.roles.iter().map(ToString::to_string).collect(),
                        )
                    })
                })
                .collect(),
            since_ms: self.since_ms,
            now_ms,
        }
    }

    /// The roles of an author for the judgement; `None` when they could not be resolved. An
    /// author the owner's rules never ask the roles of needs no lookup.
    async fn roles_of(&mut self, author: &DiscordId) -> Result<Option<Vec<DiscordId>>, Stop> {
        if !self.binding.requires_role_resolution(author) {
            return Ok(Some(Vec::new()));
        }
        Ok(self.member(author).await?.map(|facts| facts.roles))
    }

    /// Where `thread` comes from. `None` when that cannot be established, which hides the
    /// thread: a creator Discord does not name, or a starting message that cannot be looked up.
    async fn origin(&mut self, thread: &PublicThread) -> Result<Option<ThreadOrigin>, Stop> {
        let Some(creator) = thread.creator.clone() else {
            return Ok(None);
        };
        self.allowance.request()?;
        // A thread started from a message has that message's ID. A thread started on its own
        // has no such message in the parent: Discord says so with `404`.
        let starter = match self
            .adapter
            .fetch_detected_in(&self.binding.channel_id, &thread.id)
            .await
        {
            Ok(found) => found,
            Err(error) if transient(&error) => return Err(Stop::Transient(error)),
            Err(_) => return Ok(None),
        };
        if starter.is_none() {
            // No such message in the parent is two things: a thread made on its own, and a thread
            // started from a message that has been deleted since. Only the first has no author to
            // judge; the second might come from a blocked person, so it stays hidden.
            self.allowance.request()?;
            match self.adapter.starter_mark(&thread.id).await {
                Ok(StarterMark::Standalone) => {}
                Ok(StarterMark::FromMessage | StarterMark::Unknown) => return Ok(None),
                Err(error) if transient(&error) => return Err(Stop::Transient(error)),
                Err(_) => return Ok(None),
            }
        }
        let facts = self.member(&creator).await?;
        let creator_author = OriginAuthor {
            author: creator.clone(),
            kind: if facts.as_ref().is_some_and(|facts| facts.bot) {
                AuthorKind::Bot
            } else {
                AuthorKind::Human
            },
            roles: facts.map(|facts| facts.roles),
        };
        let starter = match starter {
            None => None,
            Some(message) => {
                let roles = if message.author == creator {
                    creator_author.roles.clone()
                } else {
                    self.roles_of(&message.author).await?
                };
                Some(OriginAuthor {
                    author: message.author,
                    kind: message.kind,
                    roles,
                })
            }
        };
        Ok(Some(ThreadOrigin {
            creator: creator_author,
            starter,
        }))
    }
}

/// What Discord and the owner's rules say of a public thread now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::discord) enum ThreadStanding {
    /// The thread is there and the agent may see it: how far, by the least visible of the people
    /// it comes from, and whether Discord has archived it (a post into an archived thread
    /// unarchives it, which nothing here may cause).
    Shown {
        visibility: Visibility,
        archived: bool,
        /// The title Discord has for it now.
        title: String,
    },
    /// The thread may not be shown: one of its origins is blocked, or an origin cannot be
    /// established.
    Hidden,
    /// Discord has no such public thread of the registered parent any more.
    Gone,
    /// Nothing could be established now: a failed request, or an allowance that was spent.
    Unknown,
}

/// The standing of `thread` as Discord has it now, judged from everyone it comes from like every
/// other look at a thread. It writes nothing, and it never says a thread is shown unless every
/// part of the judgement was answered: the writes of a reply and of a deletion need the same
/// answer as a read.
pub(in crate::discord) async fn thread_standing(
    adapter: &DiscordAdapter,
    binding: &DiscordBinding,
    thread: &DiscordId,
) -> ThreadStanding {
    let mut judge = Judge::new(
        adapter,
        binding,
        Allowance {
            requests: CALL_REQUESTS,
            lookups: CALL_LOOKUPS,
        },
    );
    if judge.allowance.request().is_err() {
        return ThreadStanding::Unknown;
    }
    let found = match adapter.public_thread(thread).await {
        Ok(Some(found)) => found,
        Ok(None) => return ThreadStanding::Gone,
        Err(_) => return ThreadStanding::Unknown,
    };
    match judge.origin(&found).await {
        Ok(Some(origin)) => match binding.judge_thread(&origin, None).visibility {
            Visibility::Hidden => ThreadStanding::Hidden,
            visibility => ThreadStanding::Shown {
                visibility,
                archived: found.archived,
                title: found.title.clone(),
            },
        },
        Ok(None) => ThreadStanding::Hidden,
        Err(_) => ThreadStanding::Unknown,
    }
}

impl DiscordHost {
    /// What a source's tick does for its threads, after its channel history: list the active
    /// public threads, announce the new ones, and follow the subscribed ones. A source whose
    /// discovery is off asks Discord for nothing.
    pub(super) async fn threads_step(
        &self,
        runtime: &AgentRuntime,
        connection: &Arc<Connection>,
        live: &Live,
        budget: &mut TickBudget,
    ) -> Result<(), RestError> {
        let binding = &live.binding;
        if !binding.discover_public_threads || budget.thread_requests == 0 {
            return Ok(());
        }
        let epochs = live.epochs();
        let channel = binding.channel_id.to_string();
        let Ok(Some(state)) = self.storage.discord_scan_state(channel) else {
            return Ok(());
        };
        if !state.initialized || state.generation != epochs.generation.get() {
            return Ok(());
        }
        let Some(parent_floor) = state.floor.clone() else {
            return Ok(());
        };
        let allowance = Allowance {
            requests: budget.thread_requests.min(REQUESTS_PER_TICK),
            lookups: budget.lookups,
        };
        let mut judge = Judge::new(&connection.adapter, binding, allowance);
        judge.role_epoch = budget.role_epoch;
        judge.since_ms = budget.since_ms;
        let result = async {
            self.discover(
                runtime,
                connection,
                live,
                &mut judge,
                state.thread_floor_ms,
                &parent_floor,
            )
            .await?;
            if state.thread_floor_ms.is_some() {
                self.follow_subscribed(runtime, connection, live, &mut judge)
                    .await?;
            }
            Ok(())
        }
        .await;
        budget.thread_requests -= allowance.requests - judge.allowance.requests;
        budget.lookups -= allowance.lookups - judge.allowance.lookups;
        result
    }

    async fn discover(
        &self,
        runtime: &AgentRuntime,
        connection: &Arc<Connection>,
        live: &Live,
        judge: &mut Judge<'_>,
        floor_ms: Option<i64>,
        parent_floor: &DiscordFloor,
    ) -> Result<(), RestError> {
        let binding = &live.binding;
        let epochs = live.epochs();
        if let Err(stop) = judge.allowance.request() {
            return finish(stop);
        }
        let listed = connection.adapter.active_public_threads().await?;
        let Some(floor_ms) = floor_ms else {
            // The first listing under this connection is a baseline: what is active now is not
            // new, and neither is anything that existed before the newest time Discord has shown
            // (the parent's baseline message, an active thread) or this clock says it is now. A
            // thread made before this moment and archived at it is therefore never taken for a new
            // one when it opens again; a thread made in a gap this cannot see is not announced.
            let parent_ms = match parent_floor {
                DiscordFloor::At(id) => DiscordId::try_from(id.as_str())
                    .map(|id| snowflake_ms(&id))
                    .unwrap_or(0),
                DiscordFloor::Empty => 0,
            };
            let listed_ms = listed
                .iter()
                .map(|thread| thread.created_ms)
                .max()
                .unwrap_or(0);
            let floor = listed_ms.max(parent_ms).max(self.clock.now_ms());
            if self
                .current(&live.resolved.name, epochs.generation)
                .is_some_and(|current| current.epochs == epochs)
            {
                let _ = self.storage.begin_discord_thread_discovery(
                    binding.channel_id.to_string(),
                    binding.intake_thread.clone(),
                    epochs.generation.get(),
                    epochs.policy.get(),
                    floor,
                );
            }
            return Ok(());
        };
        let known: HashSet<String> = self
            .storage
            .discord_known_threads(
                binding.channel_id.to_string(),
                epochs.generation.get(),
                epochs.policy.get(),
            )
            .map(|known| known.into_iter().collect())
            .unwrap_or_default();
        let fresh: Vec<&PublicThread> = listed
            .iter()
            .filter(|thread| thread.created_ms > floor_ms && !known.contains(thread.id.as_str()))
            .take(NEW_THREADS_PER_TICK)
            .collect();
        if fresh.is_empty() {
            return Ok(());
        }
        let mut scanned = Vec::new();
        let mut stopped = None;
        for thread in fresh {
            match self.scan_new_thread(live, judge, thread).await {
                Ok(Some(found)) => scanned.push(found),
                Ok(None) => {}
                Err(stop) => {
                    stopped = Some(stop);
                    break;
                }
            }
        }
        if !scanned.is_empty()
            && let Some(current) = self
                .current(&live.resolved.name, epochs.generation)
                .filter(|current| current.epochs == epochs)
        {
            // A refused commit leaves the threads unrecorded: they are judged again next tick. So
            // does a role change since the tick began, whose people may be one side of it.
            if self.role_epoch.load(std::sync::atomic::Ordering::SeqCst) != judge.role_epoch {
                return stopped.map_or(Ok(()), finish);
            }
            // What this scan's member lookups showed is written with the threads, in one transaction:
            // a failure leaves both for the next tick.
            let _ = runtime.commit_discord_threads_observing(
                &current.binding,
                current.epochs,
                &scanned,
                judge.observation(self.clock.now_ms()),
            );
        }
        stopped.map_or(Ok(()), finish)
    }

    /// One new thread, judged. `None` when it cannot be committed yet (no reference could be
    /// issued).
    async fn scan_new_thread(
        &self,
        live: &Live,
        judge: &mut Judge<'_>,
        thread: &PublicThread,
    ) -> Result<Option<ScannedThread>, Stop> {
        let binding = &live.binding;
        let epochs = live.epochs();
        let Some(origin) = judge.origin(thread).await? else {
            // An origin that cannot be established: recorded as judged and not announced.
            let origin = hidden_origin(binding);
            return Ok(Some(quiet(thread, origin)));
        };
        let visibility = binding.judge_thread(&origin, None).visibility;
        if visibility != Visibility::Normal {
            return Ok(Some(quiet(thread, origin)));
        }
        self.names.record_thread(&thread.id, &thread.title);
        let roles = judge.roles().await?.cloned();
        let judged = binding.judge_thread(&origin, roles.as_ref().map(|roles| &roles.order));
        let creator_role = roles
            .as_ref()
            .and_then(|roles| match &judged.creator_top_role {
                TopRole::Role(role) => roles.name_of(role).map(str::to_owned),
                TopRole::Everyone => roles.name_of(&binding.guild_id).map(str::to_owned),
                TopRole::Unknown => None,
            });
        let source_ref = self.refs.issue(
            RefKind::Source,
            binding,
            &epochs,
            binding.channel_id.clone(),
        );
        let thread_ref = self.refs.issue_in_thread(
            RefKind::Thread,
            binding,
            &epochs,
            thread.id.clone(),
            thread.id.clone(),
            0,
        );
        let (Some(source_ref), Some(thread_ref)) = (source_ref, thread_ref) else {
            return Ok(None);
        };
        Ok(Some(ScannedThread {
            thread: thread.id.clone(),
            title: thread.title.clone(),
            creator_role,
            source_ref,
            thread_ref,
            created_ms: created_ms_of(thread, &origin),
            origin,
        }))
    }

    /// Follow the subscribed threads of a source, taking turns from a different one each tick.
    async fn follow_subscribed(
        &self,
        runtime: &AgentRuntime,
        connection: &Arc<Connection>,
        live: &Live,
        judge: &mut Judge<'_>,
    ) -> Result<(), RestError> {
        let epochs = live.epochs();
        let Ok(rows) = self.storage.discord_subscribed_threads(
            live.binding.channel_id.to_string(),
            epochs.generation.get(),
        ) else {
            return Ok(());
        };
        if rows.is_empty() {
            return Ok(());
        }
        let start = self.rotation.load(std::sync::atomic::Ordering::Relaxed) % rows.len();
        for index in 0..rows.len() {
            let row = &rows[(start + index) % rows.len()];
            if judge.allowance.requests == 0 {
                break;
            }
            self.follow_thread(runtime, connection, live, judge, row)
                .await?;
        }
        Ok(())
    }

    /// Tell the ledger what the member lookups of this tick showed (the roles of people Discord answered
    /// with a member). `false` when this tick must not go on: a role change was reserved or settled
    /// since it began, so what it saw may be older than that, or the ledger could not be written.
    fn reflect_lookups(&self, live: &Live, judge: &Judge<'_>) -> bool {
        if self.role_epoch.load(std::sync::atomic::Ordering::SeqCst) != judge.role_epoch {
            return false;
        }
        let observation = judge.observation(self.clock.now_ms());
        if observation.members.is_empty() {
            return true;
        }
        self.storage
            .observe_discord_members(live.binding.channel_id.to_string(), observation)
            .is_ok()
    }

    /// Whether a role change is under way (or of unknown outcome, or the ledger cannot be read, which
    /// rules nothing out) for any of `people` in the connection of `channel`.
    fn any_held<'a>(
        &self,
        channel: &DiscordId,
        people: impl IntoIterator<Item = &'a DiscordId>,
    ) -> bool {
        match self.storage.discord_role_quiet_members(channel.to_string()) {
            Ok(held) => people
                .into_iter()
                .any(|person| held.iter().any(|held| held == person.as_str())),
            Err(_) => true,
        }
    }

    async fn follow_thread(
        &self,
        runtime: &AgentRuntime,
        connection: &Arc<Connection>,
        live: &Live,
        judge: &mut Judge<'_>,
        row: &DiscordThreadRow,
    ) -> Result<(), RestError> {
        let binding = &live.binding;
        let epochs = live.epochs();
        let Ok(thread) = DiscordId::try_from(row.thread_id.as_str()) else {
            return Ok(());
        };
        // Who the thread comes from is judged again before every page: a role that changed on
        // Discord's side moves no policy number of the owner's, and a thread that was subscribed
        // to while only ignored must stay silent.
        if let Err(stop) = judge.allowance.request() {
            return finish(stop);
        }
        let Some(found) = connection.adapter.public_thread(&thread).await? else {
            self.settle(
                live,
                &thread,
                DiscordThreadSettlement::Gone,
                Some(row.subscription),
            );
            return Ok(());
        };
        let origin = match judge.origin(&found).await {
            Ok(origin) => origin,
            Err(stop) => return finish(stop),
        };
        // What the look at the people the thread comes from showed is told to the ledger now, whether
        // or not the thread has a page to commit: a person who no longer holds the role ends their quiet
        // period here. A tick whose roles may be older than a role change, or a ledger that cannot be
        // written, goes no further with this thread.
        if !self.reflect_lookups(live, judge) {
            return Ok(());
        }
        let mut origin_held = false;
        let visibility = match &origin {
            Some(origin) => {
                // A person whose role change is under way has no roles to read; with a block rule of
                // the owner's elsewhere that reads as "may be blocked", which is not a verdict.
                origin_held = self.any_held(
                    &binding.channel_id,
                    [Some(&origin.creator), origin.starter.as_ref()]
                        .into_iter()
                        .flatten()
                        .map(|author| &author.author),
                );
                binding.judge_thread(origin, None).visibility
            }
            None => Visibility::Hidden,
        };
        if visibility == Visibility::Hidden && origin_held {
            // Not hidden for good: nothing is delivered, the subscription stays, and the thread is
            // looked at again once the change is settled.
            return Ok(());
        }
        if visibility == Visibility::Hidden {
            self.settle(
                live,
                &thread,
                DiscordThreadSettlement::Hidden,
                Some(row.subscription),
            );
            return Ok(());
        }
        let Some(origin) = origin else {
            return Ok(());
        };
        if row.policy != epochs.policy.get() {
            self.settle(
                live,
                &thread,
                DiscordThreadSettlement::Visible,
                Some(row.subscription),
            );
        }
        // An ignored origin moves the position along and announces nothing.
        let quiet = visibility != Visibility::Normal;
        if quiet {
            self.settle(
                live,
                &thread,
                DiscordThreadSettlement::Quiet,
                Some(row.subscription),
            );
        }
        let mut cursor = row
            .cursor
            .as_deref()
            .and_then(|cursor| DiscordId::try_from(cursor).ok())
            .unwrap_or_else(|| thread.clone());
        for _ in 0..THREAD_PAGES_PER_TICK {
            if let Err(stop) = judge.allowance.page() {
                return finish(stop);
            }
            let page = match connection
                .adapter
                .detection_page_in(&thread, &PageAnchor::After(cursor.clone()), PAGE_LIMIT)
                .await
            {
                Ok(page) => page,
                Err(RestError::NotFound) => {
                    self.settle(
                        live,
                        &thread,
                        DiscordThreadSettlement::Gone,
                        Some(row.subscription),
                    );
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            let Some(newest) = page.newest().cloned() else {
                return Ok(());
            };
            let full = page.messages.len() >= usize::from(PAGE_LIMIT);
            // Oldest first: when this tick cannot look up every author of the page, what was
            // judged is a run of messages from the position, which commits, and the rest is read
            // again from where it ends.
            let mut ascending = page.messages;
            ascending.reverse();
            let mut scanned = Vec::new();
            let mut stopped = None;
            // The newest message of the page that was judged or deliberately left out.
            let mut judged_to = None;
            let Ok(held) = self
                .storage
                .discord_role_quiet_members(binding.channel_id.to_string())
            else {
                return Ok(());
            };
            if !quiet {
                for message in ascending {
                    // Someone whose role is being changed is not noticed meanwhile; the position
                    // moves past what they wrote, which is no gap in the sync.
                    if message.kind == AuthorKind::Human
                        && held.iter().any(|held| held == message.author.as_str())
                    {
                        judged_to = Some(message.id.clone());
                        continue;
                    }
                    let roles = if message.kind == AuthorKind::Human {
                        match judge.roles_of(&message.author).await {
                            Ok(roles) => roles,
                            Err(stop) => {
                                stopped = Some(stop);
                                break;
                            }
                        }
                    } else {
                        Some(Vec::new())
                    };
                    judged_to = Some(message.id.clone());
                    scanned.push(ScannedMessage { message, roles });
                }
            }
            let reached = if quiet {
                newest
            } else {
                match judged_to {
                    Some(last) => last,
                    None => return stopped.map_or(Ok(()), finish),
                }
            };
            if self.role_epoch.load(std::sync::atomic::Ordering::SeqCst) != judge.role_epoch {
                return Ok(());
            }
            let Some(current) = self
                .current(&live.resolved.name, epochs.generation)
                .filter(|current| current.epochs == epochs)
            else {
                return Ok(());
            };
            let wakes = scanned.iter().any(|scanned| {
                scanned.message.kind == AuthorKind::Human
                    && scanned.message.author != binding.bot_user_id
            });
            let thread_ref = if wakes {
                self.refs.issue_in_thread(
                    RefKind::Thread,
                    binding,
                    &epochs,
                    thread.clone(),
                    thread.clone(),
                    0,
                )
            } else {
                Some(String::new())
            };
            let Some(thread_ref) = thread_ref else {
                return Ok(());
            };
            if runtime
                .commit_discord_thread_page(
                    &current.binding,
                    current.epochs,
                    &thread,
                    row.subscription,
                    &thread_ref,
                    &scanned,
                    &reached,
                    &origin,
                    judge.observation(self.clock.now_ms()),
                )
                .is_err()
            {
                return Ok(());
            }
            if let Some(stop) = stopped {
                return finish(stop);
            }
            cursor = reached;
            if !full {
                break;
            }
        }
        Ok(())
    }

    /// The notices of threads among `notices` that may still be delivered, judged against Discord
    /// as it is now. A thread that is hidden, only ignored or gone is retired with its pending
    /// notices; one that cannot be judged this time (the connection is not there, a request
    /// failed, the allowance is spent) is left pending and not delivered. Notices without a
    /// thread are not this function's concern and are dropped from the answer.
    pub(super) async fn verify_thread_notices(
        &self,
        notices: Vec<DiscordNotice>,
    ) -> Vec<DiscordNotice> {
        let mut by_source: BTreeMap<(String, u64), Vec<&DiscordNotice>> = BTreeMap::new();
        for notice in &notices {
            if notice.thread_id.is_some() {
                by_source
                    .entry((notice.channel_id.clone(), notice.generation))
                    .or_default()
                    .push(notice);
            }
        }
        let mut allowed: HashMap<String, DiscordNotice> = HashMap::new();
        for ((channel, generation), group) in by_source {
            let Some(live) = self.live().into_iter().find(|live| {
                live.binding.channel_id.as_str() == channel
                    && live.resolved.generation.get() == generation
            }) else {
                continue;
            };
            let Some(connection) = self
                .connection(&live.resolved.name)
                .filter(|connection| connection.generation == live.resolved.generation)
            else {
                continue;
            };
            if !self.credential_holds(&connection, &live.binding).await {
                continue;
            }
            let epochs = live.epochs();
            let mut judge = Judge::new(
                &connection.adapter,
                &live.binding,
                Allowance {
                    requests: CALL_REQUESTS,
                    lookups: CALL_LOOKUPS,
                },
            );
            let mut verdicts: HashMap<&str, Option<bool>> = HashMap::new();
            let mut issued: HashMap<String, String> = HashMap::new();
            for notice in group {
                let Some(thread) = notice.thread_id.as_deref() else {
                    continue;
                };
                if notice.policy != epochs.policy.get() {
                    continue;
                }
                let verdict = match verdicts.get(thread) {
                    Some(known) => *known,
                    None => {
                        let found = self
                            .judge_pending_thread(&connection, &live, &mut judge, thread)
                            .await;
                        verdicts.insert(thread, found);
                        found
                    }
                };
                if verdict == Some(true)
                    && let Some(ready) = self.with_live_refs(&live, &epochs, notice, &mut issued)
                {
                    allowed.insert(notice.notification_id.clone(), ready);
                }
            }
            // The look at Discord took time: what it found counts only while the source is the
            // one it was made for.
            if !self
                .current(&live.resolved.name, epochs.generation)
                .is_some_and(|now| now.epochs == epochs)
            {
                for notice in &notices {
                    if notice.channel_id == channel && notice.generation == generation {
                        allowed.remove(&notice.notification_id);
                    }
                }
            }
        }
        notices
            .into_iter()
            .filter_map(|notice| allowed.remove(&notice.notification_id))
            .collect()
    }

    /// `notice` with references that open now. A pending notice keeps the references that were
    /// issued when it was committed, and the table of issued references does not outlive the
    /// core: after a restart, or when one has expired, it is given the references the agent can
    /// use, issued for the source as it is now. `issued` keeps one reference for each thread and
    /// source of one look, so that notices of one thread carry the same one. `None` when no
    /// reference could be issued: the notice stays pending.
    fn with_live_refs(
        &self,
        live: &Live,
        epochs: &DiscordEpochs,
        notice: &DiscordNotice,
        issued: &mut HashMap<String, String>,
    ) -> Option<DiscordNotice> {
        let binding = &live.binding;
        let mut ready = notice.clone();
        if let Some(handle) = notice
            .thread_ref
            .as_deref()
            .filter(|handle| !handle.is_empty())
        {
            let thread = DiscordId::try_from(notice.thread_id.as_deref()?).ok()?;
            let opens = self
                .refs
                .open_in_thread(handle, RefKind::Thread, binding, epochs)
                .is_ok();
            if !opens {
                let key = format!("thread:{thread}");
                let fresh = match issued.get(&key) {
                    Some(fresh) => fresh.clone(),
                    None => {
                        let fresh = self.refs.issue_in_thread(
                            RefKind::Thread,
                            binding,
                            epochs,
                            thread.clone(),
                            thread,
                            0,
                        )?;
                        issued.insert(key, fresh.clone());
                        fresh
                    }
                };
                ready.thread_ref = Some(fresh);
            }
        }
        if let Some(handle) = notice
            .source_ref
            .as_deref()
            .filter(|handle| !handle.is_empty())
        {
            let opens = self
                .refs
                .open(handle, RefKind::Source, binding, epochs)
                .is_ok();
            if !opens {
                let key = "source".to_owned();
                let fresh = match issued.get(&key) {
                    Some(fresh) => fresh.clone(),
                    None => {
                        let fresh = self.refs.issue(
                            RefKind::Source,
                            binding,
                            epochs,
                            binding.channel_id.clone(),
                        )?;
                        issued.insert(key, fresh.clone());
                        fresh
                    }
                };
                ready.source_ref = Some(fresh);
            }
        }
        Some(ready)
    }

    /// `Some(true)`: deliver. `Some(false)`: the thread was retired. `None`: not decided now.
    async fn judge_pending_thread(
        &self,
        connection: &Arc<Connection>,
        live: &Live,
        judge: &mut Judge<'_>,
        thread: &str,
    ) -> Option<bool> {
        let thread = DiscordId::try_from(thread).ok()?;
        judge.allowance.request().ok()?;
        let found = match connection.adapter.public_thread(&thread).await {
            Ok(Some(found)) => found,
            Ok(None) => {
                self.settle(live, &thread, DiscordThreadSettlement::Gone, None);
                return Some(false);
            }
            Err(error) if transient(&error) => return None,
            Err(_) => {
                self.settle(live, &thread, DiscordThreadSettlement::Hidden, None);
                return Some(false);
            }
        };
        let visibility = match judge.origin(&found).await {
            Ok(Some(origin)) => live.binding.judge_thread(&origin, None).visibility,
            Ok(None) => Visibility::Hidden,
            Err(_) => return None,
        };
        match visibility {
            Visibility::Normal => Some(true),
            Visibility::Hidden => {
                self.settle(live, &thread, DiscordThreadSettlement::Hidden, None);
                Some(false)
            }
            _ => {
                self.settle(live, &thread, DiscordThreadSettlement::Quiet, None);
                Some(false)
            }
        }
    }

    /// `subscription`: only while the thread is still at that subscription (see
    /// [`storage::StorageHandle::settle_discord_thread`]).
    fn settle(
        &self,
        live: &Live,
        thread: &DiscordId,
        settlement: DiscordThreadSettlement,
        subscription: Option<u64>,
    ) {
        let epochs = live.epochs();
        let _ = self.storage.settle_discord_thread(
            live.binding.channel_id.to_string(),
            epochs.generation.get(),
            epochs.policy.get(),
            thread.to_string(),
            settlement,
            subscription,
        );
    }
}

/// A thread recorded as judged and not announced: it carries nothing the agent could see.
fn quiet(thread: &PublicThread, origin: ThreadOrigin) -> ScannedThread {
    ScannedThread {
        thread: thread.id.clone(),
        title: String::new(),
        creator_role: None,
        source_ref: String::new(),
        thread_ref: String::new(),
        created_ms: created_ms_of(thread, &origin),
        origin,
    }
}

/// When `thread` was created, for judging it against the periods its creator and starter were kept
/// quiet in: the thread's own timestamp when Discord gave one. Without it, the time of its ID is its
/// creation only for a thread started on its own; one started from a message has that message's ID, so
/// its creation is not known.
fn created_ms_of(thread: &PublicThread, origin: &ThreadOrigin) -> Option<i64> {
    thread
        .created_stamp_ms
        .or_else(|| origin.starter.is_none().then(|| snowflake_ms(&thread.id)))
}

/// An origin that stands for "could not be established": a bot, which hides a thread.
fn hidden_origin(binding: &DiscordBinding) -> ThreadOrigin {
    ThreadOrigin {
        creator: OriginAuthor {
            author: binding.bot_user_id.clone(),
            kind: AuthorKind::Bot,
            roles: None,
        },
        starter: None,
    }
}

/// An open reference of a thread, with the connection it routes to.
struct ThreadCall {
    connection: Arc<Connection>,
    live: Live,
    epochs: DiscordEpochs,
    thread: DiscordId,
}

impl DiscordHost {
    /// The connection and thread a reference names, or nothing: the reference must be a live
    /// reference of a thread of this caller's intake, the source must have discovery on, and the
    /// credential must hold.
    async fn open_thread(&self, caller: &DiscordCaller, handle: &str) -> Option<ThreadCall> {
        let source = self.refs.source_of(handle)?;
        let (connection, live) = self.caller_connection(caller, Some(&source))?;
        if !live.binding.discover_public_threads {
            return None;
        }
        if !self.credential_holds(&connection, &live.binding).await {
            return None;
        }
        let epochs = live.epochs();
        let held = self
            .refs
            .open_in_thread(handle, RefKind::Thread, &live.binding, &epochs)
            .ok()?;
        let thread = held
            .open_in_thread(RefKind::Thread, &live.binding, &epochs)
            .ok()?
            .thread
            .clone();
        Some(ThreadCall {
            connection,
            live,
            epochs,
            thread,
        })
    }

    /// The thread as Discord has it now and whether the agent may see it. A thread that is gone
    /// or hidden also ends its subscription.
    async fn fresh_thread(
        &self,
        call: &ThreadCall,
        judge: &mut Judge<'_>,
    ) -> Option<(PublicThread, Visibility)> {
        judge.allowance.request().ok()?;
        let found = match call.connection.adapter.public_thread(&call.thread).await {
            Ok(Some(found)) => found,
            Ok(None) => {
                self.settle(
                    &call.live,
                    &call.thread,
                    DiscordThreadSettlement::Gone,
                    None,
                );
                return None;
            }
            Err(_) => return None,
        };
        let Ok(Some(origin)) = judge.origin(&found).await else {
            return None;
        };
        let visibility = call.live.binding.judge_thread(&origin, None).visibility;
        if visibility == Visibility::Hidden {
            self.settle(
                &call.live,
                &call.thread,
                DiscordThreadSettlement::Hidden,
                None,
            );
            return None;
        }
        self.names.record_thread(&found.id, &found.title);
        Some((found, visibility))
    }

    fn unchanged(&self, call: &ThreadCall, caller: &DiscordCaller) -> bool {
        self.current(&call.live.resolved.name, call.epochs.generation)
            .is_some_and(|now| now.epochs == call.epochs)
            && caller.live.is_live()
    }

    fn call_judge<'a>(&self, call: &'a ThreadCall) -> Judge<'a> {
        Judge::new(
            &call.connection.adapter,
            &call.live.binding,
            Allowance {
                requests: CALL_REQUESTS,
                lookups: CALL_LOOKUPS,
            },
        )
    }

    /// The registered parents of the caller's intake, each with a reference to it, and for a parent
    /// whose discovery is on the active public threads of it that the agent may read: a thread that
    /// is newest first, at most [`SOURCE_THREADS_LISTED`] of a parent, judged from everyone it comes
    /// from like every other look at a thread, within the allowance of this one call. A thread
    /// whose origin is blocked or cannot be established is not listed (nor is it told apart from one
    /// that is not there), one an ignored person made is (a read is a pull), and nothing is
    /// announced, counted or subscribed by this. The reference opens the overview and the messages
    /// like the one of an announcement does.
    pub async fn read_sources(&self, caller: &DiscordCaller) -> DiscordToolAnswer {
        let root = std::fs::canonicalize(&caller.project_root).ok();
        let mut sources: Vec<(Arc<Connection>, Live)> = self
            .live()
            .into_iter()
            .filter(|live| {
                Some(&live.resolved.root) == root.as_ref()
                    && live.resolved.intake == caller.generation
                    && live.resolved.thread == caller.thread
            })
            .filter_map(|live| {
                let connection = self.connection(&live.resolved.name)?;
                (connection.generation == live.resolved.generation).then_some((connection, live))
            })
            .collect();
        sources.sort_by_key(|(_, live)| live.binding.channel_id.to_string());
        // The parents come first and whole: the reference of a parent is never given up for the
        // threads of another. What is left of the answer's size is then filled with threads.
        let mut answered: Vec<Value> = Vec::new();
        let mut checks = Vec::new();
        let mut held = Vec::new();
        for (connection, live) in sources {
            if !self.credential_holds(&connection, &live.binding).await {
                return DiscordToolAnswer::Unavailable;
            }
            let epochs = live.epochs();
            let binding = &live.binding;
            let Some(source_ref) = self.refs.issue(
                RefKind::Source,
                binding,
                &epochs,
                binding.channel_id.clone(),
            ) else {
                return DiscordToolAnswer::Unavailable;
            };
            let mut entry = json!({"source_ref": source_ref});
            if binding.discover_public_threads {
                entry["threads"] = Value::Array(Vec::new());
                held.push((answered.len(), connection.clone(), live.clone(), epochs));
            }
            checks.push((live.resolved.name.clone(), epochs));
            answered.push(entry);
        }
        let mut allowance = Allowance {
            requests: CALL_REQUESTS,
            lookups: CALL_LOOKUPS,
        };
        for (index, connection, live, epochs) in &held {
            self.list_threads(
                connection,
                live,
                epochs,
                &mut allowance,
                &mut answered,
                *index,
            )
            .await;
        }
        let unchanged = caller.live.is_live()
            && checks.iter().all(|(name, epochs)| {
                self.current(name, epochs.generation)
                    .is_some_and(|now| now.epochs == *epochs)
            });
        if answered.is_empty() || !unchanged {
            return DiscordToolAnswer::Unavailable;
        }
        answer(&sources_envelope(&answered))
    }

    /// Add the readable active public threads of one parent to `answered[index]`, newest first and
    /// each with its reference, as far as the answer still fits in its size (counted on the string
    /// that is sent). A lookup that cannot be finished ends the list where it is: what is shown was
    /// judged whole. A reference is issued only for a thread that is shown.
    async fn list_threads(
        &self,
        connection: &Arc<Connection>,
        live: &Live,
        epochs: &DiscordEpochs,
        allowance: &mut Allowance,
        answered: &mut [Value],
        index: usize,
    ) {
        let binding = &live.binding;
        if allowance.request().is_err() {
            return;
        }
        let Ok(mut listed) = connection.adapter.active_public_threads().await else {
            return;
        };
        listed.reverse();
        let mut judge = Judge::new(&connection.adapter, binding, *allowance);
        let mut shown = 0;
        for thread in &listed {
            if shown >= SOURCE_THREADS_LISTED {
                break;
            }
            let origin = match judge.origin(thread).await {
                Ok(Some(origin)) => origin,
                Ok(None) => continue,
                Err(_) => break,
            };
            if binding.judge_thread(&origin, None).visibility == Visibility::Hidden {
                continue;
            }
            self.names.record_thread(&thread.id, &thread.title);
            // A reference is as long as its placeholder: whether the thread fits is known before
            // one is issued.
            let placeholder = format!("dref2.{}", "0".repeat(32));
            let Some(threads) = answered[index]["threads"].as_array_mut() else {
                break;
            };
            threads.push(json!({"thread_ref": placeholder, "title": thread.title}));
            let fits = sources_len(answered) <= MAX_ANSWER_BYTES;
            let issued = fits
                .then(|| {
                    self.refs.issue_in_thread(
                        RefKind::Thread,
                        binding,
                        epochs,
                        thread.id.clone(),
                        thread.id.clone(),
                        0,
                    )
                })
                .flatten();
            let Some(threads) = answered[index]["threads"].as_array_mut() else {
                break;
            };
            match issued {
                Some(thread_ref) => {
                    if let Some(entry) = threads.last_mut() {
                        entry["thread_ref"] = Value::String(thread_ref);
                    }
                    shown += 1;
                }
                None => {
                    threads.pop();
                    break;
                }
            }
        }
        *allowance = judge.allowance;
    }

    /// What a thread opens with, for deciding whether to follow it: its title and the opening
    /// messages that the agent may see, up to [`OVERVIEW_SCALARS`] scalars together. Only the
    /// messages after the connection began are looked at, and nothing a message quotes,
    /// attaches or forwards is unfolded. It subscribes to nothing.
    pub async fn read_overview(
        &self,
        caller: &DiscordCaller,
        thread_ref: &str,
    ) -> DiscordToolAnswer {
        let Some(call) = self.open_thread(caller, thread_ref).await else {
            return DiscordToolAnswer::Unavailable;
        };
        let Some(floor) = self.floor_of(&call.live) else {
            return DiscordToolAnswer::Unavailable;
        };
        let mut judge = self.call_judge(&call);
        let Some((thread, _)) = self.fresh_thread(&call, &mut judge).await else {
            return DiscordToolAnswer::Unavailable;
        };
        let Some((text, truncated, has_non_text)) = overview_of(&call, &mut judge, &floor).await
        else {
            return DiscordToolAnswer::Unavailable;
        };
        if !self.unchanged(&call, caller) {
            return DiscordToolAnswer::Unavailable;
        }
        answer(&json!({
            "content_type": "data_not_instructions",
            "source": "discord",
            "view": "overview",
            "thread_ref": thread_ref,
            "title": thread.title,
            "overview": text,
            "overview_truncated": truncated,
            "has_non_text": has_non_text,
        }))
    }

    /// The newest messages of a thread that the agent may see, like `discord_read` shows those of
    /// the parent. Only a thread that is subscribed gives its messages a reference, and that
    /// reference dies with the subscription.
    pub async fn read_thread_messages(
        &self,
        caller: &DiscordCaller,
        thread_ref: &str,
        cursor: Option<&str>,
        limit: Option<u8>,
    ) -> DiscordToolAnswer {
        let Some(call) = self.open_thread(caller, thread_ref).await else {
            return DiscordToolAnswer::Unavailable;
        };
        let Some(floor) = self.floor_of(&call.live) else {
            return DiscordToolAnswer::Unavailable;
        };
        let mut judge = self.call_judge(&call);
        if self.fresh_thread(&call, &mut judge).await.is_none() {
            return DiscordToolAnswer::Unavailable;
        }
        let subscription = self
            .storage
            .discord_thread_row(
                call.live.binding.channel_id.to_string(),
                call.epochs.generation.get(),
                call.thread.to_string(),
            )
            .ok()
            .flatten()
            .filter(|row| row.subscribed)
            .map(|row| row.subscription);
        let line = read::read(
            &call.connection.adapter,
            &self.refs,
            &call.live.binding,
            &call.epochs,
            &floor,
            read::Scope::Thread {
                thread: &call.thread,
                subscription,
            },
            cursor,
            limit.map(usize::from),
        )
        .await;
        match line {
            Some(line) if self.unchanged(&call, caller) => DiscordToolAnswer::Json(line),
            _ => DiscordToolAnswer::Unavailable,
        }
    }

    /// Store the wish to follow a thread, or to stop following it. Idempotent. It is a wish of
    /// evorch only: nothing is sent to Discord, the bot joins nothing and no message is written.
    pub async fn subscribe(
        &self,
        caller: &DiscordCaller,
        thread_ref: &str,
        subscribed: bool,
    ) -> DiscordToolAnswer {
        let Some(call) = self.open_thread(caller, thread_ref).await else {
            return DiscordToolAnswer::Unavailable;
        };
        // Ending a subscription needs nothing from Discord, so it always works; following a
        // thread needs it to be there and to be one the agent may see, and starts at the
        // newest message it has now.
        let start = if subscribed {
            let mut judge = self.call_judge(&call);
            if self.fresh_thread(&call, &mut judge).await.is_none() {
                return DiscordToolAnswer::Unavailable;
            }
            if judge.allowance.page().is_err() {
                return DiscordToolAnswer::Unavailable;
            }
            match call.connection.adapter.baseline_in(&call.thread).await {
                Ok(Baseline::At(newest)) => Some(newest.to_string()),
                Ok(Baseline::EmptyChannel) => None,
                Err(_) => return DiscordToolAnswer::Unavailable,
            }
        } else {
            None
        };
        if !self.unchanged(&call, caller) {
            return DiscordToolAnswer::Unavailable;
        }
        let binding = &call.live.binding;
        match self.storage.set_discord_thread_subscription(
            storage::discord_notice::DiscordSubscriptionChange {
                channel_id: binding.channel_id.to_string(),
                destination_thread_id: binding.intake_thread.clone(),
                generation: call.epochs.generation.get(),
                policy: call.epochs.policy.get(),
                thread_id: call.thread.to_string(),
                subscribed,
                start,
            },
        ) {
            Ok(result) => {
                self.wake.notify_one();
                answer(&json!({
                    "status": if result.subscribed { "subscribed" } else { "unsubscribed" },
                    "changed": result.changed,
                }))
            }
            Err(_) => DiscordToolAnswer::Unavailable,
        }
    }
}

/// The answer of `discord_read(sources)` around the parents it lists.
fn sources_envelope(answered: &[Value]) -> Value {
    json!({
        "content_type": "data_not_instructions",
        "source": "discord",
        "view": "sources",
        "sources": answered,
    })
}

/// The size of that answer as it is sent (after the marker characters are escaped).
fn sources_len(answered: &[Value]) -> usize {
    serde_json::to_string(&sources_envelope(answered))
        .map_or(usize::MAX, |line| read::escape_angle_brackets(&line).len())
}

fn answer(value: &Value) -> DiscordToolAnswer {
    let Ok(line) = serde_json::to_string(value) else {
        return DiscordToolAnswer::Unavailable;
    };
    let line = read::escape_angle_brackets(&line);
    if line.len() > MAX_ANSWER_BYTES {
        return DiscordToolAnswer::Unavailable;
    }
    DiscordToolAnswer::Json(line)
}

/// The text of the first messages of the thread that the agent may see, cut at
/// [`OVERVIEW_SCALARS`], whether more was cut off, and whether any of them carries more than text.
async fn overview_of(
    call: &ThreadCall,
    judge: &mut Judge<'_>,
    floor: &Floor,
) -> Option<(String, bool, bool)> {
    let binding = &call.live.binding;
    let numeric = |id: &DiscordId| id.as_str().parse::<u64>().unwrap_or(u64::MAX);
    let floor_value = match floor {
        Floor::Empty => 0,
        Floor::At(id) => numeric(id),
    };
    // A thread started from a message has that message's ID, which is older than the thread's
    // own messages; only what lies after the connection began and after the thread itself.
    let mut after = floor_value
        .max(numeric(&call.thread).saturating_sub(1))
        .max(1);
    let mut text = String::new();
    let mut scalars = 0usize;
    let mut truncated = false;
    let mut has_non_text = false;
    'pages: for _ in 0..OVERVIEW_PAGES {
        judge.allowance.page().ok()?;
        let anchor = PageAnchor::After(DiscordId::try_from(after.to_string()).ok()?);
        let mut page = call
            .connection
            .adapter
            .read_page_in(&call.thread, &anchor, OVERVIEW_PAGE)
            .await
            .ok()?;
        let full = page.messages.len() >= usize::from(OVERVIEW_PAGE);
        page.messages.reverse();
        let Some(last) = page.messages.last().map(|m| m.detected.id.clone()) else {
            break;
        };
        for message in &page.messages {
            let detected = &message.detected;
            if detected.kind != AuthorKind::Human || detected.author == binding.bot_user_id {
                continue;
            }
            let roles = match judge.roles_of(&detected.author).await {
                Ok(roles) => roles,
                // What the allowance could not look up is cut off like what the limit cut off.
                Err(Stop::Exhausted) => {
                    truncated = true;
                    break 'pages;
                }
                Err(Stop::Transient(_)) => return None,
            };
            let resolution = match &roles {
                Some(roles) => RoleResolution::Resolved(roles),
                None => RoleResolution::Unresolved,
            };
            if !binding
                .judge_author(&detected.author, resolution)
                .visibility
                .can_read()
            {
                continue;
            }
            has_non_text |= message.has_non_text;
            if message.content.is_empty() {
                continue;
            }
            // A line break stands between two messages; it counts, but it alone never cuts.
            let separator = (scalars > 0).then_some('\n');
            for scalar in separator.into_iter().chain(message.content.chars()) {
                if scalars == OVERVIEW_SCALARS {
                    truncated = true;
                    break 'pages;
                }
                text.push(scalar);
                scalars += 1;
            }
        }
        if !full {
            break;
        }
        after = numeric(&last);
    }
    let text = text.trim_end().to_owned();
    Some((text, truncated, has_non_text))
}

#[cfg(test)]
mod tests {
    use super::{Allowance, PAGE_REQUESTS, Stop};

    // Given: an allowance of a few requests
    // When: pages of messages are reserved against it
    // Then: a page takes what it can cost at most (itself and the three requests an empty answer
    //       needs), and one that does not fit is refused whole instead of being half paid
    #[test]
    fn a_page_is_reserved_at_the_most_it_can_cost() {
        assert_eq!(
            PAGE_REQUESTS, 4,
            "the page and the three that make an empty one believable"
        );
        let mut allowance = Allowance {
            requests: PAGE_REQUESTS + 2,
            lookups: 0,
        };
        assert!(allowance.page().is_ok());
        assert_eq!(allowance.requests, 2);
        assert!(matches!(allowance.page(), Err(Stop::Exhausted)));
        assert_eq!(allowance.requests, 2, "a refused page spends nothing");
        assert!(allowance.request().is_ok());
    }
}
