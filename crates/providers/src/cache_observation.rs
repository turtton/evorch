//! Input-side prompt-cache diagnosis for Agent requests. Observation only.
//!
//! One [`AgentCacheObservation`] is owned by one run's loop. It keeps the fingerprints of the
//! last Agent attempt that *started sending* (not the last that completed), the boundary marks
//! the runtime recorded since, and classifies each next attempt when it starts. It reads the
//! wire request after it is built and never changes it. Only fixed-size digests are kept,
//! never prompt text, tool arguments or the affinity key.
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use event_bus::{
    CacheBoundary, CacheIncomparableReason, CacheInputComponent, CacheInputDiagnosis,
    CacheInputOutcome,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

/// Bump when normalisation or classification changes: older snapshots become incomparable.
pub const FINGERPRINT_VERSION: u32 = 1;

type Digest = [u8; 32];

fn digest_of(value: &impl Serialize) -> Digest {
    Sha256::digest(serde_json::to_vec(value).unwrap_or_default()).into()
}

fn chain(items: &[Digest]) -> Digest {
    let mut hasher = Sha256::new();
    for item in items {
        hasher.update(item);
    }
    hasher.finalize().into()
}

fn to_hex(digest: &Digest) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Digest> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(out)
}

mod hex_digest {
    use super::{Deserialize, Deserializer, Digest, from_hex, to_hex};

    pub fn serialize<S: serde::Serializer>(digest: &Digest, out: S) -> Result<S::Ok, S::Error> {
        out.serialize_str(&to_hex(digest))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Digest, D::Error> {
        let text = String::deserialize(input)?;
        from_hex(&text).ok_or_else(|| serde::de::Error::custom("invalid digest"))
    }
}

/// Fingerprints kept for the last attempt that started sending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredInput {
    #[serde(with = "hex_digest")]
    system_root: Digest,
    system_count: usize,
    #[serde(with = "hex_digest")]
    system_items: Digest,
    #[serde(with = "hex_digest")]
    tools: Digest,
    history_count: usize,
    #[serde(with = "hex_digest")]
    history: Digest,
    #[serde(with = "hex_digest")]
    settings: Digest,
    #[serde(with = "hex_digest")]
    affinity: Digest,
}

/// The fingerprints of a request that is about to be sent. Holds per-item digests only.
#[derive(Debug, Clone)]
pub(crate) struct InputCandidate {
    system_root: Digest,
    system_items: Vec<Digest>,
    tools: Digest,
    history: Vec<Digest>,
    settings: Digest,
    affinity: Digest,
}

impl InputCandidate {
    /// Splits a serialized wire request into components. `None` for a shape this does not
    /// understand (the caller reports `UnsupportedWireShape`; nothing is guessed).
    pub(crate) fn new(request: &impl Serialize, protocol: &str) -> Option<Self> {
        let mut value = serde_json::to_value(request).ok()?;
        let root = value.as_object_mut()?;
        let Value::Array(items) = root.remove("messages").or_else(|| root.remove("input"))? else {
            return None;
        };
        root.remove("stream");
        root.remove("stream_options");
        let tools_root = root.remove("tools").unwrap_or(Value::Null);
        let system_root = (
            root.remove("instructions").unwrap_or(Value::Null),
            root.remove("system").unwrap_or(Value::Null),
        );
        let affinity = root.remove("prompt_cache_key").unwrap_or(Value::Null);
        let settings = digest_of(&*root);
        let mut system_items = Vec::new();
        let mut tool_items = Vec::new();
        let mut history = Vec::new();
        let mut position = 0usize;
        for mut item in items {
            let object = item.as_object_mut()?;
            if protocol == "anthropic-messages"
                && let Some(content) = object.get_mut("content").and_then(Value::as_array_mut)
            {
                for block in content {
                    if let Some(block) = block.as_object_mut() {
                        block.remove("cache_control");
                    }
                }
            }
            if object.get("type").and_then(Value::as_str) == Some("additional_tools") {
                tool_items.push((position, item));
                continue;
            }
            let is_system = matches!(
                object.get("role").and_then(Value::as_str),
                Some("system" | "developer")
            );
            if is_system {
                system_items.push(digest_of(&(position, &item)));
            } else {
                history.push(digest_of(&item));
            }
            position += 1;
        }
        Some(Self {
            system_root: digest_of(&system_root),
            system_items,
            tools: digest_of(&(tools_root, tool_items)),
            history,
            settings,
            affinity: digest_of(&affinity),
        })
    }

    fn stored(&self) -> StoredInput {
        StoredInput {
            system_root: self.system_root,
            system_count: self.system_items.len(),
            system_items: chain(&self.system_items),
            tools: self.tools,
            history_count: self.history.len(),
            history: chain(&self.history),
            settings: self.settings,
            affinity: self.affinity,
        }
    }

    fn changed_from(&self, old: &StoredInput) -> BTreeSet<CacheInputComponent> {
        let extends = |items: &[Digest], count: usize, digest: &Digest| {
            items
                .get(..count)
                .is_none_or(|prefix| chain(prefix) != *digest)
        };
        let mut changed = BTreeSet::new();
        if self.system_root != old.system_root
            || extends(&self.system_items, old.system_count, &old.system_items)
        {
            changed.insert(CacheInputComponent::System);
        }
        if self.tools != old.tools {
            changed.insert(CacheInputComponent::Tools);
        }
        if extends(&self.history, old.history_count, &old.history) {
            changed.insert(CacheInputComponent::History);
        }
        if self.settings != old.settings {
            changed.insert(CacheInputComponent::ModelSettings);
        }
        if self.affinity != old.affinity {
            changed.insert(CacheInputComponent::AffinityKey);
        }
        changed
    }
}

/// The request an attempt belongs to, as the diagnosis needs it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AttemptIdentity<'a> {
    pub request_id: &'a str,
    pub provider: &'a str,
    pub profile: Option<&'a str>,
    pub protocol: &'a str,
    pub model: &'a str,
    /// The full routed member, when the caller knows it.
    pub member: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SentRecord {
    request_id: String,
    provider: String,
    #[serde(default)]
    profile: Option<String>,
    protocol: String,
    model: String,
    #[serde(default)]
    member: Option<String>,
    input: StoredInput,
}

impl SentRecord {
    /// Whether `now` goes to the member the previous request went to. The full identity
    /// (speed and Daybreak included) decides when both sides know it.
    fn same_member(&self, now: &AttemptIdentity<'_>) -> bool {
        let same_target = self.provider == now.provider
            && self.profile.as_deref() == now.profile
            && self.model == now.model;
        match (self.member.as_deref(), now.member) {
            (Some(before), Some(after)) => same_target && before == after,
            _ => same_target,
        }
    }
}

/// Evidence of an intended boundary, recorded when it was committed. A set: several can
/// apply to one request and each explains only the components it owns.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheMarks {
    /// A context replacement (compaction) committed.
    #[serde(default)]
    pub compaction: bool,
    /// A model switch prepared for a role-chain member transition.
    #[serde(default)]
    pub role_chain: bool,
    /// The member the prepared switch moves to. The mark explains a request only when that
    /// request really goes there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_chain_destination: Option<String>,
    /// The user's model / effort / speed selection was applied.
    #[serde(default)]
    pub user_selection: bool,
    /// A model switch was prepared for no member transition and no user selection.
    #[serde(default)]
    pub other_switch: bool,
    /// The Responses account or scope changed.
    #[serde(default)]
    pub responses_scope: bool,
    /// The run was restored by another process; `true` when a planned handoff consumed tool
    /// evidence for it.
    #[serde(default)]
    pub restart: Option<RestartKind>,
}

/// Which evidence stands behind a restored run's tool-catalog boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartKind {
    Restart,
    Handoff,
}

impl CacheMarks {
    #[must_use]
    pub fn compaction() -> Self {
        Self {
            compaction: true,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn role_chain(destination: Option<String>) -> Self {
        Self {
            role_chain: true,
            role_chain_destination: destination.filter(|member| !member.is_empty()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn user_selection() -> Self {
        Self {
            user_selection: true,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn other_switch() -> Self {
        Self {
            other_switch: true,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn responses_scope() -> Self {
        Self {
            responses_scope: true,
            ..Self::default()
        }
    }

    /// Adds `other`'s evidence to this set.
    pub fn merge(&mut self, other: &Self) {
        self.compaction |= other.compaction;
        self.role_chain |= other.role_chain;
        if other.role_chain {
            self.role_chain_destination
                .clone_from(&other.role_chain_destination);
        }
        self.user_selection |= other.user_selection;
        self.other_switch |= other.other_switch;
        self.responses_scope |= other.responses_scope;
        self.restart = match (self.restart, other.restart) {
            (Some(RestartKind::Handoff), _) | (_, Some(RestartKind::Handoff)) => {
                Some(RestartKind::Handoff)
            }
            (restart, other) => restart.or(other),
        };
    }

    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The single fixed-size record saved with a run's context snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheObservationSnapshot {
    /// Fingerprint format version. Anything but [`FINGERPRINT_VERSION`] is unusable.
    pub version: u32,
    /// The run that produced the fingerprints.
    pub owner_run: String,
    /// Identity of the process (runtime instance) that wrote it.
    pub boot_id: String,
    #[serde(default)]
    last: Option<SentRecord>,
    #[serde(default, skip_serializing_if = "CacheMarks::is_empty")]
    pending: CacheMarks,
}

impl CacheObservationSnapshot {
    /// What a corrupt observation field restores as: present but never comparable.
    #[must_use]
    pub fn unusable() -> Self {
        Self {
            version: 0,
            owner_run: String::new(),
            boot_id: String::new(),
            last: None,
            pending: CacheMarks::default(),
        }
    }

    /// A saved observation that must not become a comparison baseline.
    #[must_use]
    pub fn is_unusable(&self) -> bool {
        self.version != FINGERPRINT_VERSION
    }
}

/// Lenient `serde` decoding for a descriptor field: a damaged observation never fails the
/// restore of the conversation it sits beside.
pub fn deserialize_lenient<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Option<CacheObservationSnapshot>, D::Error> {
    let value = Value::deserialize(input)?;
    if value.is_null() {
        return Ok(None);
    }
    Ok(Some(
        serde_json::from_value(value).unwrap_or_else(|_| CacheObservationSnapshot::unusable()),
    ))
}

#[derive(Debug)]
struct Inner {
    owner_run: String,
    boot_id: String,
    last: Option<SentRecord>,
    unusable_restore: bool,
    /// The saved observation of this run was written by another process.
    restored_elsewhere: bool,
    pending: CacheMarks,
    /// The diagnosis of `last`, kept in memory so an identical re-send (a transport retry)
    /// repeats it instead of passing for a stable request.
    last_diagnosis: Option<CacheInputDiagnosis>,
}

/// Observation handle owned by one Agent run. Cloning shares the same state.
#[derive(Clone)]
pub struct AgentCacheObservation {
    inner: Arc<Mutex<Inner>>,
    /// The role-chain member the request carrying this clone is routed to, complete with
    /// speed and Daybreak. Set per request; never part of the shared state.
    member: Option<Arc<str>>,
}

impl std::fmt::Debug for AgentCacheObservation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AgentCacheObservation")
    }
}

/// A side channel, not part of what a context says: handles never make contexts differ.
impl PartialEq for AgentCacheObservation {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for AgentCacheObservation {}

impl AgentCacheObservation {
    /// A fresh observation for `owner_run` running in the process identified by `boot_id`.
    #[must_use]
    pub fn new(owner_run: impl Into<String>, boot_id: impl Into<String>) -> Self {
        Self::from_inner(Inner {
            owner_run: owner_run.into(),
            boot_id: boot_id.into(),
            last: None,
            unusable_restore: false,
            restored_elsewhere: false,
            pending: CacheMarks::default(),
            last_diagnosis: None,
        })
    }

    /// Continues the observation saved for the same run. A missing, damaged, other-version or
    /// foreign snapshot restores as "no baseline, reported as unusable". A snapshot written by
    /// another process (`boot_id` differs) adds restart evidence, as a planned handoff when
    /// `handoff_evidence` says tool evidence was consumed for this run.
    #[must_use]
    pub fn restore(
        snapshot: Option<&CacheObservationSnapshot>,
        owner_run: impl Into<String>,
        boot_id: impl Into<String>,
        handoff_evidence: bool,
    ) -> Self {
        let owner_run = owner_run.into();
        let boot_id = boot_id.into();
        let Some(snapshot) = snapshot else {
            return Self::new(owner_run, boot_id);
        };
        if snapshot.is_unusable() || snapshot.owner_run != owner_run {
            let handle = Self::new(owner_run, boot_id);
            handle.lock().unusable_restore = true;
            return handle;
        }
        let mut pending = snapshot.pending.clone();
        if snapshot.boot_id != boot_id && snapshot.last.is_some() {
            pending.merge(&CacheMarks {
                restart: Some(if handoff_evidence {
                    RestartKind::Handoff
                } else {
                    RestartKind::Restart
                }),
                ..CacheMarks::default()
            });
        }
        let restored_elsewhere = !snapshot.boot_id.is_empty() && snapshot.boot_id != boot_id;
        Self::from_inner(Inner {
            owner_run,
            boot_id,
            last: snapshot.last.clone(),
            unusable_restore: false,
            restored_elsewhere,
            pending,
            last_diagnosis: None,
        })
    }

    /// The same shared state, for a request routed to `member` (an opaque identity that
    /// includes every attribute the router distinguishes members by).
    #[must_use]
    pub fn for_member(&self, member: impl Into<Arc<str>>) -> Self {
        let member: Arc<str> = member.into();
        Self {
            inner: Arc::clone(&self.inner),
            // An empty identity identifies nothing: it is no member at all.
            member: (!member.is_empty()).then_some(member),
        }
    }

    /// Whether this run's saved observation was written by another process, which proves
    /// the run was restored by a restart (unlike `restart` evidence, it does not need an
    /// earlier attempt with a comparable wire shape: an SDK request has none).
    #[must_use]
    pub fn restored_by_other_process(&self) -> bool {
        self.lock().restored_elsewhere
    }

    /// The boundary evidence committed or restored and not yet claimed by an attempt.
    #[must_use]
    pub fn pending_marks(&self) -> CacheMarks {
        self.lock().pending.clone()
    }

    pub(crate) fn member(&self) -> Option<&str> {
        self.member.as_deref()
    }

    fn from_inner(inner: Inner) -> Self {
        Self {
            inner: Arc::new(Mutex::new(inner)),
            member: None,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The state to save with the run's context.
    #[must_use]
    pub fn snapshot(&self) -> CacheObservationSnapshot {
        self.snapshot_with(&CacheMarks::default())
    }

    /// The state to save when `marks` are committed together with a candidate context. The
    /// live handle is untouched; call [`Self::commit`] once the save succeeded.
    #[must_use]
    pub fn snapshot_with(&self, marks: &CacheMarks) -> CacheObservationSnapshot {
        let inner = self.lock();
        let mut pending = inner.pending.clone();
        pending.merge(marks);
        CacheObservationSnapshot {
            version: FINGERPRINT_VERSION,
            owner_run: inner.owner_run.clone(),
            boot_id: inner.boot_id.clone(),
            last: inner.last.clone(),
            pending,
        }
    }

    /// Publishes boundary evidence whose commit succeeded.
    pub fn commit(&self, marks: &CacheMarks) {
        self.lock().pending.merge(marks);
    }

    /// Classifies an attempt that is about to be sent, makes it the new baseline and consumes
    /// the pending evidence, as one step.
    pub(crate) fn begin_attempt(
        &self,
        attempt: AttemptIdentity<'_>,
        candidate: Option<&InputCandidate>,
    ) -> CacheInputDiagnosis {
        let mut inner = self.lock();
        let stored = candidate.map(InputCandidate::stored);
        if let (Some(last), Some(stored), Some(diagnosis)) =
            (&inner.last, &stored, &inner.last_diagnosis)
            && inner.pending.is_empty()
            && !inner.unusable_restore
            && last.protocol == attempt.protocol
            && last.same_member(&attempt)
            // A re-send that cannot be tied to the member of the recorded request (or goes to
            // another) is classified on its own: it never inherits that request's boundary.
            && last.member.as_deref() == attempt.member
            && last.input == *stored
        {
            let repeated = diagnosis.clone();
            inner.last = Some(SentRecord {
                request_id: attempt.request_id.to_owned(),
                ..last.clone()
            });
            return repeated;
        }
        let marks = std::mem::take(&mut inner.pending);
        let unusable = std::mem::take(&mut inner.unusable_restore);
        let previous = inner.last.take();
        let diagnosis = classify(&attempt, candidate, previous.as_ref(), &marks, unusable);
        inner.last = stored.map(|input| SentRecord {
            request_id: attempt.request_id.to_owned(),
            provider: attempt.provider.to_owned(),
            profile: attempt.profile.map(str::to_owned),
            protocol: attempt.protocol.to_owned(),
            model: attempt.model.to_owned(),
            member: attempt.member.map(str::to_owned),
            input,
        });
        inner.last_diagnosis = Some(diagnosis.clone());
        diagnosis
    }
}

fn classify(
    attempt: &AttemptIdentity<'_>,
    candidate: Option<&InputCandidate>,
    previous: Option<&SentRecord>,
    marks: &CacheMarks,
    unusable_restore: bool,
) -> CacheInputDiagnosis {
    use CacheBoundary as B;
    use CacheIncomparableReason as R;
    let mut incomparable = BTreeSet::new();
    // A role-chain mark explains a request only when all three are established: the switch
    // was prepared for a known member, the request goes to that very member, and it left the
    // member the previous request went to. A missing identity on either side proves nothing.
    let reaches_destination = marks
        .role_chain_destination
        .as_deref()
        .filter(|destination| !destination.is_empty())
        .zip(attempt.member.filter(|member| !member.is_empty()))
        .is_some_and(|(destination, member)| destination == member);
    let role_chain_applies = marks.role_chain
        && reaches_destination
        && previous.is_some_and(|last| !last.same_member(attempt));
    if marks.role_chain && !role_chain_applies && previous.is_some() {
        incomparable.insert(R::ModelSwitchWithoutMemberChange);
    }
    if marks.other_switch {
        incomparable.insert(R::ModelSwitchWithoutMemberChange);
    }
    if marks.user_selection {
        incomparable.insert(R::UserSelectionChanged);
    }
    if marks.responses_scope {
        incomparable.insert(R::ResponsesScopeChanged);
    }
    match previous {
        None if unusable_restore => {
            incomparable.insert(R::RestoredStateUnusable);
        }
        None => {
            incomparable.insert(R::NoPreviousRequest);
        }
        Some(last) if last.protocol != attempt.protocol => {
            incomparable.insert(R::ProtocolChanged);
        }
        Some(_) => {}
    }
    if candidate.is_none() {
        incomparable.insert(R::UnsupportedWireShape);
    }
    let evidence = |used: &BTreeSet<CacheBoundary>| used.iter().copied().collect::<Vec<_>>();
    let mut all = BTreeSet::new();
    if marks.compaction {
        all.insert(B::Compaction);
    }
    if role_chain_applies {
        all.insert(B::RoleChain);
    }
    match marks.restart {
        Some(RestartKind::Restart) => {
            all.insert(B::RestartTools);
        }
        Some(RestartKind::Handoff) => {
            all.insert(B::HandoffTools);
        }
        None => {}
    }
    let previous_request_id = previous.map(|last| last.request_id.clone());
    let (Some(candidate), Some(last), true) = (candidate, previous, incomparable.is_empty()) else {
        return CacheInputDiagnosis {
            previous_request_id,
            outcome: CacheInputOutcome::Incomparable,
            changed: Vec::new(),
            boundaries: evidence(&all),
            incomparable: incomparable.into_iter().collect(),
            unexplained: Vec::new(),
        };
    };
    let changed = candidate.changed_from(&last.input);
    let explains = |boundary: CacheBoundary, component: CacheInputComponent| match boundary {
        B::Compaction => component == CacheInputComponent::History,
        B::RoleChain => component != CacheInputComponent::AffinityKey,
        B::HandoffTools | B::RestartTools => component == CacheInputComponent::Tools,
    };
    let mut used = BTreeSet::new();
    let mut unexplained = Vec::new();
    for component in &changed {
        let mut explained = false;
        for boundary in &all {
            if explains(*boundary, *component) {
                used.insert(*boundary);
                explained = true;
            }
        }
        if !explained {
            unexplained.push(*component);
        }
    }
    let outcome = if !unexplained.is_empty() {
        CacheInputOutcome::Unexpected
    } else if changed.is_empty() {
        CacheInputOutcome::Stable
    } else {
        CacheInputOutcome::Expected
    };
    CacheInputDiagnosis {
        previous_request_id,
        outcome,
        changed: changed.into_iter().collect(),
        boundaries: evidence(&used),
        incomparable: Vec::new(),
        unexplained,
    }
}
