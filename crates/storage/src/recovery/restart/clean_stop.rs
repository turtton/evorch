//! Storage evidence only. The caller must retain exclusive process ownership;
//! neither a committed capture nor this module starts a run.
use super::*;
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Instant,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExcludedMember {
    pub run_id: String,
    pub root_run_id: String,
    pub thread_id: Option<String>,
    pub lane_id: Option<String>,
    pub component_id: String,
    pub reason: String,
}

/// The supplied inventory is enumerated before classification. Only expected
/// members carry execution evidence. Excluded members can fence by ID only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    pub members: Vec<String>,
    pub edges: Vec<RecoveryEdge>,
    pub excluded: Vec<ExcludedMember>,
}

impl Inventory {
    fn canonicalize(&mut self) {
        self.members.sort();
        self.edges
            .sort_by(|a, b| (&a.from, &a.to, &a.kind).cmp(&(&b.from, &b.to, &b.kind)));
        self.excluded.sort_by(|a, b| a.run_id.cmp(&b.run_id));
    }

    fn partition<'a>(
        &'a self,
        expected: &'a [RestartExpectedMember],
    ) -> Result<BTreeMap<&'a str, &'a str>, StorageError> {
        let mut adjacency = BTreeMap::<&str, Vec<&str>>::new();
        for id in &self.members {
            if id.is_empty() || adjacency.insert(id, Vec::new()).is_some() {
                return Err(invalid("duplicate or empty inventory member"));
            }
        }
        let mut edge_ids = BTreeSet::new();
        for edge in &self.edges {
            if edge.kind.is_empty() || !edge_ids.insert((&edge.from, &edge.to, &edge.kind)) {
                return Err(invalid("duplicate or unidentified inventory edge"));
            }
            let missing = || invalid("inventory edge endpoint missing");
            adjacency
                .get_mut(edge.from.as_str())
                .ok_or_else(missing)?
                .push(&edge.to);
            adjacency
                .get_mut(edge.to.as_str())
                .ok_or_else(missing)?
                .push(&edge.from);
        }
        let mut components = BTreeMap::new();
        for &id in adjacency.keys() {
            let mut pending = vec![id];
            while let Some(node) = pending.pop() {
                if let std::collections::btree_map::Entry::Vacant(entry) = components.entry(node) {
                    entry.insert(id);
                    pending.extend(adjacency[node].iter().copied());
                }
            }
        }
        let mut classifications = BTreeMap::<&str, Option<&str>>::new();
        let mut covered = BTreeSet::<&str>::new();
        let mut excluded_components = BTreeMap::new();
        for (id, root, exclusion) in expected
            .iter()
            .map(|m| (m.run_id.as_str(), m.root_run_id.as_str(), None))
            .chain(
                self.excluded
                    .iter()
                    .map(|m| (m.run_id.as_str(), m.root_run_id.as_str(), Some(m))),
            )
        {
            let component = components
                .get(id)
                .ok_or_else(|| invalid("unknown classified member"))?;
            if components.get(root) != Some(component) || !covered.insert(id) {
                return Err(invalid("inventory root or member partition mismatch"));
            }
            if let Some(excluded) = exclusion
                && (excluded.component_id.is_empty()
                    || excluded.reason.is_empty()
                    || excluded.reason.len() > 2048
                    || excluded_components
                        .insert(excluded.component_id.as_str(), component)
                        .is_some_and(|previous| previous != component))
            {
                return Err(invalid("invalid excluded component identity"));
            }
            let label = exclusion.map(|m| m.component_id.as_str());
            if classifications
                .insert(component, label)
                .is_some_and(|previous| previous != label)
            {
                return Err(invalid(
                    "classification splits a weakly connected component",
                ));
            }
        }
        if covered.len() != self.members.len() {
            return Err(invalid("inventory classification incomplete"));
        }
        Ok(components)
    }
}

pub(super) fn save_inventory(
    conn: &Connection,
    tx: &RestartTransaction,
    expected: &[RestartExpectedMember],
    mut inventory: Inventory,
) -> Result<(), StorageError> {
    require_clean(tx)?;
    inventory.canonicalize();
    inventory.partition(expected)?;
    let id = &tx.metadata.restart_id;
    let json = encode(&inventory)?;
    exact_json(&json)?;
    let mut owned = conn.prepare(
        "SELECT EXISTS(SELECT 1 FROM restart_expected_members e
         JOIN restart_transactions t USING(restart_id)
         JOIN restart_components c ON c.restart_id=e.restart_id AND c.manifest_id=e.manifest_id
         WHERE e.run_id=?1 AND t.phase='adopted' AND c.disposition='retry_pending')",
    )?;
    for member in expected {
        if owned.query_row([&member.run_id], |r| r.get::<_, bool>(0))? {
            return Err(invalid(
                "prior adopted restart still owns clean stop member",
            ));
        }
    }
    for excluded in &inventory.excluded {
        conn.execute(
            "INSERT INTO restart_excluded_members(restart_id,run_id,root_run_id,thread_id,lane_id,component_id,reason)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![id, excluded.run_id, excluded.root_run_id, excluded.thread_id, excluded.lane_id,
                excluded.component_id, excluded.reason],
        )?;
    }
    conn.execute(
        "UPDATE restart_transactions SET inventory_json=?2,inventory_digest=?3 WHERE restart_id=?1",
        params![id, json, restart_digest(&inventory)?],
    )?;
    Ok(())
}

fn read_verified_inventory(
    conn: &Connection,
    id: &str,
) -> Result<(Inventory, String), StorageError> {
    let (json, digest): (String, String) = conn.query_row(
        "SELECT inventory_json,inventory_digest FROM restart_transactions WHERE restart_id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let inventory: Inventory = decode(&json)?;
    if digest != restart_digest(&inventory)? {
        return Err(invalid("clean stop inventory digest changed"));
    }
    let excluded: Vec<_> = conn
        .prepare(
            "SELECT run_id,root_run_id,thread_id,lane_id,component_id,reason
         FROM restart_excluded_members WHERE restart_id=?1 ORDER BY run_id",
        )?
        .query_map([id], |r| {
            Ok(ExcludedMember {
                run_id: r.get(0)?,
                root_run_id: r.get(1)?,
                thread_id: r.get(2)?,
                lane_id: r.get(3)?,
                component_id: r.get(4)?,
                reason: r.get(5)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    if inventory.excluded != excluded {
        return Err(invalid("relational exclusions changed"));
    }
    Ok((inventory, digest))
}

pub(super) fn validate_inventory(
    conn: &Connection,
    tx: &RestartTransaction,
) -> Result<String, StorageError> {
    let (inventory, digest) = read_verified_inventory(conn, &tx.metadata.restart_id)?;
    let partition = inventory.partition(&tx.expected)?;
    let mut assigned = BTreeSet::new();
    for component in &tx.components {
        let mut manifest = super::super::load_for_restart(conn, &component.manifest_id)?;
        let first = manifest
            .members
            .first()
            .ok_or_else(|| invalid("empty clean stop component"))?;
        let group = partition
            .get(first.run_id.as_str())
            .ok_or_else(|| invalid("unknown clean stop component"))?;
        if !assigned.insert(group)
            || manifest
                .members
                .iter()
                .any(|m| partition.get(m.run_id.as_str()) != Some(group))
        {
            return Err(invalid("manifest is not one weakly connected component"));
        }
        manifest
            .edges
            .sort_by(|a, b| (&a.from, &a.to, &a.kind).cmp(&(&b.from, &b.to, &b.kind)));
        if !inventory
            .edges
            .iter()
            .filter(|e| partition[e.from.as_str()] == *group)
            .eq(&manifest.edges)
        {
            return Err(invalid("manifest edges differ from inventory"));
        }
    }
    Ok(digest)
}

/// The exact excluded child snapshot and intent seen at the current cold cut.
/// This is diagnostic evidence, never authority to restore or start a run.
pub struct ColdExcludedChild {
    pub member: ExcludedMember,
    pub snapshot: crate::ChildSnapshotIdentity,
    pub incarnation: String,
    pub intent_revision: u64,
}

impl crate::Database {
    /// Read exclusions before this startup mutates any restart transactions.
    /// With no selected seal, ambiguous unprocessed cuts supply no evidence.
    pub fn cold_excluded_children(
        &self,
        boot: &ColdBoot,
        selected: Option<&GenuineSeal>,
    ) -> Result<Vec<ColdExcludedChild>, StorageError> {
        use crate::repo::run_messages::{header, header_revision, read_snapshot};
        let conn = &self.conn;
        boot.validate_leases(conn)?;
        read_snapshot(conn, || {
            let mut query = conn.prepare(
                "SELECT restart_id FROM restart_transactions
                 WHERE purpose='clean_stop' AND db_identity=?1 AND config_identity=?2
                 AND phase IN ('capturing','committed','sealed')
                 AND (?3 IS NULL OR restart_id=?3) LIMIT 2",
            )?;
            let ids: Vec<String> = query
                .query_map(
                    params![
                        boot.identity().db_identity,
                        boot.identity().config_identity,
                        selected.map(GenuineSeal::id)
                    ],
                    |row| row.get(0),
                )?
                .collect::<Result<_, _>>()?;
            let [id] = ids.as_slice() else {
                return Ok(Vec::new());
            };
            let (inventory, _) = read_verified_inventory(conn, id)?;
            let mut children = Vec::new();
            for member in inventory.excluded {
                let run = &member.run_id;
                let Some(snapshot) = header(conn, run)? else {
                    continue;
                };
                let Some(parent) = snapshot.parent_run_id else {
                    continue;
                };
                let Some(header_revision) = header_revision(conn, run)? else {
                    continue;
                };
                let Some(intent) = self.resume_intent(run)? else {
                    continue;
                };
                let Some(intent_revision) = self.resume_intent_revision(run)? else {
                    continue;
                };
                children.push(ColdExcludedChild {
                    member,
                    snapshot: crate::ChildSnapshotIdentity {
                        parent,
                        header_revision,
                        snapshot_revision: snapshot.snapshot_revision,
                    },
                    incarnation: intent.incarnation,
                    intent_revision,
                });
            }
            Ok(children)
        })
    }
}

const PENDING: u8 = 0;
const ABANDONED: u8 = 1;
const COMMITTING: u8 = 2;
const COMMITTED: u8 = 3;

/// One attempt's process-local deadline arbitration. Dropping an ACK waiter
/// alone cannot stop the queued command. If abandon loses, join/read back.
#[derive(Clone)]
pub struct SealCommit {
    deadline: Instant,
    state: Arc<AtomicU8>,
    #[cfg(test)]
    pub(super) clock: Option<Arc<dyn Fn() -> Instant + Send + Sync>>,
}

impl std::fmt::Debug for SealCommit {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.debug_struct("SealCommit").finish_non_exhaustive()
    }
}

impl SealCommit {
    pub fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            state: Arc::new(AtomicU8::new(PENDING)),
            #[cfg(test)]
            clock: None,
        }
    }

    pub fn abandon(&self) -> bool {
        match self
            .state
            .compare_exchange(PENDING, ABANDONED, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) | Err(ABANDONED) => true,
            Err(_) => false,
        }
    }

    pub(crate) fn same_attempt(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(clock) = &self.clock {
            return clock();
        }
        Instant::now()
    }

    pub(crate) fn check(&self) -> Result<(), StorageError> {
        if self.now() >= self.deadline {
            self.abandon();
        }
        if self.state.load(Ordering::Acquire) != PENDING {
            return Err(invalid(
                "clean stop seal deadline expired or commit abandoned",
            ));
        }
        Ok(())
    }

    pub(crate) fn acquire_commit(&self) -> Result<(), StorageError> {
        self.check()?;
        self.state
            .compare_exchange(PENDING, COMMITTING, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| invalid("clean stop seal commit authority unavailable"))?;
        // The previous clock sample may precede an arbitrarily delayed CAS.
        if self.now() >= self.deadline {
            self.state.store(ABANDONED, Ordering::Release);
            return Err(invalid(
                "clean stop commit authority was not confirmed before deadline",
            ));
        }
        Ok(())
    }

    pub(crate) fn mark_committed(&self) {
        self.state.store(COMMITTED, Ordering::Release);
    }

    pub(crate) fn committed(&self) -> bool {
        self.state.load(Ordering::Acquire) == COMMITTED
    }
}

#[derive(Debug, Clone)]
pub struct ColdBoot(ColdBootIdentity, Option<Arc<ColdBootLeases>>);

#[derive(Debug)]
struct ColdBootLeases {
    startup: crate::RecoveryStartupComplete,
    ownership_root: std::path::PathBuf,
}

/// The durable identity to compare, not itself proof of the instance lock.
#[derive(Debug, Clone)]
pub struct ColdBootIdentity {
    pub db_identity: String,
    pub config_identity: String,
    pub epoch: u64,
    pub build: String,
    pub handoff_version: u32,
    pub snapshot_version: u32,
    pub storage_version: u32,
}

impl ColdBoot {
    /// Bind storage-side boot identity to the current writer's live startup
    /// leases. The runtime must separately require physical cold-instance proof;
    /// startup completion alone is not permission to execute a saved graph.
    pub fn from_startup(
        identity: ColdBootIdentity,
        startup: crate::RecoveryStartupComplete,
        writer: &crate::StorageHandle,
        db_path: &std::path::Path,
        ownership_root: &std::path::Path,
    ) -> Result<Self, StorageError> {
        writer.validate_recovery_startup(&startup, db_path, ownership_root)?;
        Ok(Self(
            identity,
            Some(Arc::new(ColdBootLeases {
                startup,
                ownership_root: ownership_root.to_path_buf(),
            })),
        ))
    }

    pub fn identity(&self) -> &ColdBootIdentity {
        &self.0
    }

    fn validate_leases(&self, conn: &Connection) -> Result<(), StorageError> {
        if let Some(leases) = &self.1 {
            let db = conn
                .path()
                .ok_or_else(|| invalid("cold adoption requires a persistent database"))?;
            return leases
                .startup
                .validate(std::path::Path::new(db), &leases.ownership_root);
        }
        #[cfg(any(test, feature = "recovery-test-support"))]
        return Ok(());
        #[cfg(not(any(test, feature = "recovery-test-support")))]
        Err(invalid("cold startup lease evidence missing"))
    }

    /// Synthetic storage evidence cannot be passed to the runtime's physical
    /// cold-boot admission API.
    #[cfg(any(test, feature = "recovery-test-support"))]
    pub fn fixture(identity: ColdBootIdentity) -> Self {
        Self(identity, None)
    }
}

fn require_clean(tx: &RestartTransaction) -> Result<(), StorageError> {
    if tx.metadata.purpose != RestartPurpose::CleanStop || tx.ticket_nonce_hash.is_some() {
        return Err(invalid("not clean stop evidence"));
    }
    Ok(())
}

fn validate_db(conn: &Connection, storage_version: u32) -> Result<String, StorageError> {
    let version: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version != storage_version || version != *crate::supported_schema_versions()?.end() {
        return Err(invalid("clean stop storage format changed"));
    }
    conn.query_row("SELECT db_id FROM retention_identity WHERE id=1", [], |r| {
        r.get(0)
    })
    .map_err(Into::into)
}

fn complete_capture(
    conn: &Connection,
    tx: &RestartTransaction,
    capture_digest: &str,
) -> Result<String, StorageError> {
    if Some(capture_digest) != tx.manifest_digest.as_deref()
        || manifest_digest(conn, tx)? != capture_digest
    {
        return Err(invalid("clean stop capture digest changed"));
    }
    validate_inventory(conn, tx)
}

fn seal_digest(
    tx: &RestartTransaction,
    db_identity: &str,
    inventory: &str,
    revision: u64,
) -> Result<String, StorageError> {
    restart_digest(&(
        RESTART_FORMAT_VERSION,
        &tx.metadata,
        db_identity,
        inventory,
        revision,
        &tx.expected_digest,
        &tx.manifest_digest,
    ))
}

pub(super) fn validate_snapshot_header(
    conn: &Connection,
    expected: &RestartExpectedMember,
) -> Result<(), StorageError> {
    if expected.snapshot.is_some() != expected.clean_snapshot_header_revision.is_some()
        || crate::repo::run_messages::header_revision(conn, &expected.run_id)?
            != expected.clean_snapshot_header_revision
    {
        return Err(invalid("clean recovery snapshot header changed"));
    }
    Ok(())
}

/// Earlier sibling publications legitimately consume their predecessor intents.
/// For pending siblings, only a matching Prepared claim may advance a revision.
fn validate_pending_cut(conn: &Connection, tx: &RestartTransaction) -> Result<(), StorageError> {
    let expected = tx
        .expected
        .iter()
        .map(|m| (m.run_id.as_str(), m))
        .collect::<BTreeMap<_, _>>();
    for component in &tx.components {
        if component.disposition != RestartDisposition::RetryPending {
            continue;
        }
        let manifest = super::super::load_for_restart(conn, &component.manifest_id)?;
        if !manifest.committed || manifest.superseded {
            return Err(invalid("pending clean stop manifest is not current"));
        }
        let claim: Option<String> = conn
            .query_row(
                "SELECT claim_id FROM recovery_claims WHERE manifest_id=?1",
                [&manifest.manifest_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = &claim {
            super::super::validate_claim(conn, id)?;
        }
        for member in &manifest.members {
            if claim.is_none() {
                evidence(conn, member, member.intent_revision)?;
            }
            let expected = expected
                .get(member.run_id.as_str())
                .ok_or_else(|| invalid("pending clean stop member missing from seal"))?;
            if expected.incarnation != member.incarnation
                || expected.intent_revision != member.intent_revision
                || expected.snapshot != member.snapshot
            {
                return Err(invalid("pending clean stop member differs from seal"));
            }
            validate_snapshot_header(conn, expected)?;
            validate_follow_up_cut(conn, expected)?;
        }
    }
    Ok(())
}

/// Called on the same writer transaction as the claim or publication. A
/// positive refusal must commit the quarantine, not roll it back as a write
/// error. Unclassified SQL/I/O failures deny publication without a new verdict.
pub(in crate::recovery) fn guard_publication(
    conn: &Connection,
    manifest: &str,
    passive_restart: Option<&str>,
) -> Result<Option<String>, StorageError> {
    let id: Option<String> = conn
        .query_row(
            "SELECT restart_id FROM restart_components JOIN restart_transactions USING(restart_id) \
         WHERE manifest_id=?1 AND purpose='clean_stop'",
            [manifest],
            |r| r.get(0),
        )
        .optional()?;
    let Some(id) = id else { return Ok(None) };
    let tx =
        load(conn, &id)?.ok_or_else(|| invalid("clean stop publication has no transaction"))?;
    if tx.phase != RestartPhase::Adopted
        || passive_restart.is_some_and(|restart| restart != id)
        || !tx
            .components
            .iter()
            .any(|c| c.manifest_id == manifest && c.disposition == RestartDisposition::RetryPending)
    {
        return Ok(Some(
            "clean stop publication requires a pending adopted component".into(),
        ));
    }
    match crate::timed_startup_step("validate_pending_cut", None, || {
        validate_pending_cut(conn, &tx)
    }) {
        Ok(()) => (),
        Err(StorageError::Serialization(_) | StorageError::Tombstoned { .. }) => {
            let reason = "adopted clean stop pending state changed; transaction needs attention";
            invalidate(conn, &id, tx.revision, reason)?;
            quarantine_pending(conn, &id, reason)?;
            return Ok(Some(reason.into()));
        }
        Err(err) => return Err(err),
    }
    if passive_restart.is_none() {
        return archive::validate_cold_executable(conn, manifest);
    }
    Ok(None)
}

pub(super) fn seal(
    conn: &Connection,
    tx: &RestartTransaction,
    capture_digest: &str,
) -> Result<(), StorageError> {
    require_clean(tx)?;
    phase(tx.phase, RestartPhase::Committed)?;
    validate_capture(conn, tx)?;
    tools::require_provider_snapshots(conn, tx)?;
    let inventory = complete_capture(conn, tx, capture_digest)?;
    let revision = tx
        .revision
        .checked_add(1)
        .ok_or_else(|| invalid("restart revision exhausted"))?;
    let db = validate_db(conn, tx.metadata.storage_version)?;
    let header = format::restart_header(conn, &tx.metadata.restart_id)?
        .and_then(|h| h.authority)
        .ok_or_else(|| invalid("clean stop header missing"))?;
    if header.db_identity != db
        || header.seal_digest.is_some()
        || header.seal_revision.is_some()
        || header.adopted_epoch.is_some()
        || header.adopted_build.is_some()
    {
        return Err(invalid(
            "clean stop seal already used or database mismatched",
        ));
    }
    let digest = seal_digest(tx, &db, &inventory, revision)?;
    conn.execute(
        "UPDATE restart_transactions SET seal_digest=?2,seal_revision=?3 WHERE restart_id=?1",
        params![tx.metadata.restart_id, digest, revision],
    )?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub struct GenuineSeal {
    id: String,
    pub(super) revision: u64,
    pub(super) digest: String,
}

impl GenuineSeal {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }
}

impl crate::Database {
    /// Read-only classification for one boot. Genuine seals are selected before
    /// inspecting live execution evidence, so an obsolete or stopped member
    /// cannot turn two genuine seals into one.
    pub fn clean_stop_seals(&self, boot: &ColdBoot) -> Result<Vec<GenuineSeal>, StorageError> {
        let read = self.conn.unchecked_transaction()?;
        let seals = candidates(&read, boot)?;
        read.commit()?;
        Ok(seals)
    }

    /// Simulate a seal issued at an older schema version without downgrading the database.
    #[cfg(any(test, feature = "recovery-test-support"))]
    pub fn rewrite_clean_seal_storage_version_for_test(
        &self,
        id: &str,
        storage_version: u32,
    ) -> Result<(), StorageError> {
        let write = self.conn.unchecked_transaction()?;
        let db_identity = self.retention_identity()?;
        let seal = verify_seal(&write, id, &db_identity)?;
        let mut tx = load(&write, id)?.ok_or_else(|| invalid("clean stop fixture missing"))?;
        let inventory = validate_inventory(&write, &tx)?;
        tx.metadata.storage_version = storage_version;
        let digest = seal_digest(&tx, &db_identity, &inventory, seal.revision)?;
        write.execute(
            "UPDATE restart_transactions SET metadata_json=?2,storage_version=?3,seal_digest=?4 WHERE restart_id=?1",
            params![id, encode(&tx.metadata)?, storage_version, digest],
        )?;
        verify_seal(&write, id, &db_identity)?;
        write.commit()?;
        Ok(())
    }

    /// Snapshot and intent evidence are mutable after the seal. Neither this
    /// check nor GenuineSeal grants permission to activate any member.
    pub fn validate_clean_stop_current(
        &self,
        boot: &ColdBoot,
        seal: &GenuineSeal,
    ) -> Result<RestartTransaction, StorageError> {
        let read = self.conn.unchecked_transaction()?;
        let seals = candidates(&read, boot)?;
        if !matches!(seals.as_slice(), [current] if current == seal) {
            return Err(invalid(
                "clean stop seal is not the unique current candidate",
            ));
        }
        let tx = load(&read, &seal.id)?.ok_or_else(|| invalid("clean stop missing"))?;
        validate_current(&read, &tx, boot, seal)?;
        read.commit()?;
        Ok(tx)
    }

    pub fn read_clean_stop_seal(
        &self,
        id: &str,
        storage_version: u32,
    ) -> Result<GenuineSeal, StorageError> {
        let read = self.conn.unchecked_transaction()?;
        let db = validate_db(&read, storage_version)?;
        let seal = verify_seal(&read, id, &db)?;
        read.commit()?;
        Ok(seal)
    }

    /// Same-ID adoption readback and later TX-scoped authorization. The seal is
    /// immutable; component dispositions and the transaction revision may have
    /// advanced since consumption. Live intents are checked by claim/activation,
    /// not against the predecessor incarnation after it has been activated.
    pub fn adopted_clean_stop(
        &self,
        boot: &ColdBoot,
        seal: &GenuineSeal,
        completed: bool,
    ) -> Result<RestartTransaction, StorageError> {
        let read = self.conn.unchecked_transaction()?;
        let tx = load(&read, seal.id())?.ok_or_else(|| invalid("adopted clean stop missing"))?;
        validate_adopted(&read, &tx, boot, seal.revision(), seal.digest(), completed)?;
        read.commit()?;
        Ok(tx)
    }

    pub fn clean_stop_manifest(
        &self,
        tx: &RestartTransaction,
        manifest: &str,
    ) -> Result<crate::recovery::RecoveryManifestRecord, StorageError> {
        require_clean(tx)?;
        if !matches!(tx.phase, RestartPhase::Sealed | RestartPhase::Adopted) {
            return Err(invalid("clean stop manifest is not sealed or adopted"));
        }
        if !tx.components.iter().any(|c| c.manifest_id == manifest) {
            return Err(invalid("manifest does not belong to clean stop"));
        }
        super::super::load_for_restart(&self.conn, manifest)
    }
}

/// Recheck the boot and seal inside the mutation so a stale read cannot
/// authorize a tool boundary after the adopted transaction has changed.
pub(super) fn validate_adopted(
    conn: &Connection,
    tx: &RestartTransaction,
    boot: &ColdBoot,
    revision: u64,
    digest: &str,
    completed: bool,
) -> Result<(), StorageError> {
    boot.validate_leases(conn)?;
    let b = boot.identity();
    let db = validate_db(conn, b.storage_version)?;
    require_clean(tx)?;
    let header = format::restart_header(conn, &tx.metadata.restart_id)?
        .and_then(|header| header.authority)
        .ok_or_else(|| invalid("adopted clean stop authority missing"))?;
    if db != b.db_identity
        || tx.metadata.config_identity != b.config_identity
        || tx.metadata.handoff_version != b.handoff_version
        || tx.metadata.snapshot_version != b.snapshot_version
        || tx.metadata.storage_version != b.storage_version
        || tx.metadata.old_epoch == b.epoch
        || tx.adopted_epoch != Some(b.epoch)
        || tx.adopted_build.as_deref() != Some(b.build.as_str())
        || header.db_identity != b.db_identity
        || header.seal_revision != Some(revision)
        || header.seal_digest.as_deref() != Some(digest)
        || header.adopted_epoch != Some(b.epoch)
        || header.adopted_build.as_deref() != Some(b.build.as_str())
        || tx.revision <= revision
        || !(tx.phase == RestartPhase::Adopted || completed && tx.phase == RestartPhase::Completed)
    {
        return Err(invalid("adopted clean stop proof mismatch"));
    }
    let capture = tx
        .manifest_digest
        .as_deref()
        .ok_or_else(|| invalid("adopted clean stop capture missing"))?;
    let inventory = complete_capture(conn, tx, capture)?;
    if seal_digest(tx, &db, &inventory, revision)? != digest {
        return Err(invalid("adopted clean stop immutable seal changed"));
    }
    Ok(())
}

enum Examined {
    Genuine(GenuineSeal),
    Damaged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SealVersionField {
    Format,
    Handoff,
    Snapshot,
    Storage,
}

/// Diagnostic evidence only; never used to authorize a seal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColdSealRejection {
    Preparing,
    Capturing,
    Committed,
    VersionMismatch {
        field: SealVersionField,
        sealed: u32,
        current: u32,
    },
    DatabaseIdentityMismatch,
    ConfigIdentityMismatch,
    SealRevisionMismatch,
    MissingSealDigest,
    Consumed,
    Unverified,
    Ambiguous,
}

impl ColdSealRejection {
    pub fn kind(self) -> &'static str {
        match self {
            Self::Preparing | Self::Capturing | Self::Committed => "not established",
            Self::VersionMismatch { field, .. } => match field {
                SealVersionField::Format => "format_version mismatch",
                SealVersionField::Handoff => "handoff_version mismatch",
                SealVersionField::Snapshot => "snapshot_version mismatch",
                SealVersionField::Storage => "storage_version mismatch",
            },
            Self::DatabaseIdentityMismatch => "db_identity mismatch",
            Self::ConfigIdentityMismatch => "config_identity mismatch",
            Self::SealRevisionMismatch => "seal_revision mismatch",
            Self::MissingSealDigest => "seal_digest missing",
            Self::Consumed => "already consumed",
            Self::Unverified => "could not be verified",
            Self::Ambiguous => "multiple eligible seals",
        }
    }
}

impl std::fmt::Display for ColdSealRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "clean stop seal {}", self.kind())?;
        match self {
            Self::Preparing => f.write_str(" (phase=preparing)"),
            Self::Capturing => f.write_str(" (phase=capturing)"),
            Self::Committed => f.write_str(" (phase=committed)"),
            Self::VersionMismatch {
                sealed, current, ..
            } => {
                write!(f, ": sealed={sealed}, current={current}")
            }
            _ => Ok(()),
        }
    }
}

impl Database {
    /// Explain an unverified row at the observed revision without decoding its payload.
    pub fn cold_seal_rejection(
        &self,
        id: &str,
        revision: u64,
        boot: &ColdBootIdentity,
    ) -> Result<Option<ColdSealRejection>, StorageError> {
        let mut query = self.conn.prepare(
            "SELECT phase,format_version,db_identity,config_identity,handoff_version,
                    snapshot_version,storage_version,seal_revision,seal_digest,
                    adopted_epoch,adopted_build,ticket_nonce_hash
             FROM restart_transactions
             WHERE restart_id=?1 AND revision=?2 AND purpose='clean_stop'",
        )?;
        let mut rows = query.query(params![id, revision])?;
        // A missing or unreadable value doesn't prevent payload-independent quarantine.
        Ok(rows
            .next()?
            .and_then(|row| classify_rejected_header(row, revision, boot).ok().flatten()))
    }
}

fn classify_rejected_header(
    row: &rusqlite::Row<'_>,
    revision: u64,
    boot: &ColdBootIdentity,
) -> rusqlite::Result<Option<ColdSealRejection>> {
    use ColdSealRejection as Reason;
    match row.get::<_, String>(0)?.as_str() {
        "preparing" => return Ok(Some(Reason::Preparing)),
        "capturing" => return Ok(Some(Reason::Capturing)),
        "committed" => return Ok(Some(Reason::Committed)),
        "sealed" => (),
        _ => return Ok(None),
    }
    let format: u32 = row.get(1)?;
    let db: String = row.get(2)?;
    let config: String = row.get(3)?;
    let handoff: u32 = row.get(4)?;
    let snapshot: u32 = row.get(5)?;
    let storage: u32 = row.get(6)?;
    let seal_revision: Option<u64> = row.get(7)?;
    let seal_digest: Option<String> = row.get(8)?;
    let adopted_epoch: Option<u64> = row.get(9)?;
    let adopted_build: Option<String> = row.get(10)?;
    let nonce: Option<String> = row.get(11)?;
    let version = |field, sealed, current| Reason::VersionMismatch {
        field,
        sealed,
        current,
    };
    // Prefer the first observable mismatch in this order. Matching headers alone
    // cannot tell us what failed verification.
    Ok(Some(if format != RESTART_FORMAT_VERSION {
        version(SealVersionField::Format, format, RESTART_FORMAT_VERSION)
    } else if db != boot.db_identity {
        Reason::DatabaseIdentityMismatch
    } else if config != boot.config_identity {
        Reason::ConfigIdentityMismatch
    } else if handoff != boot.handoff_version {
        version(SealVersionField::Handoff, handoff, boot.handoff_version)
    } else if snapshot != boot.snapshot_version {
        version(SealVersionField::Snapshot, snapshot, boot.snapshot_version)
    } else if storage != boot.storage_version {
        version(SealVersionField::Storage, storage, boot.storage_version)
    } else if seal_revision != Some(revision) {
        Reason::SealRevisionMismatch
    } else if seal_digest.is_none() {
        Reason::MissingSealDigest
    } else if adopted_epoch.is_some() || adopted_build.is_some() || nonce.is_some() {
        Reason::Consumed
    } else {
        Reason::Unverified
    }))
}

/// Classify errors from reading and verifying one identified candidate. An
/// unreadable ID or an execution error is not evidence of a damaged seal.
fn examine(conn: &Connection, id: &str, db_identity: &str) -> Result<Examined, StorageError> {
    match verify_seal(conn, id, db_identity) {
        Ok(seal) => Ok(Examined::Genuine(seal)),
        Err(
            StorageError::Serialization(_)
            | StorageError::Sqlite(
                rusqlite::Error::QueryReturnedNoRows
                | rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::IntegralValueOutOfRange(..)
                | rusqlite::Error::FromSqlConversionFailure(..)
                | rusqlite::Error::Utf8Error(..),
            ),
        ) => Ok(Examined::Damaged),
        Err(error) => Err(error),
    }
}

fn candidates(conn: &Connection, boot: &ColdBoot) -> Result<Vec<GenuineSeal>, StorageError> {
    boot.validate_leases(conn)?;
    let b = &boot.0;
    if b.epoch == 0
        || b.build.is_empty()
        || b.config_identity.is_empty()
        || validate_db(conn, b.storage_version)? != b.db_identity
    {
        return Err(invalid("cold boot identity mismatch"));
    }
    let mut query = conn.prepare(
        "SELECT restart_id FROM restart_transactions
         WHERE format_version=?1 AND purpose='clean_stop' AND phase='sealed'
         AND db_identity=?2 AND config_identity=?3 AND handoff_version=?4 AND snapshot_version=?5
         AND storage_version=?6 AND seal_digest IS NOT NULL AND seal_revision=revision
         AND adopted_epoch IS NULL AND adopted_build IS NULL AND ticket_nonce_hash IS NULL
         ORDER BY restart_id",
    )?;
    let ids: Vec<String> = query
        .query_map(
            params![
                RESTART_FORMAT_VERSION,
                b.db_identity,
                b.config_identity,
                b.handoff_version,
                b.snapshot_version,
                b.storage_version
            ],
            |r| r.get(0),
        )?
        .collect::<Result<_, _>>()?;
    let mut valid = Vec::new();
    for id in ids {
        if let Examined::Genuine(seal) = examine(conn, &id, &b.db_identity)? {
            valid.push(seal);
        }
    }
    Ok(valid)
}

pub(super) fn verify_seal(
    conn: &Connection,
    id: &str,
    db_identity: &str,
) -> Result<GenuineSeal, StorageError> {
    let tx = load(conn, id)?.ok_or_else(|| invalid("clean stop candidate missing"))?;
    require_clean(&tx)?;
    phase(tx.phase, RestartPhase::Sealed)?;
    validate_capture_members(conn, &tx, false)?;
    let capture = tx
        .manifest_digest
        .as_deref()
        .ok_or_else(|| invalid("clean stop capture missing"))?;
    let inventory = complete_capture(conn, &tx, capture)?;
    let revision = tx.revision;
    let digest = seal_digest(&tx, db_identity, &inventory, revision)?;
    let header = format::restart_header(conn, id)?
        .and_then(|h| h.authority)
        .ok_or_else(|| invalid("clean stop header missing"))?;
    if header.db_identity != db_identity
        || header.seal_revision != Some(revision)
        || header.seal_digest.as_deref() != Some(&digest)
    {
        return Err(invalid("clean stop seal changed"));
    }
    Ok(GenuineSeal {
        id: id.to_owned(),
        revision,
        digest,
    })
}

pub(super) fn adopt(
    conn: &Connection,
    tx: &RestartTransaction,
    digest: &str,
    boot: &ColdBoot,
) -> Result<(), StorageError> {
    require_clean(tx)?;
    phase(tx.phase, RestartPhase::Sealed)?;
    let candidates = candidates(conn, boot)?;
    let [seal] = candidates.as_slice() else {
        return Err(invalid("clean stop lacks a unique seal for this boot"));
    };
    if seal.digest != digest {
        return Err(invalid("clean stop seal changed"));
    }
    validate_current(conn, tx, boot, seal)?;
    let b = &boot.0;
    conn.execute(
        "UPDATE restart_transactions SET adopted_epoch=?2,adopted_build=?3 WHERE restart_id=?1",
        params![tx.metadata.restart_id, b.epoch, b.build],
    )?;
    Ok(())
}

fn validate_current(
    conn: &Connection,
    tx: &RestartTransaction,
    boot: &ColdBoot,
    seal: &GenuineSeal,
) -> Result<(), StorageError> {
    require_clean(tx)?;
    phase(tx.phase, RestartPhase::Sealed)?;
    if seal.id != tx.metadata.restart_id
        || seal.revision != tx.revision
        || boot.identity().epoch == tx.metadata.old_epoch
    {
        return Err(invalid("clean stop seal or successor epoch changed"));
    }
    validate_capture(conn, tx)?;
    tools::require_provider_snapshots(conn, tx)
}

pub(crate) fn quarantine_ambiguous(
    conn: &Connection,
    boot: &ColdBoot,
    expected: &[(String, u64)],
) -> Result<(), StorageError> {
    if expected.len() < 2
        || !candidates(conn, boot)?
            .iter()
            .map(|seal| (&seal.id, seal.revision))
            .eq(expected.iter().map(|(id, revision)| (id, *revision)))
    {
        return Err(invalid("ambiguous clean stop candidate set changed"));
    }
    // A separate transaction per seal could leave one falsely unique seal if
    // the process crashed after quarantining only part of the set.
    for (id, revision) in expected {
        quarantine_cold(conn, id, *revision, Some(ColdSealRejection::Ambiguous))?;
    }
    Ok(())
}
