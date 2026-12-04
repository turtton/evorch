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

use std::collections::{BTreeMap, BTreeSet};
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

/// The persisted record of what was issued. It has a row for each channel of the last
/// observed configuration. The two counters run across all channels and survive the removal
/// of any row, so a value is never issued twice, not even to a binding that moves to
/// another channel or is removed and registered again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordEpochLedger {
    entries: BTreeMap<String, Entry>,
    last_generation: u64,
    last_policy_version: u64,
}

impl DiscordEpochLedger {
    /// Record the whole effective configuration (user main file and included files, merged and
    /// validated). Returns whether anything must be saved.
    ///
    /// The ledger then holds exactly the channels `config` holds: a binding that is gone
    /// loses its row, and saving that removal is part of what makes a later re-registration
    /// a new connection. A new or re-registered channel and a changed connection are issued
    /// a new generation and a new policy version; a changed policy only a new policy
    /// version; identical content nothing. Both counters only ever move forward and are kept
    /// across removals, so no value is issued twice. A counter that cannot move forward
    /// drops the row, so [`Self::epochs`] answers `None`: failing closed, never rewinding.
    ///
    /// What this guarantees is the sequence of effective configurations that were saved
    /// and observed. A state that was edited and edited back without ever being observed
    /// (for example by hand while evorch was stopped) leaves no trace to detect.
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
        let present: BTreeSet<&str> = config
            .bindings
            .values()
            .map(|binding| binding.channel_id.as_str())
            .collect();
        let rows = entries.len();
        entries.retain(|channel, _| present.contains(channel.as_str()));
        let mut changed = entries.len() != rows;
        for binding in config.bindings.values() {
            let connection = binding.connection_fingerprint();
            let policy = binding.policy_fingerprint();
            let key = binding.channel_id.as_str();
            let new_connection = match entries.get(key) {
                Some(entry) if entry.connection == connection && entry.policy == policy => {
                    continue;
                }
                Some(entry) => entry.connection != connection,
                None => true,
            };
            changed = true;
            if new_connection {
                match (issue(last_generation), issue(last_policy_version)) {
                    (Some(generation), Some(policy_version)) => {
                        entries.insert(
                            key.to_owned(),
                            Entry {
                                connection,
                                policy,
                                generation,
                                policy_version,
                            },
                        );
                    }
                    _ => {
                        entries.remove(key);
                    }
                }
            } else if let Some(policy_version) = issue(last_policy_version) {
                if let Some(entry) = entries.get_mut(key) {
                    entry.policy = policy;
                    entry.policy_version = policy_version;
                }
            } else {
                entries.remove(key);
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

    fn reopened(ledger: &DiscordEpochLedger) -> DiscordEpochLedger {
        serde_json::from_str(&serde_json::to_string(ledger).unwrap()).unwrap()
    }

    fn config_with(bindings: &[(&str, &DiscordBinding)]) -> DiscordConfig {
        let mut config = DiscordConfig::default();
        for (name, binding) in bindings {
            config.bindings.insert((*name).into(), (*binding).clone());
        }
        config
    }

    #[test]
    fn an_unobserved_change_has_no_epochs() {
        let mut ledger = DiscordEpochLedger::default();
        observed(&mut ledger, &binding());
        let mut edited = binding();
        edited.auto_reply = false;
        assert_eq!(ledger.epochs(&edited), None);
    }

    #[test]
    fn a_removed_binding_loses_its_row_and_registers_again_as_a_new_connection() {
        let mut ledger = DiscordEpochLedger::default();
        let first = observed(&mut ledger, &binding());
        // The removal itself must be saved, or a reopened ledger would still hold the row.
        assert!(ledger.observe(&DiscordConfig::default()));
        assert_eq!(ledger.epochs(&binding()), None);
        assert!(!ledger.observe(&DiscordConfig::default()));
        let mut ledger = reopened(&ledger);
        assert_eq!(ledger.epochs(&binding()), None);
        let back = observed(&mut ledger, &binding());
        assert!(back.generation > first.generation);
        assert!(back.policy > first.policy);
    }

    #[test]
    fn a_binding_on_another_channel_and_back_is_a_new_connection() {
        let mut ledger = DiscordEpochLedger::default();
        let first = observed(&mut ledger, &binding());
        let mut elsewhere = binding();
        elsewhere.channel_id = id("999");
        let between = observed(&mut ledger, &elsewhere);
        assert_eq!(ledger.epochs(&binding()), None);
        let mut ledger = reopened(&ledger);
        let back = observed(&mut ledger, &binding());
        assert!(back.generation > between.generation);
        assert!(back.policy > between.policy);
        assert_ne!(back.generation, first.generation);
        assert_ne!(back.policy, first.policy);
    }

    #[test]
    fn a_policy_only_round_trip_keeps_the_connection_but_never_the_old_policy_version() {
        let mut ledger = DiscordEpochLedger::default();
        let a = binding();
        let mut b = binding();
        b.auto_reply = false;
        let first = observed(&mut ledger, &a);
        let second = observed(&mut ledger, &b);
        let mut ledger = reopened(&ledger);
        let third = observed(&mut ledger, &a);
        assert_eq!(first.generation, second.generation);
        assert_eq!(second.generation, third.generation);
        assert!(first.policy < second.policy && second.policy < third.policy);
        // Observing again, even after a reopen, issues nothing.
        let mut ledger = reopened(&ledger);
        assert!(!ledger.observe(&config_of(&a)));
        assert_eq!(ledger.epochs(&a), Some(third));
    }

    #[test]
    fn an_unrelated_binding_keeps_its_values_while_another_is_removed_and_registered_again() {
        let mut ledger = DiscordEpochLedger::default();
        let a = binding();
        let mut c = binding();
        c.channel_id = id("400");
        c.intake_thread = "thread-c".into();
        c.project_root = "/work/other".into();
        ledger.observe(&config_with(&[("a", &a), ("c", &c)]));
        let (a_first, c_first) = (ledger.epochs(&a).unwrap(), ledger.epochs(&c).unwrap());
        ledger.observe(&config_with(&[("c", &c)]));
        let mut ledger = reopened(&ledger);
        assert_eq!(ledger.epochs(&a), None);
        assert_eq!(ledger.epochs(&c), Some(c_first));
        ledger.observe(&config_with(&[("a", &a), ("c", &c)]));
        let a_back = ledger.epochs(&a).unwrap();
        assert!(a_back.generation > c_first.generation && a_back.generation > a_first.generation);
        assert_eq!(ledger.epochs(&c), Some(c_first));
    }

    #[test]
    fn a_counter_that_cannot_move_forward_drops_the_row_instead_of_rewinding() {
        let mut ledger = DiscordEpochLedger::default();
        let a = binding();
        observed(&mut ledger, &a);
        let mut worn: serde_json::Value = serde_json::to_value(&ledger).unwrap();
        worn["last_policy_version"] = serde_json::json!(u64::MAX);
        let mut ledger: DiscordEpochLedger = serde_json::from_value(worn).unwrap();
        let mut b = binding();
        b.auto_reply = false;
        assert!(ledger.observe(&config_of(&b)));
        assert_eq!(ledger.epochs(&b), None);
        assert_eq!(ledger.epochs(&a), None);
        assert_eq!(ledger.last_policy_version, u64::MAX);
        // Nothing is issued once the counter is exhausted.
        assert!(ledger.observe(&config_of(&a)));
        assert_eq!(ledger.epochs(&a), None);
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
