//! Where a message the agent names stands, for the two things that write to it: a reply and a
//! deletion (ADR 0049 §3, §4; DC-3).
//!
//! A message reference opens to a message of the registered parent or, under a subscription, of a
//! public thread of it. A thread reference carries the subscription it was issued under, and the
//! subscription counts every change of it (see `discord_threads`): so a reference of a thread
//! whose subscription ended, or ended and began again, is dead here whatever its table says. That
//! the reference opens is never a permission: whoever writes also judges the thread, the message
//! and its author afresh.

use config::{
    AuthorKind, DiscordBinding, DiscordEpochs, DiscordId, RefKind, RefUnavailable, RoleResolution,
    ScopedRef, Visibility, current_visibility,
};
use storage::StorageHandle;

use super::adapter::DiscordAdapter;
use super::host::threads::{ThreadStanding, thread_standing};
use super::refs::IssuedRefs;

/// Where the message is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Place {
    /// In the registered parent channel.
    Parent,
    /// In a public thread of it, under the subscription its reference was issued under.
    Thread {
        thread: DiscordId,
        subscription: u64,
    },
}

impl Place {
    /// The channel the message is in.
    pub(super) fn channel<'a>(&'a self, binding: &'a DiscordBinding) -> &'a DiscordId {
        match self {
            Self::Parent => &binding.channel_id,
            Self::Thread { thread, .. } => thread,
        }
    }
}

/// A reference that opened: the scope it stands for, the message and where it is.
#[derive(Debug, Clone)]
pub(super) struct Opened {
    pub scoped: ScopedRef,
    pub message: DiscordId,
    pub place: Place,
}

/// What `handle` names, if it is a live reference of a message of the parent or of a thread that
/// belongs to the binding's intake, connection and policy. It says nothing of why it does not
/// open, and nothing of whether the subscription of a thread is still the current one: see
/// [`subscription_is_current`].
///
/// # Errors
/// [`RefUnavailable`], with no reason.
pub(super) fn open(
    refs: &IssuedRefs,
    handle: &str,
    binding: &DiscordBinding,
    epochs: &DiscordEpochs,
) -> Result<Opened, RefUnavailable> {
    let opened = open_for_reply(refs, handle, binding, epochs)?;
    if opened.scoped.is_reply_only() {
        return Err(RefUnavailable);
    }
    Ok(opened)
}

/// [`open`] for a reply, which alone may use a reference that was issued for a reply only (the
/// one a candidate's terminal outcome earns): a deletion, a role change and a proposal use
/// [`open`], to which such a reference is as dead as a forged one.
///
/// # Errors
/// [`RefUnavailable`], with no reason.
pub(super) fn open_for_reply(
    refs: &IssuedRefs,
    handle: &str,
    binding: &DiscordBinding,
    epochs: &DiscordEpochs,
) -> Result<Opened, RefUnavailable> {
    if let Ok(scoped) = refs.open(handle, RefKind::Message, binding, epochs) {
        let message = scoped.open(RefKind::Message, binding, epochs)?.clone();
        return Ok(Opened {
            scoped,
            message,
            place: Place::Parent,
        });
    }
    let scoped = refs.open_in_thread(handle, RefKind::ThreadMessage, binding, epochs)?;
    let held = scoped.open_in_thread(RefKind::ThreadMessage, binding, epochs)?;
    let (message, place) = (
        held.message.clone(),
        Place::Thread {
            thread: held.thread.clone(),
            subscription: held.subscription,
        },
    );
    Ok(Opened {
        scoped,
        message,
        place,
    })
}

/// Whether `thread` is subscribed to now, and under the very subscription the reference was
/// issued under. An unsubscribed thread, a thread that was unsubscribed and subscribed again, a
/// thread the ledger does not know and a ledger that cannot be read all say no.
pub(super) fn subscription_is_current(
    storage: &StorageHandle,
    binding: &DiscordBinding,
    epochs: &DiscordEpochs,
    thread: &DiscordId,
    subscription: u64,
) -> bool {
    binding.discover_public_threads
        && storage
            .discord_thread_row(
                binding.channel_id.to_string(),
                epochs.generation.get(),
                thread.to_string(),
            )
            .ok()
            .flatten()
            .is_some_and(|row| row.subscribed && row.subscription == subscription)
}

/// What is written to a place. The two are judged apart: a post into an archived thread makes
/// Discord unarchive it, which ADR 0049 §3 forbids, and needs the permission to post into threads;
/// a deletion does neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Write {
    Reply,
    Delete,
    /// Giving or taking away the chosen role of the message's author: like a deletion, it posts
    /// nothing, so an archived thread does not matter.
    Role,
}

/// Whether the place may be written to now: the parent always (the binding decides the rest), a
/// thread only while its subscription is the one of the reference and Discord and the owner's
/// rules still show it, and for a reply while it is not archived and the bot may post into
/// threads. Whatever cannot be established says no.
pub(super) async fn is_writable(
    storage: &StorageHandle,
    adapter: &DiscordAdapter,
    binding: &DiscordBinding,
    epochs: &DiscordEpochs,
    place: &Place,
    write: Write,
) -> bool {
    writable(storage, adapter, binding, epochs, place, write)
        .await
        .is_some()
}

/// What [`writable`] found out on the way, for the owner's card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Writable {
    /// The title of the thread as Discord has it now, cleaned; `None` for the parent.
    pub thread_title: Option<String>,
}

/// [`is_writable`], with what the check saw of the place: the very answer that allows the write
/// names the thread, so a thread that was renamed is shown under its present title.
pub(super) async fn writable(
    storage: &StorageHandle,
    adapter: &DiscordAdapter,
    binding: &DiscordBinding,
    epochs: &DiscordEpochs,
    place: &Place,
    write: Write,
) -> Option<Writable> {
    match place {
        Place::Parent => Some(Writable { thread_title: None }),
        Place::Thread {
            thread,
            subscription,
        } => {
            if !subscription_is_current(storage, binding, epochs, thread, *subscription) {
                return None;
            }
            let ThreadStanding::Shown {
                archived, title, ..
            } = thread_standing(adapter, binding, thread).await
            else {
                return None;
            };
            let allowed = match write {
                Write::Delete | Write::Role => true,
                Write::Reply => {
                    !archived && matches!(adapter.can_reply_in_threads().await, Ok(true))
                }
            };
            allowed.then(|| Writable {
                thread_title: adapter.display_name(&title),
            })
        }
    }
}

/// A message of a human that the owner's rules let the agent read, as the owner's card says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VisiblePost {
    pub author: DiscordId,
    /// The author's display name, for the owner's screen only.
    pub author_name: Option<String>,
    /// The start of the message, for the owner's screen only.
    pub excerpt: Option<String>,
}

/// [`visible_human_author`] with what tells the owner which message it is.
pub(super) async fn visible_human_post(
    adapter: &DiscordAdapter,
    binding: &DiscordBinding,
    place: &Place,
    message: &DiscordId,
) -> Option<VisiblePost> {
    match human_author_standing(adapter, binding, place, message).await {
        AuthorStanding::Shown {
            author,
            name,
            excerpt,
            visibility: Visibility::Quiet | Visibility::Normal,
            ..
        } => Some(VisiblePost {
            author,
            author_name: name,
            excerpt,
        }),
        _ => None,
    }
}

/// The author of the message when it is, now, a human's message that the owner's rules let the
/// agent read. Anything that cannot be shown is not: the answer of Discord, the roles of the author
/// and the rules all have to say yes.
pub(super) async fn visible_human_author(
    adapter: &DiscordAdapter,
    binding: &DiscordBinding,
    place: &Place,
    message: &DiscordId,
) -> Option<DiscordId> {
    match human_author_standing(adapter, binding, place, message).await {
        AuthorStanding::Shown {
            author,
            visibility: Visibility::Quiet | Visibility::Normal,
            ..
        } => Some(author),
        _ => None,
    }
}

/// What Discord and the owner's rules say of the author of one message now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AuthorStanding {
    /// A human's message; the author as every role they hold judges them.
    Shown {
        author: DiscordId,
        /// The author's display name and the start of the message, for the owner's screen only.
        name: Option<String>,
        excerpt: Option<String>,
        visibility: Visibility,
        /// Whether the roles of the author were looked up. When they were not, the judgement is the
        /// one of an author whose roles may include any role the owner has a rule for.
        resolved: bool,
    },
    /// Not a message of a human the rules allow: a bot, the bot itself, a system message, an author
    /// the rules hide, or no such message any more.
    Hidden,
    /// Nothing could be established now: a failed or limited request. It says nothing of the
    /// message.
    Unknown,
}

/// [`visible_human_author`] with the whole judgement, and with whether the author's roles were
/// looked up: a failed lookup is judged as unresolved, as it always was, and says so.
pub(super) async fn human_author_standing(
    adapter: &DiscordAdapter,
    binding: &DiscordBinding,
    place: &Place,
    message: &DiscordId,
) -> AuthorStanding {
    let found = match adapter
        .fetch_message_in(place.channel(binding), message)
        .await
    {
        Ok(Some(found)) => found,
        Ok(None) => return AuthorStanding::Hidden,
        Err(_) => return AuthorStanding::Unknown,
    };
    let detected = &found.detected;
    if detected.kind != AuthorKind::Human || detected.author == binding.bot_user_id {
        return AuthorStanding::Hidden;
    }
    let (decision, resolved) = if binding.requires_role_resolution(&detected.author) {
        match adapter.member_roles(&detected.author).await {
            Ok(roles) => (
                current_visibility(binding, &detected.author, roles.resolution()),
                true,
            ),
            Err(_) => (
                current_visibility(binding, &detected.author, RoleResolution::Unresolved),
                false,
            ),
        }
    } else {
        (
            current_visibility(binding, &detected.author, RoleResolution::Resolved(&[])),
            true,
        )
    };
    AuthorStanding::Shown {
        author: detected.author.clone(),
        name: found.author_name.clone(),
        excerpt: adapter.excerpt(&found.content),
        visibility: decision.visibility,
        resolved,
    }
}
