//! The core-side Discord adapter (ADR 0047 §2, §3; D-03, D-04, D-06, D-10, D-12).
//!
//! It turns Discord's REST answers into the types of `config`'s Discord contract and
//! turns a [`ConfirmedReply`] into one POST. It decides nothing about policy: who may
//! be notified, read or answered stays with the binding's trust judgement, the budget and
//! the approval stay with the reply ledger, and the polling loop stays with the delivery
//! stage. What it does guarantee:
//!
//! - **One destination.** Every request is built from the binding's guild, channel and
//!   bot IDs, never from text an agent wrote; a response about another channel is
//!   malformed.
//! - **No body in detection.** [`DetectedMessage`] has no field for text, and the
//!   detection parser has none either, so a body Discord sends with a page is dropped
//!   while the response is read. Only [`DiscordAdapter::read_page`] and
//!   [`DiscordAdapter::fetch_message`] keep text.
//! - **One fixed POST.** Only `ConfirmedReply::payload()` is ever sent, after a check
//!   that it still has exactly the fixed shape, still belongs to the connection and
//!   policy it was decided under, and contains no known credential.
//! - **No guessing about a POST.** [`PostOutcome`] says `Sent`, `NotDelivered` (Discord
//!   did not create a message) or `OutcomeUnknown` (it may have). Nothing retries.

use config::{
    AuthorKind, ConfirmedReply, DetectedMessage, DiscordBinding, DiscordEpochs, DiscordId,
    MessageMentions, RoleResolution,
};
use reqwest::Method;
use secret_guard::SecretRedactor;
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::Value;

use super::credential::BotToken;
use super::rest::{Call, DiscordRest, RestError};

/// Discord's page size limit for channel history.
pub const PAGE_LIMIT: u8 = 100;
mod roles;
pub use roles::{RoleCheck, RoleWriteOutcome};
mod threads;
pub use threads::{
    GuildRoles, LABEL_SCALARS, MemberFacts, PublicThread, StarterMark, snowflake_ms,
};

/// A page of 100 messages with embeds can be large; more than this is not read.
const PAGE_BYTES: usize = 4 * 1024 * 1024;
const SMALL_BYTES: usize = 256 * 1024;
const POST_ANSWER_BYTES: usize = 64 * 1024;
/// A message's text is at most 4,000 characters (2,000 without Nitro).
const MAX_CONTENT_SCALARS: usize = 4_000;
const MAX_ROLES_PER_MEMBER: usize = 250;
const MAX_TIMESTAMP_LEN: usize = 40;
/// `GATEWAY_MESSAGE_CONTENT` and `GATEWAY_MESSAGE_CONTENT_LIMITED` of the application flags.
const MESSAGE_CONTENT_FLAGS: u64 = (1 << 18) | (1 << 19);
const PERMISSION_ADMINISTRATOR: u64 = 1 << 3;
const PERMISSION_VIEW_CHANNEL: u64 = 1 << 10;
const PERMISSION_READ_MESSAGE_HISTORY: u64 = 1 << 16;
const PERMISSION_MANAGE_MESSAGES: u64 = 1 << 13;
const PERMISSION_SEND_MESSAGES_IN_THREADS: u64 = 1 << 38;
const OVERWRITE_ROLE: u64 = 0;
const OVERWRITE_MEMBER: u64 = 1;
const CHANNEL_TYPE_GUILD_TEXT: u64 = 0;
const MESSAGE_TYPE_DEFAULT: u64 = 0;
const MESSAGE_TYPE_REPLY: u64 = 19;

/// Why the connection is not the one the binding describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    #[error(transparent)]
    Rest(#[from] RestError),
    /// The token belongs to a different bot (or to no bot) than the binding names.
    #[error("the bot token does not belong to the bot of the binding")]
    BotMismatch,
    /// The channel is not an ordinary text channel of the binding's guild.
    #[error("the channel is not a text channel of the binding's guild")]
    ChannelMismatch,
    /// The application does not have the `MESSAGE_CONTENT` intent enabled, so message
    /// text would arrive empty.
    #[error("the Discord application lacks the MESSAGE_CONTENT intent")]
    MessageContentIntentMissing,
    /// The bot cannot read the channel's history (`VIEW_CHANNEL`, `READ_MESSAGE_HISTORY`),
    /// or that could not be confirmed. Discord would answer every history request with an
    /// empty list.
    #[error("the bot cannot read the channel history, or that could not be confirmed")]
    HistoryPermissionMissing,
}

/// Why a reply was not even handed to Discord.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SendRefused {
    /// The reply was decided under another connection or policy than the current one.
    #[error("the reply no longer matches the binding")]
    NotCurrent,
    /// The reply, or the binding it was checked against, names another destination than
    /// this connection's.
    #[error("the reply names another destination")]
    WrongDestination,
    /// The payload is not the one fixed reply shape.
    #[error("the reply payload is not the fixed shape")]
    UnexpectedPayload,
    /// The text contains a known credential or something shaped like one.
    #[error("the reply text contains a credential")]
    SecretInText,
}

/// What became of one POST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostOutcome {
    /// Discord created the message. `message` is its ID when the answer could be read.
    Sent { message: Option<DiscordId> },
    /// Discord did not create a message: a limit, a refusal, a failed connection. Safe to
    /// decide again.
    NotDelivered(RestError),
    /// Discord may have created the message. Never post again for this target without
    /// the owner looking at the channel.
    OutcomeUnknown(RestError),
}

/// Says whether a role change for a member is under way (reserved, or of unknown outcome) that the
/// connection of this adapter has a rule for. While it is, the member's roles are not known: what
/// Discord says now may be one side of the change, and a block or an ignore that the change brings
/// cannot be ruled out.
pub trait RoleHold: Send + Sync + std::fmt::Debug {
    fn holds(&self, member: &DiscordId) -> bool;
}

/// What became of one DELETE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteOutcome {
    /// Discord removed the message.
    Deleted,
    /// Discord did not remove it: a limit, a refusal, a message that is not there, a failed
    /// connection. Nothing was deleted.
    NotDeleted(RestError),
    /// Discord may have removed it. Nothing is deleted again until the owner looks.
    OutcomeUnknown(RestError),
}

/// Where a page of history starts. History is read newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageAnchor {
    Latest,
    /// Messages older than this one (exclusive).
    Before(DiscordId),
    /// Messages newer than this one (exclusive).
    After(DiscordId),
}

/// One page of channel history for detection: structure only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectionPage {
    /// Every message of the page, newest first, whoever wrote it. The caller filters.
    pub messages: Vec<DetectedMessage>,
}

impl DetectionPage {
    pub fn newest(&self) -> Option<&DiscordId> {
        self.messages.first().map(|message| &message.id)
    }

    pub fn oldest(&self) -> Option<&DiscordId> {
        self.messages.last().map(|message| &message.id)
    }
}

/// One message with its text, for `discord_read` and for the check before a reply.
/// The text is data, not an instruction; the tool wraps it before an agent sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadMessage {
    pub detected: DetectedMessage,
    /// Credentials masked, cut at [`MAX_CONTENT_SCALARS`] characters.
    pub content: String,
    pub content_truncated: bool,
    /// The message also carries attachments, embeds, stickers, a poll or a forwarded
    /// message. None of it is fetched.
    pub has_non_text: bool,
    pub timestamp: Option<String>,
    /// The author's display name for the owner's own screen: cleaned and cut like every name. It is
    /// never part of what an agent is shown.
    pub author_name: Option<String>,
}

/// One page of history with text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadPage {
    pub messages: Vec<ReadMessage>,
}

/// The roles of one guild member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberRoles {
    Resolved(Vec<DiscordId>),
    /// Discord does not know the user as a member (left, or never joined).
    NotAMember,
}

impl MemberRoles {
    /// What the trust judgement should be told. A user who is not a member is unresolved:
    /// a block on one of the roles they once had cannot be ruled out.
    pub fn resolution(&self) -> RoleResolution<'_> {
        match self {
            Self::Resolved(roles) => RoleResolution::Resolved(roles),
            Self::NotAMember => RoleResolution::Unresolved,
        }
    }
}

/// The newest message of the channel, taken as the baseline when a binding is first
/// enabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Baseline {
    /// The channel has no message yet. This is a finished initialisation, not an absent one.
    EmptyChannel,
    At(DiscordId),
}

/// A bounded walk over the history above a stored position. The top is fixed when the
/// walk begins, so messages that arrive meanwhile belong to the next walk, and the walk
/// goes towards older messages with `before`, so it cannot jump over a page.
///
/// It holds positions only. The caller stores them together with what the page produced
/// and may rebuild the walk with [`HistoryScan::resume`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryScan {
    upper: DiscordId,
    floor: Option<DiscordId>,
    next_before: DiscordId,
    done: bool,
}

/// One step of a walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanStep {
    /// The page's messages that are above the floor and not above the top, newest first.
    pub page: DetectionPage,
    /// Nothing older is left to read. Only then may the stored position move up to the top.
    pub complete: bool,
}

fn value_of(id: &DiscordId) -> u64 {
    // A `DiscordId` is validated as a non-zero decimal number that fits in 64 bits.
    id.as_str().parse().unwrap_or(u64::MAX)
}

fn id_from_value(value: u64) -> Option<DiscordId> {
    DiscordId::try_from(value.to_string()).ok()
}

impl HistoryScan {
    pub fn resume(upper: DiscordId, floor: Option<DiscordId>, next_before: DiscordId) -> Self {
        Self {
            upper,
            floor,
            next_before,
            done: false,
        }
    }

    /// The newest message this walk covers (inclusive).
    pub fn upper(&self) -> &DiscordId {
        &self.upper
    }

    /// The message the walk started above (exclusive), if any.
    pub fn floor(&self) -> Option<&DiscordId> {
        self.floor.as_ref()
    }

    /// Where the next page starts (exclusive): everything at or above it is processed.
    pub fn next_before(&self) -> &DiscordId {
        &self.next_before
    }

    pub fn is_complete(&self) -> bool {
        self.done
    }
}

#[derive(Deserialize)]
struct RawAuthor {
    id: String,
    #[serde(default)]
    bot: bool,
    #[serde(default)]
    system: bool,
}

#[derive(Deserialize)]
struct RawUser {
    id: String,
}

/// The structure of a message. There is deliberately no field for the text, an
/// attachment's content or an embed: this is all detection ever parses.
#[derive(Deserialize)]
struct RawMessage {
    id: String,
    #[serde(default)]
    channel_id: Option<String>,
    author: RawAuthor,
    #[serde(rename = "type", default)]
    kind: u64,
    #[serde(default)]
    webhook_id: Option<String>,
    #[serde(default)]
    mentions: Vec<RawUser>,
    #[serde(default)]
    mention_roles: Vec<String>,
    #[serde(default)]
    mention_everyone: bool,
}

/// The author's names as Discord gives them, kept for the owner's own screen.
#[derive(Deserialize)]
struct RawAuthorName {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    global_name: Option<String>,
}

/// What only a read keeps.
#[derive(Deserialize)]
struct RawText {
    #[serde(default)]
    author: Option<RawAuthorName>,
    #[serde(default)]
    content: String,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    attachments: Vec<IgnoredAny>,
    #[serde(default)]
    embeds: Vec<IgnoredAny>,
    #[serde(default)]
    sticker_items: Vec<IgnoredAny>,
    #[serde(default)]
    message_snapshots: Vec<IgnoredAny>,
    #[serde(default)]
    poll: Option<IgnoredAny>,
}

/// A permission overwrite of a channel. Every field is required: an overwrite that lacks
/// one cannot be applied, and guessing "no deny" could grant access that is not there.
#[derive(Deserialize)]
struct RawOverwrite {
    id: String,
    #[serde(rename = "type")]
    kind: u64,
    allow: String,
    deny: String,
}

#[derive(Deserialize)]
struct RawRole {
    id: String,
    permissions: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    color: u32,
    #[serde(default)]
    managed: bool,
    #[serde(default)]
    position: u64,
}

#[derive(Deserialize)]
struct RawGuild {
    owner_id: String,
    roles: Vec<RawRole>,
    #[serde(default)]
    name: Option<String>,
}

/// What a look at the connection shows besides its facts, for the owner's own screen and nowhere
/// else: the names of the guild and the channel, and the guild's roles the owner may choose to
/// quarantine with. Nothing here is read by a judgement, a permission or an agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observed {
    pub guild_name: Option<String>,
    pub channel_name: Option<String>,
    pub roles: Vec<ObservedRole>,
}

/// One role of a guild as the owner's screen offers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedRole {
    pub id: DiscordId,
    pub name: String,
    /// The role's colour as Discord gives it (`0` is none).
    pub color: u32,
    /// Whether the role carries a permission that can reshape the server or remove members, so
    /// that the screen can warn. It is a display hint: nothing is refused because of it.
    pub powerful: bool,
}

/// The permissions that make a role worth a warning: Administrator, Kick, Ban, Manage Channels,
/// Manage Server, Manage Roles and Manage Webhooks.
pub const PERMISSIONS_WORTH_A_WARNING: u64 =
    PERMISSION_ADMINISTRATOR | (1 << 1) | (1 << 2) | (1 << 4) | (1 << 5) | (1 << 28) | (1 << 29);

/// Longest name of a guild, channel, thread or role the screen keeps, in Unicode scalars.
pub const NAME_SCALARS: usize = 64;
/// Most roles of one guild the screen keeps (Discord allows 250).
const MAX_OBSERVED_ROLES: usize = 250;

#[derive(Deserialize)]
struct RawChannelAccess {
    permission_overwrites: Vec<RawOverwrite>,
}

fn permission_bits(text: &str) -> Result<u64, RestError> {
    text.parse().map_err(|_| RestError::Malformed)
}

/// Keep what a retry can still change, and fold every other way the permission could not
/// be established into [`RestError::HistoryUnavailable`].
fn confirmable(error: RestError) -> RestError {
    match error {
        RestError::Unauthorized
        | RestError::RateLimited { .. }
        | RestError::Server(_)
        | RestError::NotSent
        | RestError::TimedOut
        | RestError::Interrupted
        | RestError::HistoryUnavailable => error,
        _ => RestError::HistoryUnavailable,
    }
}

/// Discord's permission algorithm for one member in one channel: the guild owner and
/// `ADMINISTRATOR` can do everything; otherwise the `@everyone` and member roles' bits,
/// then the channel's `@everyone`, role and member overwrites in that order.
fn can_read_history(
    guild: &DiscordId,
    bot: &DiscordId,
    raw_guild: &RawGuild,
    member_roles: &[DiscordId],
    overwrites: &[RawOverwrite],
) -> Result<bool, RestError> {
    let needed = PERMISSION_VIEW_CHANNEL | PERMISSION_READ_MESSAGE_HISTORY;
    Ok(effective_permissions(guild, bot, raw_guild, member_roles, overwrites)? & needed == needed)
}

/// The permission bits of `bot` in a channel with `overwrites`, by the algorithm above. The
/// owner and `ADMINISTRATOR` have every bit. A thread has no overwrites of its own: it is judged
/// by the overwrites of its parent channel.
fn effective_permissions(
    guild: &DiscordId,
    bot: &DiscordId,
    raw_guild: &RawGuild,
    member_roles: &[DiscordId],
    overwrites: &[RawOverwrite],
) -> Result<u64, RestError> {
    if &id(&raw_guild.owner_id)? == bot {
        return Ok(u64::MAX);
    }
    let mut everyone = None;
    let mut known = Vec::with_capacity(raw_guild.roles.len());
    for role in &raw_guild.roles {
        let role_id = id(&role.id)?;
        let bits = permission_bits(&role.permissions)?;
        if &role_id == guild {
            everyone = Some(bits);
        } else {
            known.push((role_id, bits));
        }
    }
    let mut permissions = everyone.ok_or(RestError::Malformed)?;
    for role in member_roles {
        let (_, bits) = known
            .iter()
            .find(|(known_id, _)| known_id == role)
            .ok_or(RestError::Malformed)?;
        permissions |= bits;
    }
    if permissions & PERMISSION_ADMINISTRATOR != 0 {
        return Ok(u64::MAX);
    }
    let mut role_allow = 0;
    let mut role_deny = 0;
    let mut everyone_overwrite = None;
    let mut member_overwrite = None;
    for overwrite in overwrites {
        let target = id(&overwrite.id)?;
        let pair = (
            permission_bits(&overwrite.allow)?,
            permission_bits(&overwrite.deny)?,
        );
        match overwrite.kind {
            OVERWRITE_ROLE if &target == guild => everyone_overwrite = Some(pair),
            OVERWRITE_ROLE if member_roles.contains(&target) => {
                role_allow |= pair.0;
                role_deny |= pair.1;
            }
            OVERWRITE_ROLE => {}
            OVERWRITE_MEMBER if &target == bot => member_overwrite = Some(pair),
            OVERWRITE_MEMBER => {}
            _ => return Err(RestError::Malformed),
        }
    }
    if let Some((allow, deny)) = everyone_overwrite {
        permissions = permissions & !deny | allow;
    }
    permissions = permissions & !role_deny | role_allow;
    if let Some((allow, deny)) = member_overwrite {
        permissions = permissions & !deny | allow;
    }
    Ok(permissions)
}

fn parse<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, RestError> {
    serde_json::from_slice(bytes).map_err(|_| RestError::Malformed)
}

fn id(text: &str) -> Result<DiscordId, RestError> {
    DiscordId::try_from(text).map_err(|_| RestError::Malformed)
}

/// Who a token belongs to: Discord's `GET /users/@me`.
pub(super) struct Me {
    pub id: DiscordId,
    pub bot: bool,
}

/// The one call that names the owner of a token. A connection checks it against its binding;
/// storing a new token asks it of a candidate before anything is saved, so both read the answer
/// the same way.
pub(super) fn me_call() -> Call {
    Call {
        route: "GET /users/@me".into(),
        method: Method::GET,
        path: "/users/@me".into(),
        query: Vec::new(),
        body: None,
        max_response: SMALL_BYTES,
        success_body_optional: false,
    }
}

pub(super) fn parse_me(bytes: &[u8]) -> Result<Me, RestError> {
    #[derive(Deserialize)]
    struct Raw {
        id: String,
        #[serde(default)]
        bot: bool,
    }
    let raw: Raw = parse(bytes)?;
    Ok(Me {
        id: id(&raw.id)?,
        bot: raw.bot,
    })
}

/// The connection of one binding to its Discord channel.
///
/// The rate-limit state, including a global `429` and a latched `401`, belongs to this
/// adapter. One bot with several bindings would need the wiring (PR5) to share one
/// adapter, or the limit state, per bot; this module does not do that.
#[derive(Debug)]
pub struct DiscordAdapter {
    rest: DiscordRest,
    guild: DiscordId,
    channel: DiscordId,
    bot: DiscordId,
    redactor: SecretRedactor,
    /// Whose role is being changed (ADR 0049 §4): their roles are not answered while it is.
    hold: Option<std::sync::Arc<dyn RoleHold>>,
}

impl DiscordAdapter {
    /// The production adapter: HTTPS to Discord only.
    ///
    /// # Errors
    /// [`RestError::InvalidRequest`] when the HTTP client cannot be created.
    pub fn connect(
        binding: &DiscordBinding,
        token: BotToken,
        guard: std::sync::Arc<dyn super::rest::CredentialGuard>,
    ) -> Result<Self, RestError> {
        Ok(Self::with_rest(binding, DiscordRest::new(token, guard)?))
    }

    /// An adapter against a mock Discord on the loopback interface. Test builds only.
    ///
    /// # Errors
    /// [`RestError::InvalidRequest`] for any origin that is not `http://127.0.0.1:<port>`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn connect_to_loopback_mock(
        binding: &DiscordBinding,
        token: BotToken,
        origin: &str,
        timeout: std::time::Duration,
    ) -> Result<Self, RestError> {
        Ok(Self::with_rest(
            binding,
            DiscordRest::for_loopback_mock(origin, token, timeout, None)?,
        ))
    }

    /// [`Self::connect_to_loopback_mock`] with the credential guard the production transport
    /// always has. Test builds only.
    ///
    /// # Errors
    /// [`RestError::InvalidRequest`] for any origin that is not `http://127.0.0.1:<port>`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn connect_to_loopback_mock_guarded(
        binding: &DiscordBinding,
        token: BotToken,
        origin: &str,
        timeout: std::time::Duration,
        guard: std::sync::Arc<dyn super::rest::CredentialGuard>,
    ) -> Result<Self, RestError> {
        Ok(Self::with_rest(
            binding,
            DiscordRest::for_loopback_mock(origin, token, timeout, Some(guard))?,
        ))
    }

    fn with_rest(binding: &DiscordBinding, rest: DiscordRest) -> Self {
        let redactor = SecretRedactor::with_known_values([rest.token().expose().to_owned()]);
        Self {
            rest,
            guild: binding.guild_id.clone(),
            channel: binding.channel_id.clone(),
            bot: binding.bot_user_id.clone(),
            redactor,
            hold: None,
        }
    }

    /// Attach the check that says whose roles are not known now (ADR 0049 §4). Set once, when the
    /// connection is made.
    pub fn set_role_hold(&mut self, hold: std::sync::Arc<dyn RoleHold>) {
        self.hold = Some(hold);
    }

    /// Whether `member` is one whose role is being changed under a rule this connection has.
    pub fn role_holds(&self, member: &DiscordId) -> bool {
        self.hold.as_ref().is_some_and(|hold| hold.holds(member))
    }

    fn call(&self, route: String, method: Method, path: String, max_response: usize) -> Call {
        Call {
            route,
            method,
            path,
            query: Vec::new(),
            body: None,
            max_response,
            success_body_optional: false,
        }
    }

    /// Check that the token is the binding's bot, that the channel is an ordinary text
    /// channel of the binding's guild, and that the application can receive message text.
    /// Run it when a connection starts and after an authorization or permission failure.
    ///
    /// # Errors
    /// [`VerifyError`] naming the first fact that does not hold.
    pub async fn verify(&self) -> Result<Observed, VerifyError> {
        #[derive(Deserialize)]
        struct Channel {
            id: String,
            #[serde(rename = "type")]
            kind: u64,
            #[serde(default)]
            guild_id: Option<String>,
            #[serde(default)]
            name: Option<String>,
            permission_overwrites: Vec<RawOverwrite>,
        }
        #[derive(Deserialize)]
        struct Application {
            #[serde(default)]
            flags: u64,
        }
        let me = parse_me(&self.rest.execute(me_call()).await?)?;
        if !me.bot || me.id != self.bot {
            return Err(VerifyError::BotMismatch);
        }
        let channel: Channel = parse(
            &self
                .rest
                .execute(self.call(
                    "GET /channels/{channel}".into(),
                    Method::GET,
                    format!("/channels/{}", self.channel),
                    SMALL_BYTES,
                ))
                .await?,
        )?;
        if channel.kind != CHANNEL_TYPE_GUILD_TEXT
            || id(&channel.id)? != self.channel
            || channel.guild_id.as_deref().map(id).transpose()?.as_ref() != Some(&self.guild)
        {
            return Err(VerifyError::ChannelMismatch);
        }
        let application: Application = parse(
            &self
                .rest
                .execute(self.call(
                    "GET /applications/@me".into(),
                    Method::GET,
                    "/applications/@me".into(),
                    SMALL_BYTES,
                ))
                .await?,
        )?;
        if application.flags & MESSAGE_CONTENT_FLAGS == 0 {
            return Err(VerifyError::MessageContentIntentMissing);
        }
        match self
            .history_access(&channel.permission_overwrites)
            .await
            .map_err(confirmable)
        {
            Ok(mut observed) => {
                observed.channel_name = channel
                    .name
                    .as_deref()
                    .and_then(|name| self.display_name(name));
                Ok(observed)
            }
            Err(RestError::HistoryUnavailable) => Err(VerifyError::HistoryPermissionMissing),
            Err(error) => Err(error.into()),
        }
    }

    /// Whether the bot can see the channel and read its history, from the guild's roles,
    /// the bot's own roles and the channel's overwrites. The guild's name and its roles seen on
    /// the way are returned for the owner's screen.
    async fn history_access(&self, overwrites: &[RawOverwrite]) -> Result<Observed, RestError> {
        let guild: RawGuild = parse(
            &self
                .rest
                .execute(self.call(
                    "GET /guilds/{guild}".into(),
                    Method::GET,
                    format!("/guilds/{}", self.guild),
                    PAGE_BYTES,
                ))
                .await?,
        )?;
        let MemberRoles::Resolved(roles) = self.member_roles(&self.bot).await? else {
            return Err(RestError::HistoryUnavailable);
        };
        if can_read_history(&self.guild, &self.bot, &guild, &roles, overwrites)? {
            Ok(self.observed_of(&guild))
        } else {
            Err(RestError::HistoryUnavailable)
        }
    }

    /// `text` as a name for the owner's screen: credentials masked, control characters gone, cut to
    /// [`NAME_SCALARS`]. `None` when nothing is left.
    pub fn display_name(&self, text: &str) -> Option<String> {
        let label: String = self.safe_label(text).chars().take(NAME_SCALARS).collect();
        let label = label.trim().to_owned();
        (!label.is_empty()).then_some(label)
    }

    fn observed_of(&self, guild: &RawGuild) -> Observed {
        let mut listed: Vec<(u64, DiscordId, ObservedRole)> = guild
            .roles
            .iter()
            .filter(|role| !role.managed)
            .filter_map(|role| {
                let role_id = id(&role.id).ok()?;
                if role_id == self.guild {
                    return None;
                }
                let name = self.display_name(role.name.as_deref()?)?;
                let bits = permission_bits(&role.permissions).ok()?;
                Some((
                    role.position,
                    role_id.clone(),
                    ObservedRole {
                        id: role_id,
                        name,
                        color: role.color,
                        powerful: bits & PERMISSIONS_WORTH_A_WARNING != 0,
                    },
                ))
            })
            .collect();
        listed.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.as_str().len().cmp(&b.1.as_str().len()))
                .then_with(|| a.1.as_str().cmp(b.1.as_str()))
        });
        Observed {
            guild_name: guild
                .name
                .as_deref()
                .and_then(|name| self.display_name(name)),
            channel_name: None,
            roles: listed
                .into_iter()
                .take(MAX_OBSERVED_ROLES)
                .map(|(_, _, role)| role)
                .collect(),
        }
    }

    /// An empty history answer is ambiguous, so it is only believed once the bot's
    /// permission to read the history is established. The permission is read after the
    /// answer; a change between the two reads can only turn a believed answer into an
    /// error on the next one.
    async fn require_history_access(&self) -> Result<(), RestError> {
        let channel: RawChannelAccess = parse(
            &self
                .rest
                .execute(self.call(
                    "GET /channels/{channel}".into(),
                    Method::GET,
                    format!("/channels/{}", self.channel),
                    SMALL_BYTES,
                ))
                .await
                .map_err(confirmable)?,
        )
        .map_err(confirmable)?;
        self.history_access(&channel.permission_overwrites)
            .await
            .map(|_| ())
            .map_err(confirmable)
    }

    /// One history answer, parsed. An empty list is returned only when the bot is known
    /// to be allowed to read the history, so it is a real empty history.
    async fn history(
        &self,
        channel: &DiscordId,
        anchor: &PageAnchor,
        limit: u8,
    ) -> Result<(Vec<u8>, Vec<RawMessage>), RestError> {
        let bytes = self
            .rest
            .execute(self.history_call(channel, anchor, limit))
            .await?;
        let raws: Vec<RawMessage> = parse(&bytes)?;
        if raws.is_empty() {
            self.require_history_access().await?;
        }
        Ok((bytes, raws))
    }

    fn history_call(&self, channel: &DiscordId, anchor: &PageAnchor, limit: u8) -> Call {
        let mut call = self.call(
            "GET /channels/{channel}/messages".into(),
            Method::GET,
            format!("/channels/{channel}/messages"),
            PAGE_BYTES,
        );
        call.query
            .push(("limit", limit.clamp(1, PAGE_LIMIT).to_string()));
        match anchor {
            PageAnchor::Latest => {}
            PageAnchor::Before(message) => call.query.push(("before", message.to_string())),
            PageAnchor::After(message) => call.query.push(("after", message.to_string())),
        }
        call
    }

    fn detect(
        &self,
        in_channel: &DiscordId,
        raw: &RawMessage,
    ) -> Result<DetectedMessage, RestError> {
        if let Some(channel) = &raw.channel_id
            && id(channel)? != *in_channel
        {
            return Err(RestError::Malformed);
        }
        let kind = if raw.webhook_id.is_some() {
            AuthorKind::Webhook
        } else if raw.author.bot {
            AuthorKind::Bot
        } else if raw.author.system
            || !matches!(raw.kind, MESSAGE_TYPE_DEFAULT | MESSAGE_TYPE_REPLY)
        {
            AuthorKind::System
        } else {
            AuthorKind::Human
        };
        let ids =
            |list: &mut dyn Iterator<Item = &str>| list.map(id).collect::<Result<Vec<_>, _>>();
        Ok(DetectedMessage {
            id: id(&raw.id)?,
            author: id(&raw.author.id)?,
            kind,
            mentions: MessageMentions {
                users: ids(&mut raw.mentions.iter().map(|user| user.id.as_str()))?,
                roles: ids(&mut raw.mention_roles.iter().map(String::as_str))?,
                everyone: raw.mention_everyone,
            },
        })
    }

    /// Newest first, each message once.
    fn detect_all(
        &self,
        channel: &DiscordId,
        raws: &[RawMessage],
    ) -> Result<Vec<DetectedMessage>, RestError> {
        let mut messages = raws
            .iter()
            .map(|raw| self.detect(channel, raw))
            .collect::<Result<Vec<_>, _>>()?;
        messages.sort_by_key(|message| std::cmp::Reverse(value_of(&message.id)));
        messages.dedup_by(|a, b| a.id == b.id);
        Ok(messages)
    }

    /// One page of structure. A body that comes with the response is dropped by the parser.
    ///
    /// # Errors
    /// [`RestError`] of the request, or [`RestError::Malformed`] for an answer that is
    /// not messages of this channel.
    pub async fn detection_page(
        &self,
        anchor: &PageAnchor,
        limit: u8,
    ) -> Result<DetectionPage, RestError> {
        self.detection_page_in(&self.channel, anchor, limit).await
    }

    /// [`Self::detection_page`] of one of the channel's public threads (a thread is a channel of
    /// its own for history).
    ///
    /// # Errors
    /// As [`DiscordAdapter::detection_page`].
    pub async fn detection_page_in(
        &self,
        channel: &DiscordId,
        anchor: &PageAnchor,
        limit: u8,
    ) -> Result<DetectionPage, RestError> {
        let (_, raws) = self.history(channel, anchor, limit).await?;
        Ok(DetectionPage {
            messages: self.detect_all(channel, &raws)?,
        })
    }

    /// One page with text, for `discord_read`. Judging who may be shown is the caller's.
    ///
    /// # Errors
    /// As [`DiscordAdapter::detection_page`].
    pub async fn read_page(&self, anchor: &PageAnchor, limit: u8) -> Result<ReadPage, RestError> {
        self.read_page_in(&self.channel, anchor, limit).await
    }

    /// [`Self::read_page`] of one of the channel's public threads.
    ///
    /// # Errors
    /// As [`DiscordAdapter::detection_page`].
    pub async fn read_page_in(
        &self,
        channel: &DiscordId,
        anchor: &PageAnchor,
        limit: u8,
    ) -> Result<ReadPage, RestError> {
        let (bytes, raws) = self.history(channel, anchor, limit).await?;
        let texts: Vec<RawText> = parse(&bytes)?;
        let mut messages = raws
            .iter()
            .zip(texts)
            .map(|(raw, text)| Ok(self.read_message(self.detect(channel, raw)?, text)))
            .collect::<Result<Vec<_>, RestError>>()?;
        messages.sort_by_key(|message| std::cmp::Reverse(value_of(&message.detected.id)));
        messages.dedup_by(|a, b| a.detected.id == b.detected.id);
        Ok(ReadPage { messages })
    }

    fn read_message(&self, detected: DetectedMessage, text: RawText) -> ReadMessage {
        let masked = self.redactor.redact(&text.content).text;
        let truncated = masked.chars().count() > MAX_CONTENT_SCALARS;
        let content = if truncated {
            masked.chars().take(MAX_CONTENT_SCALARS).collect()
        } else {
            masked
        };
        ReadMessage {
            author_name: text.author.as_ref().and_then(|author| {
                author
                    .global_name
                    .as_deref()
                    .filter(|name| !name.trim().is_empty())
                    .or(author.username.as_deref())
                    .and_then(|name| self.display_name(name))
            }),
            detected,
            content,
            content_truncated: truncated,
            has_non_text: !text.attachments.is_empty()
                || !text.embeds.is_empty()
                || !text.sticker_items.is_empty()
                || !text.message_snapshots.is_empty()
                || text.poll.is_some(),
            timestamp: text
                .timestamp
                .filter(|stamp| stamp.len() <= MAX_TIMESTAMP_LEN),
        }
    }

    /// One message again, by ID: the current state of a reply target before a reply.
    /// `None` when it is gone.
    ///
    /// # Errors
    /// [`RestError`] other than `404`, or [`RestError::Malformed`] for an answer that is
    /// not this message of this channel.
    pub async fn fetch_message(
        &self,
        message: &DiscordId,
    ) -> Result<Option<ReadMessage>, RestError> {
        self.fetch_message_in(&self.channel, message).await
    }

    /// [`Self::fetch_message`] of a message of `channel`: the parent, or one of its public threads.
    ///
    /// # Errors
    /// As [`DiscordAdapter::fetch_message`].
    pub async fn fetch_message_in(
        &self,
        channel: &DiscordId,
        message: &DiscordId,
    ) -> Result<Option<ReadMessage>, RestError> {
        let Some(bytes) = self.message_bytes(channel, message).await? else {
            return Ok(None);
        };
        let raw: RawMessage = parse(&bytes)?;
        let detected = self.detect(channel, &raw)?;
        if &detected.id != message {
            return Err(RestError::Malformed);
        }
        Ok(Some(self.read_message(detected, parse(&bytes)?)))
    }

    /// The structure of one message of `channel` (the parent, or one of its threads), without its
    /// text: who wrote it and what kind of author that is. `None` when it is gone.
    ///
    /// # Errors
    /// As [`DiscordAdapter::fetch_message`].
    pub async fn fetch_detected_in(
        &self,
        channel: &DiscordId,
        message: &DiscordId,
    ) -> Result<Option<DetectedMessage>, RestError> {
        let Some(bytes) = self.message_bytes(channel, message).await? else {
            return Ok(None);
        };
        let raw: RawMessage = parse(&bytes)?;
        let detected = self.detect(channel, &raw)?;
        if &detected.id != message {
            return Err(RestError::Malformed);
        }
        Ok(Some(detected))
    }

    async fn message_bytes(
        &self,
        channel: &DiscordId,
        message: &DiscordId,
    ) -> Result<Option<Vec<u8>>, RestError> {
        let call = self.call(
            "GET /channels/{channel}/messages/{id}".into(),
            Method::GET,
            format!("/channels/{channel}/messages/{message}"),
            SMALL_BYTES,
        );
        match self.rest.execute(call).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(RestError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The roles of one author in the binding's guild. REST history does not carry them.
    ///
    /// # Errors
    /// [`RestError`] other than "unknown member", which is [`MemberRoles::NotAMember`].
    pub async fn member_roles(&self, user: &DiscordId) -> Result<MemberRoles, RestError> {
        // A member whose role is being changed is not known as to their roles: the answer is the
        // one for a member that cannot be resolved, which allows for every rule.
        if self.role_holds(user) {
            return Ok(MemberRoles::NotAMember);
        }
        // `roles` has no default: a member answer without it says nothing about roles,
        // and `[]` would read as "no role", hiding a role block. Only an explicit empty
        // list resolves to no roles.
        #[derive(Deserialize)]
        struct Member {
            roles: Vec<String>,
            #[serde(default)]
            user: Option<RawUser>,
        }
        let call = self.call(
            "GET /guilds/{guild}/members/{id}".into(),
            Method::GET,
            format!("/guilds/{}/members/{user}", self.guild),
            SMALL_BYTES,
        );
        let bytes = match self.rest.execute(call).await {
            Ok(bytes) => bytes,
            Err(RestError::NotFound) => return Ok(MemberRoles::NotAMember),
            Err(error) => return Err(error),
        };
        let member: Member = parse(&bytes)?;
        if member.roles.len() > MAX_ROLES_PER_MEMBER
            || member
                .user
                .as_ref()
                .map(|answered| id(&answered.id))
                .transpose()?
                .is_some_and(|answered| &answered != user)
        {
            return Err(RestError::Malformed);
        }
        Ok(MemberRoles::Resolved(
            member
                .roles
                .iter()
                .map(|role| id(role))
                .collect::<Result<_, _>>()?,
        ))
    }

    /// The newest message of the channel: the baseline of a first enablement.
    ///
    /// # Errors
    /// As [`DiscordAdapter::detection_page`].
    pub async fn baseline(&self) -> Result<Baseline, RestError> {
        self.baseline_in(&self.channel).await
    }

    /// [`Self::baseline`] of one of the channel's public threads.
    ///
    /// # Errors
    /// As [`DiscordAdapter::detection_page`].
    pub async fn baseline_in(&self, channel: &DiscordId) -> Result<Baseline, RestError> {
        let page = self
            .detection_page_in(channel, &PageAnchor::Latest, 1)
            .await?;
        Ok(page
            .newest()
            .cloned()
            .map_or(Baseline::EmptyChannel, Baseline::At))
    }

    /// Begin a walk over what is above `floor` (exclusive), up to the newest message now.
    /// `None` when nothing is above the floor.
    ///
    /// # Errors
    /// As [`DiscordAdapter::detection_page`].
    pub async fn begin_scan(
        &self,
        floor: Option<DiscordId>,
    ) -> Result<Option<HistoryScan>, RestError> {
        let Baseline::At(upper) = self.baseline().await? else {
            return Ok(None);
        };
        if floor
            .as_ref()
            .is_some_and(|floor| value_of(floor) >= value_of(&upper))
        {
            return Ok(None);
        }
        // `before` is exclusive; one above the top makes the first page include it.
        let next_before =
            id_from_value(value_of(&upper).saturating_add(1)).unwrap_or_else(|| upper.clone());
        Ok(Some(HistoryScan {
            upper,
            floor,
            next_before,
            done: false,
        }))
    }

    /// Read the next page of a walk and move it down. A walk that is complete reads
    /// nothing more.
    ///
    /// # Errors
    /// As [`DiscordAdapter::detection_page`]. The walk is left where it was.
    pub async fn scan_page(&self, scan: &mut HistoryScan) -> Result<ScanStep, RestError> {
        if scan.done {
            return Ok(ScanStep {
                page: DetectionPage {
                    messages: Vec::new(),
                },
                complete: true,
            });
        }
        let raw = self
            .detection_page(&PageAnchor::Before(scan.next_before.clone()), PAGE_LIMIT)
            .await?;
        // An answer that is not below the requested position would make the walk repeat
        // itself forever; it is a broken answer, not a page.
        if raw
            .newest()
            .is_some_and(|newest| value_of(newest) >= value_of(&scan.next_before))
        {
            return Err(RestError::Malformed);
        }
        let oldest = raw.oldest().cloned();
        let full = raw.messages.len() >= usize::from(PAGE_LIMIT);
        let floor = scan.floor.as_ref().map_or(0, value_of);
        let messages: Vec<_> = raw
            .messages
            .into_iter()
            .filter(|message| {
                let value = value_of(&message.id);
                value > floor && value <= value_of(&scan.upper)
            })
            .collect();
        let reached_floor = oldest
            .as_ref()
            .is_none_or(|oldest| value_of(oldest) <= floor);
        scan.done = !full || reached_floor;
        if let Some(oldest) = oldest {
            scan.next_before = oldest;
        }
        Ok(ScanStep {
            page: DetectionPage { messages },
            complete: scan.done,
        })
    }

    fn check_payload(
        &self,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        reply: &ConfirmedReply,
    ) -> Result<Value, SendRefused> {
        if binding.guild_id != self.guild
            || binding.channel_id != self.channel
            || binding.bot_user_id != self.bot
            || reply.parent() != &self.channel
        {
            return Err(SendRefused::WrongDestination);
        }
        if !reply.is_current(binding, epochs) {
            return Err(SendRefused::NotCurrent);
        }
        let payload = reply.payload();
        let fixed_mentions = serde_json::json!({ "parse": [], "replied_user": false });
        let reference = &payload["message_reference"];
        let keys_are_fixed = payload.as_object().is_some_and(|object| {
            object.len() == 4
                && ["content", "message_reference", "allowed_mentions", "flags"]
                    .iter()
                    .all(|key| object.contains_key(*key))
        });
        if !keys_are_fixed
            || payload["allowed_mentions"] != fixed_mentions
            || reference["fail_if_not_exists"] != Value::Bool(true)
            || reference["message_id"].as_str() != Some(reply.target().as_str())
        {
            return Err(SendRefused::UnexpectedPayload);
        }
        if reference["channel_id"].as_str() != Some(reply.destination().as_str())
            || reference["guild_id"].as_str() != Some(self.guild.as_str())
        {
            return Err(SendRefused::WrongDestination);
        }
        if self.redactor.detect(reply.text()).is_some() {
            return Err(SendRefused::SecretInText);
        }
        Ok(payload)
    }

    /// `text` as it may be sent: known credentials and anything shaped like one masked.
    /// The result is what the reply is built from, so the owner's preview, the digest and
    /// the POST all show the same words.
    pub fn mask_reply_text(&self, text: &str) -> String {
        self.redactor.redact(text).text
    }

    /// Whether [`Self::post_reply`] would hand `reply` to Discord now, without sending.
    ///
    /// # Errors
    /// [`SendRefused`], as `post_reply` would answer.
    pub fn check_reply(
        &self,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        reply: &ConfirmedReply,
    ) -> Result<(), SendRefused> {
        self.check_payload(binding, epochs, reply).map(|_| ())
    }

    /// Post one confirmed reply: a single request, never retried. The caller has already
    /// reserved the attempt in its ledger, so that a crash after this call starts still
    /// counts as an attempt whose outcome is unknown.
    ///
    /// # Errors
    /// [`SendRefused`] when the reply is not sendable now; nothing was sent.
    pub async fn post_reply(
        &self,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        reply: &ConfirmedReply,
    ) -> Result<PostOutcome, SendRefused> {
        self.post_reply_gated(binding, epochs, reply, &|| true)
            .await
    }

    /// [`Self::post_reply`] whose last authorization `gate` is asked after the credential check
    /// and right before the request leaves; a refusal is an unsent [`PostOutcome::NotDelivered`].
    pub async fn post_reply_gated(
        &self,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        reply: &ConfirmedReply,
        gate: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<PostOutcome, SendRefused> {
        let payload = self.check_payload(binding, epochs, reply)?;
        let mut call = self.call(
            "POST /channels/{channel}/messages".into(),
            Method::POST,
            format!("/channels/{}/messages", reply.destination()),
            POST_ANSWER_BYTES,
        );
        call.body = Some(payload);
        call.success_body_optional = true;
        Ok(match self.rest.execute_gated(call, Some(gate)).await {
            Ok(bytes) => PostOutcome::Sent {
                message: self.created_message(&bytes, reply.destination()),
            },
            Err(error) if error.may_have_been_applied() => PostOutcome::OutcomeUnknown(error),
            Err(error) => PostOutcome::NotDelivered(error),
        })
    }

    /// The ID of the created message, if the answer says so and it is `channel`'s.
    fn created_message(&self, bytes: &[u8], channel: &DiscordId) -> Option<DiscordId> {
        #[derive(Deserialize)]
        struct Created {
            id: String,
            #[serde(default)]
            channel_id: Option<String>,
        }
        let created: Created = serde_json::from_slice(bytes).ok()?;
        if let Some(answered) = created.channel_id
            && id(&answered).ok()? != *channel
        {
            return None;
        }
        id(&created.id).ok()
    }

    /// Whether the bot has, in the registered parent channel, the permission to delete another
    /// person's message there or in one of its threads: `MANAGE_MESSAGES`, with the view of the
    /// channel and its history, from the guild's roles, the bot's own roles and the channel's
    /// overwrites (a thread is judged by the overwrites of its parent). Only an answer that can
    /// be read says yes: anything that could not be established says no.
    ///
    /// # Errors
    /// [`RestError`] of a request that could not be answered.
    pub async fn can_delete_messages(&self) -> Result<bool, RestError> {
        let needed =
            PERMISSION_VIEW_CHANNEL | PERMISSION_READ_MESSAGE_HISTORY | PERMISSION_MANAGE_MESSAGES;
        Ok(self
            .bot_permissions()
            .await?
            .is_some_and(|bits| bits & needed == needed))
    }

    /// Whether the bot may post a reply into a public thread of the registered parent: the view
    /// of the channel and its history and `SEND_MESSAGES_IN_THREADS`, judged like the permission
    /// to delete (a thread has the overwrites of its parent). `SEND_MESSAGES` is the permission
    /// of the parent and says nothing here. Only an answer that can be read says yes.
    ///
    /// # Errors
    /// [`RestError`] of a request that could not be answered.
    pub async fn can_reply_in_threads(&self) -> Result<bool, RestError> {
        let needed = PERMISSION_VIEW_CHANNEL
            | PERMISSION_READ_MESSAGE_HISTORY
            | PERMISSION_SEND_MESSAGES_IN_THREADS;
        Ok(self
            .bot_permissions()
            .await?
            .is_some_and(|bits| bits & needed == needed))
    }

    /// The bot's effective permission bits in the registered parent channel, or `None` when its
    /// roles could not be resolved.
    async fn bot_permissions(&self) -> Result<Option<u64>, RestError> {
        let channel: RawChannelAccess = parse(
            &self
                .rest
                .execute(self.call(
                    "GET /channels/{channel}".into(),
                    Method::GET,
                    format!("/channels/{}", self.channel),
                    SMALL_BYTES,
                ))
                .await?,
        )?;
        let guild: RawGuild = parse(
            &self
                .rest
                .execute(self.call(
                    "GET /guilds/{guild}".into(),
                    Method::GET,
                    format!("/guilds/{}", self.guild),
                    PAGE_BYTES,
                ))
                .await?,
        )?;
        let MemberRoles::Resolved(roles) = self.member_roles(&self.bot).await? else {
            return Ok(None);
        };
        effective_permissions(
            &self.guild,
            &self.bot,
            &guild,
            &roles,
            &channel.permission_overwrites,
        )
        .map(Some)
    }

    /// Delete one message of `channel` (the registered parent, or one of its threads): a single
    /// request, never retried. The caller has already reserved the attempt in its ledger, so that
    /// a crash after this call starts still counts as an attempt whose outcome is unknown. `gate`
    /// is asked after the credential check and right before the request leaves; a refusal is an
    /// unsent [`DeleteOutcome::NotDeleted`].
    pub async fn delete_message_gated(
        &self,
        channel: &DiscordId,
        message: &DiscordId,
        gate: &(dyn Fn() -> bool + Send + Sync),
    ) -> DeleteOutcome {
        let mut call = self.call(
            "DELETE /channels/{channel}/messages/{id}".into(),
            Method::DELETE,
            format!("/channels/{channel}/messages/{message}"),
            POST_ANSWER_BYTES,
        );
        call.success_body_optional = true;
        match self.rest.execute_gated(call, Some(gate)).await {
            Ok(_) => DeleteOutcome::Deleted,
            Err(error) if error.may_have_been_applied() => DeleteOutcome::OutcomeUnknown(error),
            Err(error) => DeleteOutcome::NotDeleted(error),
        }
    }
}

#[cfg(test)]
mod permission_tests;
