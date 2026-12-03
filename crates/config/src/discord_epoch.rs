//! The generation and the policy version a Discord connection is known by (ADR 0047 §1).
//!
//! The content of a binding can go back to an earlier value (A, then B, then A again).
//! A reference, a notice or an approval issued under the first A must stay dead then, so
//! the value they carry cannot be a function of the content. It is a counter issued by
//! the host's [`DiscordEpochLedger`] and never handed out twice: the content is only
//! compared with what the ledger last saw, and a difference moves the counter forward.
//!
//! A policy change moves the policy version only. The generation, and with it anything
//! keyed by it such as a read position or a send budget, is kept.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::types::discord::{
    ConnectionFingerprint, DiscordBinding, DiscordConfig, PolicyFingerprint,
};

macro_rules! issued_counter {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(u64);

        impl $name {
            /// A value read back from storage or from a reference. Holding one proves
            /// nothing: only the value the ledger issues now is current.
            pub const fn from_u64(value: u64) -> Self {
                Self(value)
            }

            pub const fn get(self) -> u64 {
                self.0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, concat!(stringify!($name), "({})"), self.0)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "{}", self.0)
            }
        }
    };
}

issued_counter!(
    /// Which connection (project, guild, channel, bot, intake thread, credential) this is.
    /// A new destination is a new generation; nothing pending carries over to it.
    ConnectionGeneration
);
issued_counter!(
    /// Which version of the owner's visibility and reply policy this is. A change
    /// invalidates references and approvals, not the read position or the send budget.
    PolicyVersion
);

/// What the ledger currently issues for one binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiscordEpochs {
    pub generation: ConnectionGeneration,
    pub policy: PolicyVersion,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    connection: ConnectionFingerprint,
    policy: PolicyFingerprint,
    generation: u64,
    policy_version: u64,
}

/// The persisted record of what was issued. The counters run across all channels, so a
/// value is never issued twice even when a binding moves to another channel, and a
/// channel keeps its entry when its binding is removed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordEpochLedger {
    entries: BTreeMap<String, Entry>,
    last_generation: u64,
    last_policy_version: u64,
}

impl DiscordEpochLedger {
    /// Record what `config` holds now. Returns whether anything must be saved.
    ///
    /// A new channel and a changed connection are issued a new generation and a new policy
    /// version; a changed policy only a new policy version. A counter that cannot move
    /// forward leaves the entry stale, so [`Self::epochs`] answers `None`: failing closed,
    /// never reusing a value.
    pub fn observe(&mut self, config: &DiscordConfig) -> bool {
        fn issue(counter: &mut u64) -> Option<u64> {
            let next = counter.checked_add(1)?;
            *counter = next;
            Some(next)
        }
        let Self {
            entries,
            last_generation,
            last_policy_version,
        } = self;
        let mut changed = false;
        for binding in config.bindings.values() {
            let connection = binding.connection_fingerprint();
            let policy = binding.policy_fingerprint();
            let key = binding.channel_id.as_str();
            match entries.get_mut(key) {
                Some(entry) if entry.connection == connection && entry.policy == policy => {}
                Some(entry) if entry.connection == connection => {
                    if let Some(policy_version) = issue(last_policy_version) {
                        entry.policy = policy;
                        entry.policy_version = policy_version;
                        changed = true;
                    }
                }
                found => {
                    if let (Some(generation), Some(policy_version)) =
                        (issue(last_generation), issue(last_policy_version))
                    {
                        let entry = Entry {
                            connection,
                            policy,
                            generation,
                            policy_version,
                        };
                        match found {
                            Some(existing) => *existing = entry,
                            None => {
                                entries.insert(key.to_owned(), entry);
                            }
                        }
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    /// What is issued for `binding`, only while the ledger has seen exactly its present
    /// content. A binding changed since the last [`Self::observe`] has no epochs.
    pub fn epochs(&self, binding: &DiscordBinding) -> Option<DiscordEpochs> {
        let entry = self.entries.get(binding.channel_id.as_str())?;
        (entry.connection == binding.connection_fingerprint()
            && entry.policy == binding.policy_fingerprint())
        .then_some(DiscordEpochs {
            generation: ConnectionGeneration(entry.generation),
            policy: PolicyVersion(entry.policy_version),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::types::discord::{
        DiscordCredentialKind, DiscordCredentialRef, DiscordId, DiscordRule, DiscordVisibility,
    };

    fn id(text: &str) -> DiscordId {
        DiscordId::try_from(text).expect("snowflake")
    }

    fn binding() -> DiscordBinding {
        DiscordBinding {
            enabled: true,
            project_root: "/work/project".into(),
            guild_id: id("100"),
            channel_id: id("200"),
            bot_user_id: id("300"),
            intake_thread: "thread-intake".into(),
            credential: DiscordCredentialRef {
                kind: DiscordCredentialKind::Keyring,
                service: "evorch".into(),
                account: "discord".into(),
            },
            content_disclosure_confirmed: true,
            auto_reply: true,
            users: BTreeMap::new(),
            roles: BTreeMap::new(),
        }
    }

    fn config_of(binding: &DiscordBinding) -> DiscordConfig {
        let mut config = DiscordConfig::default();
        config.bindings.insert("main".into(), binding.clone());
        config
    }

    fn observed(ledger: &mut DiscordEpochLedger, binding: &DiscordBinding) -> DiscordEpochs {
        ledger.observe(&config_of(binding));
        ledger.epochs(binding).expect("observed")
    }

    #[test]
    fn a_policy_change_moves_only_the_policy_version() {
        let mut ledger = DiscordEpochLedger::default();
        let first = observed(&mut ledger, &binding());
        let mut edited = binding();
        edited.auto_reply = false;
        let second = observed(&mut ledger, &edited);
        assert_eq!(first.generation, second.generation);
        assert_ne!(first.policy, second.policy);
        let mut rule = binding();
        rule.users.insert(
            id("7"),
            DiscordRule {
                visibility: DiscordVisibility::Blocked,
                ..Default::default()
            },
        );
        let third = observed(&mut ledger, &rule);
        assert_eq!(first.generation, third.generation);
        assert_ne!(second.policy, third.policy);
    }

    #[test]
    fn a_changed_destination_issues_a_new_generation() {
        let mut ledger = DiscordEpochLedger::default();
        let first = observed(&mut ledger, &binding());
        for edit in [
            (|b: &mut DiscordBinding| b.guild_id = id("101")) as fn(&mut DiscordBinding),
            |b| b.bot_user_id = id("301"),
            |b| b.intake_thread = "thread-other".into(),
            |b| b.project_root = "/work/other".into(),
            |b| b.credential.account = "other".into(),
        ] {
            let mut moved = binding();
            edit(&mut moved);
            let mut fresh = ledger.clone();
            let next = observed(&mut fresh, &moved);
            assert_ne!(first.generation, next.generation);
            assert_ne!(first.policy, next.policy);
        }
    }

    #[test]
    fn a_value_never_comes_back_after_the_content_goes_a_b_a() {
        let mut ledger = DiscordEpochLedger::default();
        let a = binding();
        let first = observed(&mut ledger, &a);
        let mut b = binding();
        b.auto_reply = false;
        let second = observed(&mut ledger, &b);
        let again = observed(&mut ledger, &a);
        assert_eq!(first.generation, again.generation);
        assert_ne!(first.policy, again.policy);
        assert_ne!(second.policy, again.policy);

        let mut moved = binding();
        moved.intake_thread = "thread-other".into();
        let elsewhere = observed(&mut ledger, &moved);
        let back = observed(&mut ledger, &a);
        assert_ne!(first.generation, back.generation);
        assert_ne!(elsewhere.generation, back.generation);
        assert!(back.generation > elsewhere.generation);
    }

    #[test]
    fn a_value_is_never_issued_twice_even_to_another_channel() {
        let mut ledger = DiscordEpochLedger::default();
        let first = observed(&mut ledger, &binding());
        let mut moved = binding();
        moved.channel_id = id("999");
        let elsewhere = observed(&mut ledger, &moved);
        assert_ne!(first.generation, elsewhere.generation);
        assert_ne!(first.policy, elsewhere.policy);
        let mut other_policy = moved.clone();
        other_policy.auto_reply = false;
        let edited = observed(&mut ledger, &other_policy);
        assert_eq!(elsewhere.generation, edited.generation);
        assert!(edited.policy > elsewhere.policy);
    }

    #[test]
    fn an_unobserved_change_has_no_epochs_and_a_removed_binding_keeps_its_counters() {
        let mut ledger = DiscordEpochLedger::default();
        let first = observed(&mut ledger, &binding());
        let mut edited = binding();
        edited.auto_reply = false;
        assert_eq!(ledger.epochs(&edited), None);
        assert!(!ledger.observe(&DiscordConfig::default()));
        let mut moved = binding();
        moved.intake_thread = "thread-other".into();
        observed(&mut ledger, &moved);
        ledger.observe(&DiscordConfig::default());
        let back = observed(&mut ledger, &binding());
        assert!(back.generation > first.generation);
    }

    #[test]
    fn observing_the_same_content_changes_nothing_and_the_ledger_round_trips() {
        let mut ledger = DiscordEpochLedger::default();
        assert!(ledger.observe(&config_of(&binding())));
        assert!(!ledger.observe(&config_of(&binding())));
        let text = serde_json::to_string(&ledger).unwrap();
        let read: DiscordEpochLedger = serde_json::from_str(&text).unwrap();
        assert_eq!(read, ledger);
        assert!(serde_json::from_str::<DiscordEpochLedger>(r#"{"entries":{},"x":1}"#).is_err());
    }
}
