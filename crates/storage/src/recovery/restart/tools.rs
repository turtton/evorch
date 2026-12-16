//! Per-incarnation ordered tool evidence. Comparison is pure and fail-closed.
use super::*;
use serde_json::Value;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSnapshot {
    /// Keep the capture representation intact for exact storage readback checks.
    pub effective: Vec<Value>,
    /// Compiled built-ins only. MCP/config-injected tools are never in this catalog.
    pub builtins: Vec<Value>,
    /// All non-tool provider input and execution authority, including permissions.
    pub stable_context: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartToolsEvidence {
    pub run_id: String,
    pub incarnation: String,
    /// Exact predecessor snapshot read from the capture. Keep this unchanged
    /// for the storage readback check, even when it predates the wire schema.
    pub old: ToolSnapshot,
    /// The predecessor snapshot projected to the current provider wire format.
    pub old_wire: ToolSnapshot,
    pub new: ToolSnapshot,
    pub old_build: String,
    pub new_build: String,
    pub old_catalog_fingerprint: String,
    pub new_catalog_fingerprint: String,
    pub old_effective_fingerprint: String,
    pub new_effective_fingerprint: String,
    pub boundary: bool,
    /// Common tools the new build withholds from the run's role; the only removals a
    /// role grant can explain when the compiled catalogs are equal.
    pub withheld: BTreeSet<String>,
    /// Tools the new build grants the run's role that the old build did not: the only
    /// additions a role grant can explain when the compiled catalogs are equal.
    pub granted: BTreeSet<String>,
}
fn names(tools: &[Value]) -> Result<Vec<&str>, StorageError> {
    if tools.len() > MAX_BUILTIN_TOOL_NAMES {
        return Err(invalid("too many tools"));
    }
    let names = tools
        .iter()
        .map(|v| {
            v.get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty() && n.len() <= MAX_BUILTIN_TOOL_NAME_BYTES)
                .ok_or_else(|| invalid("invalid tool identity"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if names.iter().collect::<BTreeSet<_>>().len() != names.len() {
        return Err(invalid("duplicate tool name"));
    }
    Ok(names)
}
impl RestartToolsEvidence {
    pub fn compare(
        run_id: String,
        incarnation: String,
        old_build: String,
        new_build: String,
        old: ToolSnapshot,
        new: ToolSnapshot,
    ) -> Result<Self, StorageError> {
        Self::compare_with_old_wire(
            run_id,
            incarnation,
            old_build,
            new_build,
            old.clone(),
            old,
            new,
            &BTreeSet::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compare_with_old_wire(
        run_id: String,
        incarnation: String,
        old_build: String,
        new_build: String,
        old: ToolSnapshot,
        old_wire: ToolSnapshot,
        new: ToolSnapshot,
        withheld: &BTreeSet<String>,
    ) -> Result<Self, StorageError> {
        Self::compare_with_role_grants(
            run_id,
            incarnation,
            old_build,
            new_build,
            old,
            old_wire,
            new,
            withheld,
            &BTreeSet::new(),
        )
    }

    /// [`Self::compare_with_old_wire`] that also lets the new build add the `granted` tools to
    /// the run's role: each must be absent from the old effective list and present in the new
    /// one, and with them left out the two lists must be equal.
    #[allow(clippy::too_many_arguments)]
    pub fn compare_with_role_grants(
        run_id: String,
        incarnation: String,
        old_build: String,
        new_build: String,
        old: ToolSnapshot,
        old_wire: ToolSnapshot,
        new: ToolSnapshot,
        withheld: &BTreeSet<String>,
        granted: &BTreeSet<String>,
    ) -> Result<Self, StorageError> {
        let old_names = names(&old_wire.effective)?;
        let new_names = names(&new.effective)?;
        let old_builtin = names(&old_wire.builtins)?;
        let new_builtin = names(&new.builtins)?;
        if old.stable_context != old_wire.stable_context
            || old_wire.stable_context != new.stable_context
        {
            return Err(invalid("restart changed non-tool context"));
        }
        let boundary = old_wire.effective != new.effective;
        if boundary {
            // `withheld` names what the new build no longer grants this run's role. When the
            // compiled catalogs are equal, dropping exactly those entries from the old
            // effective list is the only change role grants can explain; anything else
            // (configuration visibility, reordering, other definitions) stays unexplained.
            let newly_granted = |name: &str| granted.contains(name) && !old_names.contains(&name);
            let granted_change = old_build != new_build
                && old_wire
                    .effective
                    .iter()
                    .filter(|tool| !withheld.contains(tool["name"].as_str().unwrap_or_default()))
                    .eq(new
                        .effective
                        .iter()
                        .filter(|tool| !newly_granted(tool["name"].as_str().unwrap_or_default())));
            if old_build == new_build || (old_wire.builtins == new.builtins && !granted_change) {
                return Err(invalid("unexplained tool change"));
            }
            // External tools must retain exact schema and relative order. A compiled-name
            // collision may not silently turn an old external tool into a built-in.
            let external = |s: &ToolSnapshot, names: &Vec<&str>| {
                s.effective
                    .iter()
                    .filter(|v| !names.contains(&v["name"].as_str().unwrap()))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            if external(&old_wire, &old_builtin) != external(&new, &new_builtin) {
                return Err(invalid("external tool change"));
            }
            for (s, catalog) in [(&old_wire, &old_builtin), (&new, &new_builtin)] {
                for tool in &s.effective {
                    if let Some(i) = catalog
                        .iter()
                        .position(|n| Some(*n) == tool["name"].as_str())
                        && s.builtins[i] != *tool
                    {
                        return Err(invalid("effective built-in not from compiled catalog"));
                    }
                }
                // Only compiled catalog ordering may explain a built-in reorder.
                let positions = s
                    .effective
                    .iter()
                    .filter_map(|tool| {
                        catalog
                            .iter()
                            .position(|n| Some(*n) == tool["name"].as_str())
                    })
                    .collect::<Vec<_>>();
                if positions.windows(2).any(|p| p[0] >= p[1]) {
                    return Err(invalid("built-in order differs from catalog"));
                }
            }
            // Preserve external placement relative to every surviving built-in.
            for external in old_names.iter().filter(|n| !old_builtin.contains(n)) {
                for builtin in old_builtin.iter().filter(|n| {
                    new_builtin.contains(n) && old_names.contains(n) && new_names.contains(n)
                }) {
                    let before = |names: &[&str]| {
                        names.iter().position(|n| n == external).unwrap()
                            < names.iter().position(|n| n == builtin).unwrap()
                    };
                    if before(&old_names) != before(&new_names) {
                        return Err(invalid("external tool placement changed"));
                    }
                }
            }
            for name in old_builtin.iter().filter(|n| new_builtin.contains(n)) {
                let withheld_removal = withheld.contains(*name)
                    && old_names.contains(name)
                    && !new_names.contains(name);
                let granted_addition = newly_granted(name) && new_names.contains(name);
                if !withheld_removal
                    && !granted_addition
                    && old_names.contains(name) != new_names.contains(name)
                {
                    return Err(invalid("configuration changed built-in availability"));
                }
            }
        }
        Ok(Self {
            run_id,
            incarnation,
            old_build,
            new_build,
            old_catalog_fingerprint: restart_digest(&old_wire.builtins)?,
            new_catalog_fingerprint: restart_digest(&new.builtins)?,
            old_effective_fingerprint: restart_digest(&old_wire.effective)?,
            new_effective_fingerprint: restart_digest(&new.effective)?,
            old,
            old_wire,
            new,
            boundary,
            withheld: withheld.clone(),
            granted: granted.clone(),
        })
    }
}
fn validate_capture_snapshot(
    tx: &RestartTransaction,
    run: &str,
    incarnation: &str,
    snapshot: &ToolSnapshot,
) -> Result<(), StorageError> {
    names(&snapshot.effective)?;
    if !tx
        .expected
        .iter()
        .any(|m| m.run_id == run && m.incarnation == incarnation)
        || names(&snapshot.builtins)?
            .into_iter()
            .map(str::to_string)
            .collect::<BTreeSet<_>>()
            != tx.metadata.old_builtin_tool_names
    {
        return Err(invalid("tool snapshot capture mismatch"));
    }
    Ok(())
}

pub(super) fn capture(
    conn: &Connection,
    tx: &RestartTransaction,
    run: &str,
    incarnation: &str,
    snapshot: &ToolSnapshot,
) -> Result<(), StorageError> {
    phase(tx.phase, RestartPhase::Capturing)?;
    validate_capture_snapshot(tx, run, incarnation, snapshot)?;
    let json = encode(snapshot)?;
    exact_json(&json)?;
    let prior:Option<String>=conn.query_row("SELECT old_snapshot_json FROM restart_run_tools WHERE restart_id=?1 AND run_id=?2 AND incarnation=?3",params![tx.metadata.restart_id,run,incarnation],|r|r.get(0)).optional()?;
    if let Some(prior) = prior {
        if prior == json {
            return Ok(());
        }
        return Err(invalid("tool snapshot already fixed"));
    }
    conn.execute("INSERT INTO restart_run_tools(restart_id,run_id,incarnation,old_snapshot_json) VALUES(?1,?2,?3,?4)",params![tx.metadata.restart_id,run,incarnation,json])?;
    Ok(())
}

pub(super) fn predecessor_digest(
    conn: &Connection,
    tx: &RestartTransaction,
) -> Result<String, StorageError> {
    let mut query = conn.prepare(
        "SELECT run_id,incarnation,old_snapshot_json FROM restart_run_tools
         WHERE restart_id=?1 ORDER BY run_id,incarnation",
    )?;
    let rows = query.query_map([&tx.metadata.restart_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut snapshots = Vec::new();
    for row in rows {
        let (run, incarnation, json) = row?;
        let snapshot: ToolSnapshot = decode(&json)?;
        validate_capture_snapshot(tx, &run, &incarnation, &snapshot)?;
        snapshots.push((run, incarnation, snapshot));
    }
    restart_digest(&snapshots)
}

pub(super) fn require_provider_snapshots(
    conn: &Connection,
    tx: &RestartTransaction,
) -> Result<(), StorageError> {
    let mut query = conn.prepare(
        "SELECT json_type(i.payload,'$.provider_input'), EXISTS(
             SELECT 1 FROM restart_run_tools t
             WHERE t.restart_id=?1 AND t.run_id=i.run_id AND t.incarnation=i.incarnation)
         FROM resume_intents i WHERE i.run_id=?2 AND i.incarnation=?3",
    )?;
    for member in &tx.expected {
        let (input_type, captured): (Option<String>, bool) = query.query_row(
            params![tx.metadata.restart_id, member.run_id, member.incarnation],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if input_type.is_some_and(|ty| ty != "null") && !captured {
            return Err(invalid(
                "missing predecessor tools for captured provider input",
            ));
        }
    }
    Ok(())
}
fn eligible(
    conn: &Connection,
    tx: &RestartTransaction,
    run: &str,
    incarnation: &str,
) -> Result<bool, StorageError> {
    if !tx
        .expected
        .iter()
        .any(|m| m.run_id == run && m.incarnation == incarnation)
    {
        return Ok(false);
    }
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM restart_expected_members m JOIN restart_components c ON c.restart_id=m.restart_id AND c.manifest_id=m.manifest_id WHERE m.restart_id=?1 AND m.run_id=?2 AND c.disposition='retry_pending')", params![tx.metadata.restart_id,run], |r| r.get(0))?)
}
impl Database {
    pub fn restart_tool_member_eligible(
        &self,
        id: &str,
        run: &str,
        incarnation: &str,
    ) -> Result<bool, StorageError> {
        let tx = load(&self.conn, id)?.ok_or_else(|| invalid("missing restart"))?;
        eligible(&self.conn, &tx, run, incarnation)
    }
    pub fn restart_tool_snapshot(
        &self,
        id: &str,
        run: &str,
        incarnation: &str,
    ) -> Result<Option<ToolSnapshot>, StorageError> {
        let raw:Option<String>=self.conn.query_row("SELECT old_snapshot_json FROM restart_run_tools WHERE restart_id=?1 AND run_id=?2 AND incarnation=?3",params![id,run,incarnation],|r|r.get(0)).optional()?;
        raw.map(|s| decode(&s)).transpose()
    }
    pub fn restart_tools_evidence(
        &self,
        id: &str,
        run: &str,
        incarnation: &str,
    ) -> Result<Option<(RestartToolsEvidence, bool)>, StorageError> {
        let raw:Option<(String,bool)>=self.conn.query_row("SELECT evidence_json,consumed FROM restart_run_tools WHERE evidence_json IS NOT NULL AND restart_id=?1 AND run_id=?2 AND incarnation=?3",params![id,run,incarnation],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        raw.map(|(s, consumed)| Ok((decode(&s)?, consumed)))
            .transpose()
    }
}
pub(super) fn save(
    conn: &Connection,
    tx: &RestartTransaction,
    e: &RestartToolsEvidence,
) -> Result<(), StorageError> {
    phase(tx.phase, RestartPhase::Adopted)?;
    if e.old_build != tx.metadata.old_build
        || tx.adopted_build.as_ref() != Some(&e.new_build)
        || !tx
            .expected
            .iter()
            .any(|m| m.run_id == e.run_id && m.incarnation == e.incarnation)
        || !eligible(conn, tx, &e.run_id, &e.incarnation)?
        || RestartToolsEvidence::compare_with_role_grants(
            e.run_id.clone(),
            e.incarnation.clone(),
            e.old_build.clone(),
            e.new_build.clone(),
            e.old.clone(),
            e.old_wire.clone(),
            e.new.clone(),
            &e.withheld,
            &e.granted,
        )? != *e
    {
        return Err(invalid("tool evidence does not match adopted capture"));
    }
    if names(&e.old.builtins)?
        .into_iter()
        .map(str::to_string)
        .collect::<BTreeSet<_>>()
        != tx.metadata.old_builtin_tool_names
    {
        return Err(invalid("old compiled tool names mismatch"));
    }
    let json = encode(e)?;
    exact_json(&json)?;
    let (old,prior):(String,Option<String>)=conn.query_row("SELECT old_snapshot_json,evidence_json FROM restart_run_tools WHERE restart_id=?1 AND run_id=?2 AND incarnation=?3",params![tx.metadata.restart_id,e.run_id,e.incarnation],|r|Ok((r.get(0)?,r.get(1)?)))?;
    if decode::<ToolSnapshot>(&old)? != e.old {
        return Err(invalid("predecessor tool snapshot mismatch"));
    }
    if let Some(prior) = prior {
        if prior == json {
            return Ok(());
        }
        return Err(invalid("tool evidence already fixed"));
    }
    conn.execute("UPDATE restart_run_tools SET evidence_json=?4 WHERE restart_id=?1 AND run_id=?2 AND incarnation=?3",params![tx.metadata.restart_id,e.run_id,e.incarnation,json])?;
    Ok(())
}
pub(super) fn consume(
    conn: &Connection,
    tx: &RestartTransaction,
    run: &str,
    incarnation: &str,
) -> Result<(), StorageError> {
    phase(tx.phase, RestartPhase::Adopted)?;
    if !eligible(conn, tx, run, incarnation)? {
        return Err(invalid(
            "tool boundary member is not pending in this transaction",
        ));
    }
    if conn.execute("UPDATE restart_run_tools SET consumed=1 WHERE restart_id=?1 AND run_id=?2 AND incarnation=?3 AND consumed=0 AND json_extract(evidence_json,'$.boundary')=1",params![tx.metadata.restart_id,run,incarnation])?!=1 {return Err(invalid("tool boundary unavailable or already consumed"));}
    Ok(())
}
