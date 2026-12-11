//! What the owner's screen calls the places of a connection (ADR 0049 §3, mocks ⑤ and ⑦).
//!
//! Names are display only. They are seen in answers the core asks Discord for anyway (the check of a
//! connection, the listing of a channel's threads and the look at a message about to be answered),
//! kept in memory, bounded, and gone with the core: nothing here is stored, and no name is looked up
//! for its own sake. A name is never read by a judgement, a reference, a permission, a digest or an
//! agent's notice, read or tool result; the owner's screen alone asks for them, by ID the owner's own
//! configuration names.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use config::DiscordId;

use super::adapter::{NAME_SCALARS, Observed, ObservedRole};

/// The most names of each kind kept; the oldest are forgotten first.
const MAX_NAMES: usize = 512;
/// The most guilds whose roles are kept.
const MAX_ROLE_GUILDS: usize = 32;

/// A name cut and cleaned for the owner's screen. `None` when nothing is left of it.
#[must_use]
pub fn clean(text: &str) -> Option<String> {
    let mut label = String::new();
    let mut blank = true;
    for scalar in text.chars() {
        if is_invisible(scalar) {
            continue;
        }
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
    let label: String = label.trim_end().chars().take(NAME_SCALARS).collect();
    (!label.is_empty()).then_some(label)
}

/// Characters that draw nothing but reorder or hide the text around them.
fn is_invisible(scalar: char) -> bool {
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

#[derive(Default)]
struct Bounded {
    values: HashMap<String, String>,
    order: VecDeque<String>,
}

impl Bounded {
    fn put(&mut self, key: &DiscordId, name: String) {
        let key = key.to_string();
        if self.values.insert(key.clone(), name).is_none() {
            self.order.push_back(key);
            while self.order.len() > MAX_NAMES {
                if let Some(oldest) = self.order.pop_front() {
                    self.values.remove(&oldest);
                }
            }
        }
    }

    fn get(&self, key: &DiscordId) -> Option<String> {
        self.values.get(key.as_str()).cloned()
    }
}

#[derive(Default)]
struct Book {
    guilds: Bounded,
    channels: Bounded,
    threads: Bounded,
    authors: Bounded,
    roles: HashMap<String, Vec<ObservedRole>>,
    role_order: VecDeque<String>,
}

/// The names the core has seen since it started.
#[derive(Default)]
pub struct NameBook {
    book: Mutex<Book>,
}

impl NameBook {
    fn book(&self) -> std::sync::MutexGuard<'_, Book> {
        self.book
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// What a successful check of the connection of `channel` in `guild` showed.
    pub fn record_connection(&self, guild: &DiscordId, channel: &DiscordId, seen: &Observed) {
        let mut book = self.book();
        if let Some(name) = &seen.guild_name {
            book.guilds.put(guild, name.clone());
        }
        if let Some(name) = &seen.channel_name {
            book.channels.put(channel, name.clone());
        }
        let key = guild.to_string();
        if book.roles.insert(key.clone(), seen.roles.clone()).is_none() {
            book.role_order.push_back(key);
            while book.role_order.len() > MAX_ROLE_GUILDS {
                if let Some(oldest) = book.role_order.pop_front() {
                    book.roles.remove(&oldest);
                }
            }
        }
    }

    /// The title of a public thread the owner's rules let the agent see.
    pub fn record_thread(&self, thread: &DiscordId, title: &str) {
        if let Some(name) = clean(title) {
            self.book().threads.put(thread, name);
        }
    }

    #[must_use]
    pub fn guild(&self, guild: &DiscordId) -> Option<String> {
        self.book().guilds.get(guild)
    }

    #[must_use]
    pub fn channel(&self, channel: &DiscordId) -> Option<String> {
        self.book().channels.get(channel)
    }

    #[must_use]
    pub fn thread(&self, thread: &DiscordId) -> Option<String> {
        self.book().threads.get(thread)
    }

    /// The display name of an author the owner's rules let the agent see, when a message of theirs
    /// was judged `normal` (a candidate was proposed). Never recorded for a hidden or quiet author.
    pub fn record_author(&self, author: &DiscordId, name: &str) {
        if let Some(name) = clean(name) {
            self.book().authors.put(author, name);
        }
    }

    #[must_use]
    pub fn author(&self, author: &DiscordId) -> Option<String> {
        self.book().authors.get(author)
    }

    /// The ordinary roles of `guild` as its last check saw them, highest first.
    #[must_use]
    pub fn roles(&self, guild: &DiscordId) -> Vec<ObservedRole> {
        self.book()
            .roles
            .get(guild.as_str())
            .cloned()
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(text: &str) -> DiscordId {
        DiscordId::try_from(text).unwrap()
    }

    #[test]
    fn a_name_loses_control_and_hiding_characters_and_is_cut() {
        assert_eq!(
            clean("  a\u{0}b\n\tc\u{202e}d  ").as_deref(),
            Some("a b cd")
        );
        assert_eq!(clean("\u{200b}\n").as_deref(), None);
        assert_eq!(
            clean(&"x".repeat(500)).unwrap().chars().count(),
            NAME_SCALARS
        );
    }

    #[test]
    fn the_oldest_names_are_forgotten_beyond_the_bound() {
        let names = NameBook::default();
        for n in 1..=(MAX_NAMES as u64 + 5) {
            names.record_thread(&id(&n.to_string()), &format!("t{n}"));
        }
        assert_eq!(names.thread(&id("1")), None);
        assert_eq!(
            names
                .thread(&id(&(MAX_NAMES as u64 + 5).to_string()))
                .as_deref(),
            Some(&*format!("t{}", MAX_NAMES + 5))
        );
    }
}
