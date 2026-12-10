//! The generations and the policy version a Discord intake and its sources are known by
//! (ADR 0047 §1, ADR 0049 §1).
//!
//! The content of a binding can go back to an earlier value (A, then B, then A again).
//! A reference, a notice or an approval issued under the first A must stay dead then, so
//! the value they carry cannot be a function of the content. It is a counter issued by
//! the host's [`DiscordEpochLedger`] and never handed out twice: the content is only
//! compared with what the ledger last saw, and a difference moves the counter forward.
//!
//! Two things are numbered apart:
//! * a **source** (a guild channel the intake watches) has a [`ConnectionGeneration`] and a
//!   [`PolicyVersion`]. A new destination is a new generation; a policy change moves the
//!   policy version only and keeps the generation, and with it the read position and the
//!   send budget.
//! * the **intake** (the project, its evorch thread, the bot and the credential) has an
//!   [`IntakeGeneration`]. A running intake conversation is bound to it, so a source that
//!   comes or goes never makes the conversation stale; another bot or credential does.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::types::discord::{
    ConnectionFingerprint, DiscordBinding, DiscordConfig, IntakeFingerprint, PolicyFingerprint,
};

/// The layout of the persisted ledger. A file of another layout is not read.
pub const LEDGER_FORMAT: u32 = 2;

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
    /// Which connection of one source (guild, channel, bot, intake thread, credential) this
    /// is. A new destination is a new generation; nothing pending carries over to it.
    ConnectionGeneration
);
issued_counter!(
    /// Which version of the owner's visibility and reply policy this is. A change
    /// invalidates references and approvals, not the read position or the send budget.
    PolicyVersion
);

/// Which intake an intake conversation was started for: the ledger's `era` and a counter
/// within it. The era is drawn when a ledger is created, so a ledger that is lost and made
/// again can never issue a value an earlier ledger handed to a saved conversation.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IntakeGeneration {
    era: u64,
    counter: u64,
}

impl IntakeGeneration {
    /// What a saved conversation of an earlier layout reads as. No ledger issues it, so it
    /// is never current.
    pub const LEGACY: Self = Self { era: 0, counter: 0 };

    pub const fn new(era: u64, counter: u64) -> Self {
        Self { era, counter }
    }

    pub const fn is_legacy(self) -> bool {
        self.counter == 0
    }

    fn parse(text: &str) -> Option<Self> {
        let rest = text.strip_prefix('i')?;
        let (era, counter) = rest.split_once('-')?;
        if era.len() != 16 || counter.is_empty() || counter.starts_with('0') {
            return None;
        }
        Some(Self {
            era: u64::from_str_radix(era, 16).ok().filter(|era| *era != 0)?,
            counter: counter.parse().ok()?,
        })
    }
}

impl fmt::Display for IntakeGeneration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "i{:016x}-{}", self.era, self.counter)
    }
}

impl fmt::Debug for IntakeGeneration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "IntakeGeneration({self})")
    }
}

impl Serialize for IntakeGeneration {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for IntakeGeneration {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| serde::de::Error::custom("not an intake generation"))
    }
}

/// Reads the intake generation a saved conversation carries. What an earlier layout wrote (a
/// bare number) or anything else that is not an intake generation reads as
/// [`IntakeGeneration::LEGACY`]: the conversation stays one that claims intake authority it
/// no longer holds, and it never fails the restore of whatever sits beside it.
///
/// # Errors
/// Only the underlying deserializer's own failure.
pub fn deserialize_saved_intake<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<IntakeGeneration>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(None);
    }
    Ok(Some(
        serde_json::from_value(value).unwrap_or(IntakeGeneration::LEGACY),
    ))
}

/// What the ledger currently issues for one source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiscordEpochs {
    pub generation: ConnectionGeneration,
    pub policy: PolicyVersion,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceEntry {
    connection: ConnectionFingerprint,
    policy: PolicyFingerprint,
    generation: u64,
    policy_version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IntakeEntry {
    fingerprint: IntakeFingerprint,
    generation: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerWire {
    format: u32,
    era: u64,
    sources: BTreeMap<String, SourceEntry>,
    intakes: BTreeMap<String, IntakeEntry>,
    last_generation: u64,
    last_policy_version: u64,
    last_intake_generation: u64,
    recovered_floor: u64,
}

/// The ledger is not of the layout this build reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerLayoutMismatch;

impl fmt::Display for LedgerLayoutMismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the Discord ledger is not of the layout this build reads")
    }
}

impl TryFrom<LedgerWire> for DiscordEpochLedger {
    type Error = LedgerLayoutMismatch;

    fn try_from(wire: LedgerWire) -> Result<Self, Self::Error> {
        if wire.format != LEDGER_FORMAT || wire.era == 0 {
            return Err(LedgerLayoutMismatch);
        }
        Ok(Self {
            format: wire.format,
            era: wire.era,
            sources: wire.sources,
            intakes: wire.intakes,
            last_generation: wire.last_generation,
            last_policy_version: wire.last_policy_version,
            last_intake_generation: wire.last_intake_generation,
            recovered_floor: wire.recovered_floor,
        })
    }
}

/// The persisted record of what was issued. It has a row for each channel and each intake of
/// the last observed configuration. The counters run across all rows and survive the removal
/// of any row, so a value is never issued twice, not even to a source that moves to another
/// intake or is removed and registered again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "LedgerWire")]
pub struct DiscordEpochLedger {
    format: u32,
    era: u64,
    sources: BTreeMap<String, SourceEntry>,
    intakes: BTreeMap<String, IntakeEntry>,
    last_generation: u64,
    last_policy_version: u64,
    last_intake_generation: u64,
    /// Rows of storage at or below this generation were written before this ledger had the
    /// record of what they stood for: a source whose position is still stored under one of
    /// them lost it, and the host says so. Zero for a ledger that never lost anything.
    recovered_floor: u64,
}

impl Default for DiscordEpochLedger {
    fn default() -> Self {
        Self::new(1)
    }
}

impl DiscordEpochLedger {
    /// A ledger that has issued nothing. `era` must differ from every earlier ledger's; the
    /// host draws it at random. Zero is not an era and is taken as one.
    pub fn new(era: u64) -> Self {
        Self {
            format: LEDGER_FORMAT,
            era: era.max(1),
            sources: BTreeMap::new(),
            intakes: BTreeMap::new(),
            last_generation: 0,
            last_policy_version: 0,
            last_intake_generation: 0,
            recovered_floor: 0,
        }
    }

    /// A ledger made again after the earlier one was lost, while storage still holds rows of
    /// generation up to `generation` and policy versions up to `policy`. Nothing at or below
    /// those is issued again, and what storage holds under them is marked as having lost its
    /// record.
    pub fn after_loss(era: u64, generation: u64, policy: u64) -> Self {
        let mut ledger = Self::new(era);
        ledger.last_generation = generation;
        ledger.last_policy_version = policy;
        ledger.recovered_floor = generation;
        ledger
    }

    /// Whether storage holds a generation or a policy version this ledger has not issued:
    /// the ledger is older than the rows, so no value it issues could be trusted.
    pub fn behind(&self, generation: u64, policy: u64) -> bool {
        self.last_generation < generation || self.last_policy_version < policy
    }

    /// The highest connection generation this ledger has issued. A source registered after
    /// this was read is issued a generation above it.
    pub const fn issued_through(&self) -> u64 {
        self.last_generation
    }

    pub const fn recovered_floor(&self) -> u64 {
        self.recovered_floor
    }

    /// Every source the last observed configuration held, as `(channel, generation, policy
    /// version)`: enabled or not, resolvable or not. A source missing from here was removed from
    /// the configuration; one that is only unavailable at the moment is still listed.
    pub fn sources(&self) -> Vec<(String, u64, u64)> {
        self.sources
            .iter()
            .map(|(channel, entry)| (channel.clone(), entry.generation, entry.policy_version))
            .collect()
    }

    /// Record the whole effective configuration (user main file and included files, merged and
    /// validated). Returns whether anything must be saved.
    ///
    /// The ledger then holds exactly the channels and the intakes `config` holds: a binding
    /// that is gone loses its row, and saving that removal is part of what makes a later
    /// re-registration a new connection. A new or re-registered channel and a changed
    /// connection are issued a new generation and a new policy version; a changed policy only
    /// a new policy version; identical content nothing. An intake is issued a generation when
    /// it is new or its bot or credential changed, whatever happens to its sources. All
    /// counters only ever move forward and are kept across removals, so no value is issued
    /// twice. A counter that cannot move forward drops the row, so [`Self::epochs`] and
    /// [`Self::intake_generation`] answer `None`: failing closed, never rewinding.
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
            sources,
            intakes,
            last_generation,
            last_policy_version,
            last_intake_generation,
            ..
        } = self;
        let present: BTreeSet<&str> = config
            .bindings
            .values()
            .map(|binding| binding.channel_id.as_str())
            .collect();
        let rows = sources.len();
        sources.retain(|channel, _| present.contains(channel.as_str()));
        let mut changed = sources.len() != rows;
        let slots: BTreeSet<String> = config
            .bindings
            .values()
            .map(DiscordBinding::intake_slot)
            .collect();
        let rows = intakes.len();
        intakes.retain(|slot, _| slots.contains(slot));
        changed |= intakes.len() != rows;
        for binding in config.bindings.values() {
            let slot = binding.intake_slot();
            let fingerprint = binding.intake_fingerprint();
            if intakes
                .get(&slot)
                .is_none_or(|entry| entry.fingerprint != fingerprint)
            {
                changed = true;
                match issue(last_intake_generation) {
                    Some(generation) => {
                        intakes.insert(
                            slot,
                            IntakeEntry {
                                fingerprint,
                                generation,
                            },
                        );
                    }
                    None => {
                        intakes.remove(&slot);
                    }
                }
            }
            let connection = binding.connection_fingerprint();
            let policy = binding.policy_fingerprint();
            let key = binding.channel_id.as_str();
            let new_connection = match sources.get(key) {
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
                        sources.insert(
                            key.to_owned(),
                            SourceEntry {
                                connection,
                                policy,
                                generation,
                                policy_version,
                            },
                        );
                    }
                    _ => {
                        sources.remove(key);
                    }
                }
            } else if let Some(policy_version) = issue(last_policy_version) {
                if let Some(entry) = sources.get_mut(key) {
                    entry.policy = policy;
                    entry.policy_version = policy_version;
                }
            } else {
                sources.remove(key);
            }
        }
        changed
    }

    /// What is issued for the source `binding` names, only while the ledger has seen exactly
    /// its present content. A binding changed since the last [`Self::observe`] has no epochs.
    pub fn epochs(&self, binding: &DiscordBinding) -> Option<DiscordEpochs> {
        let entry = self.sources.get(binding.channel_id.as_str())?;
        (entry.connection == binding.connection_fingerprint()
            && entry.policy == binding.policy_fingerprint())
        .then_some(DiscordEpochs {
            generation: ConnectionGeneration(entry.generation),
            policy: PolicyVersion(entry.policy_version),
        })
    }

    /// What is issued for the intake `binding` belongs to, only while the ledger has seen
    /// exactly its present identity (project, thread, bot, credential).
    pub fn intake_generation(&self, binding: &DiscordBinding) -> Option<IntakeGeneration> {
        let entry = self.intakes.get(&binding.intake_slot())?;
        (entry.fingerprint == binding.intake_fingerprint())
            .then_some(IntakeGeneration::new(self.era, entry.generation))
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
            discover_public_threads: false,
            thread_auto_reply: false,
            lead_thread: None,
            quarantine_role_id: None,
            users: BTreeMap::new(),
            roles: BTreeMap::new(),
        }
    }

    /// Another source of the same intake: its own guild and channel, everything else shared.
    fn sibling(channel: &str) -> DiscordBinding {
        let mut other = binding();
        other.guild_id = id("101");
        other.channel_id = id(channel);
        other
    }

    fn config_of(binding: &DiscordBinding) -> DiscordConfig {
        let mut config = DiscordConfig::default();
        config.bindings.insert("main".into(), binding.clone());
        config
    }

    fn config_with(bindings: &[(&str, &DiscordBinding)]) -> DiscordConfig {
        let mut config = DiscordConfig::default();
        for (name, binding) in bindings {
            config.bindings.insert((*name).into(), (*binding).clone());
        }
        config
    }

    fn observed(ledger: &mut DiscordEpochLedger, binding: &DiscordBinding) -> DiscordEpochs {
        ledger.observe(&config_of(binding));
        ledger.epochs(binding).expect("observed")
    }

    fn reopened(ledger: &DiscordEpochLedger) -> DiscordEpochLedger {
        serde_json::from_str(&serde_json::to_string(ledger).unwrap()).unwrap()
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
        let first_intake = ledger.intake_generation(&binding()).unwrap();
        // The removal itself must be saved, or a reopened ledger would still hold the row.
        assert!(ledger.observe(&DiscordConfig::default()));
        assert_eq!(ledger.epochs(&binding()), None);
        assert_eq!(ledger.intake_generation(&binding()), None);
        assert!(!ledger.observe(&DiscordConfig::default()));
        let mut ledger = reopened(&ledger);
        assert_eq!(ledger.epochs(&binding()), None);
        let back = observed(&mut ledger, &binding());
        assert!(back.generation > first.generation);
        assert!(back.policy > first.policy);
        assert_ne!(ledger.intake_generation(&binding()).unwrap(), first_intake);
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
        let c_intake = ledger.intake_generation(&c).unwrap();
        ledger.observe(&config_with(&[("c", &c)]));
        let mut ledger = reopened(&ledger);
        assert_eq!(ledger.epochs(&a), None);
        assert_eq!(ledger.epochs(&c), Some(c_first));
        ledger.observe(&config_with(&[("a", &a), ("c", &c)]));
        let a_back = ledger.epochs(&a).unwrap();
        assert!(a_back.generation > c_first.generation && a_back.generation > a_first.generation);
        assert_eq!(ledger.epochs(&c), Some(c_first));
        assert_eq!(ledger.intake_generation(&c), Some(c_intake));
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
        let mut extra: serde_json::Value = serde_json::from_str(&text).unwrap();
        extra["x"] = serde_json::json!(1);
        assert!(serde_json::from_value::<DiscordEpochLedger>(extra).is_err());
    }

    #[test]
    fn a_source_that_comes_or_goes_changes_nothing_of_another_source_or_the_intake() {
        let mut ledger = DiscordEpochLedger::default();
        let a = binding();
        let b = sibling("201");
        ledger.observe(&config_of(&a));
        let (a_epochs, intake) = (
            ledger.epochs(&a).unwrap(),
            ledger.intake_generation(&a).unwrap(),
        );

        // B is added: A keeps its generation, its policy version and the intake's.
        assert!(ledger.observe(&config_with(&[("a", &a), ("b", &b)])));
        assert_eq!(ledger.epochs(&a), Some(a_epochs));
        assert_eq!(ledger.intake_generation(&a), Some(intake));
        assert_eq!(ledger.intake_generation(&b), Some(intake));
        let b_epochs = ledger.epochs(&b).unwrap();
        assert!(b_epochs.generation > a_epochs.generation);
        assert!(b_epochs.policy > a_epochs.policy);

        // B's policy changes: only B's policy version moves.
        let mut stricter = b.clone();
        stricter.auto_reply = false;
        ledger.observe(&config_with(&[("a", &a), ("b", &stricter)]));
        assert_eq!(ledger.epochs(&a), Some(a_epochs));
        assert_eq!(ledger.intake_generation(&a), Some(intake));
        assert_eq!(
            ledger.epochs(&stricter).unwrap().generation,
            b_epochs.generation
        );

        // B is removed: A is still the same, and B registers again as a new connection.
        assert!(ledger.observe(&config_with(&[("a", &a)])));
        assert_eq!(ledger.epochs(&a), Some(a_epochs));
        assert_eq!(ledger.intake_generation(&a), Some(intake));
        assert_eq!(ledger.epochs(&b), None);
        ledger.observe(&config_with(&[("a", &a), ("b", &b)]));
        assert!(ledger.epochs(&b).unwrap().generation > b_epochs.generation);
        assert_eq!(ledger.epochs(&a), Some(a_epochs));
    }

    #[test]
    fn the_intake_generation_moves_with_the_bot_the_credential_or_the_thread_only() {
        let mut ledger = DiscordEpochLedger::default();
        let first = {
            ledger.observe(&config_of(&binding()));
            ledger.intake_generation(&binding()).unwrap()
        };
        let mut policy = binding();
        policy.auto_reply = false;
        ledger.observe(&config_of(&policy));
        assert_eq!(ledger.intake_generation(&policy), Some(first));
        let mut channel = binding();
        channel.channel_id = id("999");
        ledger.observe(&config_of(&channel));
        assert_eq!(ledger.intake_generation(&channel), Some(first));

        for edit in [
            (|b: &mut DiscordBinding| b.bot_user_id = id("301")) as fn(&mut DiscordBinding),
            |b| b.credential.account = "other".into(),
            |b| b.intake_thread = "thread-other".into(),
            |b| b.project_root = "/work/other".into(),
        ] {
            let mut moved = binding();
            edit(&mut moved);
            let mut fresh = ledger.clone();
            fresh.observe(&config_of(&moved));
            let next = fresh.intake_generation(&moved).unwrap();
            assert_ne!(next, first);
            assert!(next > first);
        }
    }

    #[test]
    fn a_ledger_made_again_never_issues_what_an_earlier_one_did() {
        let mut earlier = DiscordEpochLedger::new(0x1111);
        earlier.observe(&config_of(&binding()));
        let (epochs, intake) = (
            earlier.epochs(&binding()).unwrap(),
            earlier.intake_generation(&binding()).unwrap(),
        );
        let mut again =
            DiscordEpochLedger::after_loss(0x2222, epochs.generation.get(), epochs.policy.get());
        assert_eq!(again.recovered_floor(), epochs.generation.get());
        again.observe(&config_of(&binding()));
        let next = again.epochs(&binding()).unwrap();
        assert!(next.generation > epochs.generation);
        assert!(next.policy > epochs.policy);
        let intake_again = again.intake_generation(&binding()).unwrap();
        assert_ne!(intake_again, intake);
        assert!(!intake_again.is_legacy());
        assert!(again.behind(epochs.generation.get() + 10, 0));
        assert!(!again.behind(next.generation.get(), next.policy.get()));
    }

    #[test]
    fn a_ledger_of_another_layout_or_a_stray_intake_generation_is_not_read() {
        let old = r#"{"entries":{},"last_generation":3,"last_policy_version":3}"#;
        assert!(serde_json::from_str::<DiscordEpochLedger>(old).is_err());
        let mut ledger = DiscordEpochLedger::default();
        ledger.observe(&config_of(&binding()));
        let mut wire: serde_json::Value = serde_json::to_value(&ledger).unwrap();
        wire["format"] = serde_json::json!(LEDGER_FORMAT + 1);
        assert!(serde_json::from_value::<DiscordEpochLedger>(wire).is_err());

        let issued = ledger.intake_generation(&binding()).unwrap();
        let text = serde_json::to_string(&issued).unwrap();
        assert_eq!(
            serde_json::from_str::<IntakeGeneration>(&text).unwrap(),
            issued
        );
        for stray in ["5", "\"5\"", "\"i0-1\"", "\"i0000000000000001-0\"", "\"\""] {
            assert!(
                serde_json::from_str::<IntakeGeneration>(stray).is_err(),
                "{stray}"
            );
        }
        assert!(IntakeGeneration::LEGACY.is_legacy());
        assert!(!issued.is_legacy());
    }
}
