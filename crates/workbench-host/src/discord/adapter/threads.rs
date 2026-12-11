//! What the adapter knows of the public threads of its parent channel, and of the guild roles
//! that name and rank the people who started them (ADR 0049 §2, §3).
//!
//! Every answer is cut down to the registered parent and to public threads before anything is
//! kept: a thread of another channel, a private thread or a forum post leaves no name and no
//! count behind. Titles and role names leave this module only as [`DiscordAdapter::safe_label`]
//! text.

use std::collections::HashMap;

use config::{DiscordId, GuildRoleOrder};
use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;

use super::{DiscordAdapter, SMALL_BYTES, id, parse};
use crate::discord::rest::RestError;

/// A public thread's type in Discord's channel types.
const CHANNEL_TYPE_PUBLIC_THREAD: u64 = 11;
/// Most roles a guild lists.
const MAX_ROLES: usize = 250;
/// What the list of a guild's roles may weigh.
const ROLES_BYTES: usize = 1024 * 1024;
/// What the list of a guild's active threads may weigh.
const THREADS_BYTES: usize = 4 * 1024 * 1024;
/// Longest label (a thread title, a role name) that is kept, in Unicode scalars.
pub const LABEL_SCALARS: usize = 100;

/// How much of a message the owner's card shows of the message it replies to.
pub const EXCERPT_SCALARS: usize = 60;
/// Discord's epoch (2015-01-01) in Unix milliseconds, for the time inside a snowflake.
const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

/// The roles of a guild: their order as Discord ranks them, and the names to show.
#[derive(Debug, Clone)]
pub struct GuildRoles {
    pub order: GuildRoleOrder,
    names: HashMap<DiscordId, String>,
}

impl GuildRoles {
    /// The role's name as it may be shown. `@everyone` is the role whose ID is the guild's.
    pub fn name_of(&self, role: &DiscordId) -> Option<&str> {
        self.names.get(role).map(String::as_str)
    }
}

/// A public thread of the registered parent channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicThread {
    pub id: DiscordId,
    /// Safe to show: credentials masked, control characters gone, cut to [`LABEL_SCALARS`].
    pub title: String,
    /// Who started it. Discord leaves it out of threads it no longer knows the owner of.
    pub creator: Option<DiscordId>,
    pub archived: bool,
    /// When it was created, in Unix milliseconds: the thread's own timestamp when Discord gives
    /// one, else the time inside its ID.
    pub created_ms: i64,
    /// The thread's own creation time (Unix milliseconds) when Discord gave one that could be read; `None`
    /// when `created_ms` is the time of the thread's ID. For a thread started from a message that ID is the
    /// message's, not the thread's creation: it must not be taken for it.
    pub created_stamp_ms: Option<i64>,
}

/// A guild member as far as judging them goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberFacts {
    pub roles: Vec<DiscordId>,
    pub bot: bool,
}

/// The time inside a snowflake, in Unix milliseconds.
pub fn snowflake_ms(snowflake: &DiscordId) -> i64 {
    let value: u64 = snowflake.as_str().parse().unwrap_or(0);
    i64::try_from(value >> 22)
        .unwrap_or(i64::MAX)
        .saturating_add(DISCORD_EPOCH_MS)
}

#[derive(Deserialize)]
struct RawThreadMetadata {
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    create_timestamp: Option<String>,
}

#[derive(Deserialize)]
struct RawThread {
    id: String,
    name: String,
    #[serde(default)]
    owner_id: Option<String>,
    thread_metadata: RawThreadMetadata,
}

#[derive(Deserialize)]
struct RawThreads {
    threads: Vec<Value>,
}

/// What a thread says about how it began.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StarterMark {
    /// Discord keeps no thread-starter message in it: it was made on its own.
    Standalone,
    /// It holds the thread-starter message, so it was started from a message of the parent (which
    /// may be gone by now).
    FromMessage,
    /// Discord answered with something that says neither.
    Unknown,
}

#[derive(Deserialize)]
struct RawMessageType {
    #[serde(rename = "type")]
    kind: u64,
}

#[derive(Deserialize)]
struct RawGuildRole {
    id: String,
    name: String,
    position: u64,
}

#[derive(Deserialize)]
struct RawMember {
    roles: Vec<String>,
    #[serde(default)]
    user: Option<RawMemberUser>,
}

#[derive(Deserialize)]
struct RawMemberUser {
    id: String,
    #[serde(default)]
    bot: bool,
}

/// Characters that draw nothing but reorder or hide the text around them.
fn invisible(scalar: char) -> bool {
    matches!(
        scalar,
        '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

impl DiscordAdapter {
    /// `text` as a label that may be shown to the agent: credentials masked, control characters
    /// and line breaks gone, runs of blanks folded, cut to [`LABEL_SCALARS`] scalars. `<` and
    /// `>` are escaped where the label is written out, not here.
    pub fn safe_label(&self, text: &str) -> String {
        // Invisible characters go first: a credential split by one is whole once it is gone, and is
        // masked then.
        let visible: String = text.chars().filter(|scalar| !invisible(*scalar)).collect();
        let masked = self.redactor.redact(&visible).text;
        let mut label = String::new();
        let mut blank = true;
        for scalar in masked.chars() {
            if scalar.is_control() || scalar.is_whitespace() {
                if !blank {
                    label.push(' ');
                }
                blank = true;
            } else {
                label.push(scalar);
                blank = false;
            }
        }
        label.trim_end().chars().take(LABEL_SCALARS).collect()
    }

    /// The start of a message as a line for the owner's own screen: [`Self::safe_label`] cut to
    /// [`EXCERPT_SCALARS`], with a mark when it was cut. `None` when nothing is left.
    pub fn excerpt(&self, text: &str) -> Option<String> {
        let label = self.safe_label(text);
        let label = label.trim();
        if label.is_empty() {
            return None;
        }
        let mut shown: String = label.chars().take(EXCERPT_SCALARS).collect();
        if label.chars().count() > EXCERPT_SCALARS {
            shown.push('…');
        }
        Some(shown)
    }

    fn public_thread_of(&self, raw: RawThread) -> Result<PublicThread, RestError> {
        let thread = id(&raw.id)?;
        let created = raw
            .thread_metadata
            .create_timestamp
            .as_deref()
            .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
            .map(|time| time.timestamp_millis());
        Ok(PublicThread {
            created_ms: created.unwrap_or_else(|| snowflake_ms(&thread)),
            created_stamp_ms: created,
            id: thread,
            title: self.safe_label(&raw.name),
            creator: raw.owner_id.as_deref().map(id).transpose()?,
            archived: raw.thread_metadata.archived,
        })
    }

    /// Whether `value` (one channel object of Discord's answer) is a public thread of this
    /// adapter's parent channel and guild.
    fn in_scope(&self, value: &Value) -> bool {
        let text = |key: &str| value.get(key).and_then(Value::as_str);
        value.get("type").and_then(Value::as_u64) == Some(CHANNEL_TYPE_PUBLIC_THREAD)
            && text("parent_id") == Some(self.channel.as_str())
            && text("guild_id").is_none_or(|guild| guild == self.guild.as_str())
    }

    /// The guild's roles with their positions and names.
    ///
    /// # Errors
    /// [`RestError`] of the request, or [`RestError::Malformed`] for a list that cannot be
    /// trusted (a role twice, too many roles).
    pub async fn guild_roles(&self) -> Result<GuildRoles, RestError> {
        let call = self.call(
            "GET /guilds/{guild}/roles".into(),
            Method::GET,
            format!("/guilds/{}/roles", self.guild),
            ROLES_BYTES,
        );
        let raws: Vec<RawGuildRole> = parse(&self.rest.execute(call).await?)?;
        if raws.len() > MAX_ROLES {
            return Err(RestError::Malformed);
        }
        let mut listed = Vec::with_capacity(raws.len());
        let mut names = HashMap::new();
        for raw in raws {
            let role = id(&raw.id)?;
            names.insert(role.clone(), self.safe_label(&raw.name));
            listed.push((role, raw.position));
        }
        let order = GuildRoleOrder::new(self.guild.clone(), listed).ok_or(RestError::Malformed)?;
        Ok(GuildRoles { order, names })
    }

    /// The active public threads of the registered parent channel. The guild's whole answer is
    /// cut down at once: what is not a public thread of this parent is not kept, named or
    /// counted.
    ///
    /// # Errors
    /// [`RestError`] of the request or [`RestError::Malformed`].
    pub async fn active_public_threads(&self) -> Result<Vec<PublicThread>, RestError> {
        let call = self.call(
            "GET /guilds/{guild}/threads/active".into(),
            Method::GET,
            format!("/guilds/{}/threads/active", self.guild),
            THREADS_BYTES,
        );
        let answer: RawThreads = parse(&self.rest.execute(call).await?)?;
        let mut threads = Vec::new();
        for value in answer.threads {
            if !self.in_scope(&value) {
                continue;
            }
            let raw: RawThread = serde_json::from_value(value).map_err(|_| RestError::Malformed)?;
            threads.push(self.public_thread_of(raw)?);
        }
        threads.sort_by_key(|thread| thread.created_ms);
        threads.dedup_by(|a, b| a.id == b.id);
        Ok(threads)
    }

    /// One thread by ID, or `None` when it is gone or is not a public thread of the registered
    /// parent channel: both look the same.
    ///
    /// # Errors
    /// [`RestError`] other than `404`, or [`RestError::Malformed`].
    pub async fn public_thread(
        &self,
        thread: &DiscordId,
    ) -> Result<Option<PublicThread>, RestError> {
        let call = self.call(
            "GET /channels/{channel}".into(),
            Method::GET,
            format!("/channels/{thread}"),
            SMALL_BYTES,
        );
        let bytes = match self.rest.execute(call).await {
            Ok(bytes) => bytes,
            Err(RestError::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        let value: Value = parse(&bytes)?;
        if value.get("id").and_then(Value::as_str) != Some(thread.as_str())
            || !self.in_scope(&value)
        {
            return Ok(None);
        }
        let raw: RawThread = serde_json::from_value(value).map_err(|_| RestError::Malformed)?;
        self.public_thread_of(raw).map(Some)
    }

    /// Whether `thread` was started from a message. Discord gives such a thread, and only such a
    /// thread, a thread-starter message (type 21) with the thread's own ID, also when the message it
    /// stands for was deleted; a thread made on its own has none. A thread whose starter cannot be
    /// found in the parent is public only if this says it was made on its own.
    ///
    /// # Errors
    /// [`RestError`] other than `404`, or [`RestError::Malformed`].
    pub async fn starter_mark(&self, thread: &DiscordId) -> Result<StarterMark, RestError> {
        const THREAD_STARTER_MESSAGE: u64 = 21;
        let Some(bytes) = self.message_bytes(thread, thread).await? else {
            return Ok(StarterMark::Standalone);
        };
        let found: RawMessageType = parse(&bytes)?;
        Ok(if found.kind == THREAD_STARTER_MESSAGE {
            StarterMark::FromMessage
        } else {
            StarterMark::Unknown
        })
    }

    /// A member's roles and whether the account is a bot. `None` when Discord does not know the
    /// user as a member.
    ///
    /// # Errors
    /// As [`DiscordAdapter::member_roles`].
    pub async fn member_facts(&self, user: &DiscordId) -> Result<Option<MemberFacts>, RestError> {
        if self.role_holds(user) {
            return Ok(None);
        }
        self.member_facts_unheld(user).await
    }

    /// [`Self::member_facts`] without the hold: the look that confirms a role change must see the
    /// member as Discord shows them.
    pub(super) async fn member_facts_unheld(
        &self,
        user: &DiscordId,
    ) -> Result<Option<MemberFacts>, RestError> {
        let call = self.call(
            "GET /guilds/{guild}/members/{id}".into(),
            Method::GET,
            format!("/guilds/{}/members/{user}", self.guild),
            SMALL_BYTES,
        );
        let bytes = match self.rest.execute(call).await {
            Ok(bytes) => bytes,
            Err(RestError::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        let member: RawMember = parse(&bytes)?;
        if member.roles.len() > super::MAX_ROLES_PER_MEMBER {
            return Err(RestError::Malformed);
        }
        let bot = match &member.user {
            Some(answered) => {
                if &id(&answered.id)? != user {
                    return Err(RestError::Malformed);
                }
                answered.bot
            }
            None => false,
        };
        Ok(Some(MemberFacts {
            roles: member
                .roles
                .iter()
                .map(|role| id(role))
                .collect::<Result<_, _>>()?,
            bot,
        }))
    }
}
