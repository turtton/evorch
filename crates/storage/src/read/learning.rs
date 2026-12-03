use rusqlite::{Connection, OptionalExtension, params};

use crate::repo::run_messages::{self, corrupt};
use crate::{Database, StorageError};

pub(crate) const MAX_RUNS: usize = 128;
pub(crate) const MAX_BYTES: i64 = 16 * 1024 * 1024;
pub(crate) const INITIAL_MESSAGES_PER_RUN: usize = 64;

/// A learning-specific read; unlike `learning_lineage_contexts`, this can omit
/// whole messages and runs. It does not include restored configuration or checkpoints.
pub struct LearningWindow {
    pub primary_phase: String,
    pub runs: Vec<LearningWindowRun>,
    pub omitted_runs: usize,
}

pub struct LearningWindowRun {
    pub run_id: String,
    pub parent_run_id: Option<String>,
    pub phase: String,
    pub revision: u64,
    pub message_count: usize,
    /// Selected messages in chronological order, paired with their original ordinal.
    pub messages: Vec<(usize, serde_json::Value)>,
}

pub(crate) struct RunMeta {
    pub(crate) id: String,
    pub(crate) parent: Option<String>,
    pub(crate) phase: String,
    pub(crate) revision: u64,
    pub(crate) count: usize,
    pub(crate) excluded: bool,
}

impl RunMeta {
    pub(crate) fn with_messages(
        self,
        messages: Vec<(usize, serde_json::Value)>,
    ) -> LearningWindowRun {
        LearningWindowRun {
            run_id: self.id,
            parent_run_id: self.parent,
            phase: self.phase,
            revision: self.revision,
            message_count: self.count,
            messages,
        }
    }
}

impl Database {
    /// Freeze the listed root trees in one read transaction. The caller supplies
    /// the authoritative root list (a goal may span several threads after handoff).
    pub fn learning_window(
        &self,
        primary: &str,
        related: &[String],
    ) -> Result<LearningWindow, StorageError> {
        run_messages::read_snapshot(&self.conn, || read_window(&self.conn, primary, related))
    }
}

pub(crate) fn read_window(
    conn: &Connection,
    primary: &str,
    related: &[String],
) -> Result<LearningWindow, StorageError> {
    let roots = std::iter::once(primary).chain(related.iter().map(String::as_str));
    let primary_phase = {
        let mut stmt = conn.prepare_cached(
            "SELECT parent_run_id, terminal_phase FROM run_contexts WHERE run_id = ?1 \
             AND NOT EXISTS (SELECT 1 FROM run_tombstones WHERE run_id = ?1)",
        )?;
        let mut primary_phase = None;
        for root in roots.clone() {
            let (parent, phase): (Option<String>, String) = stmt
                .query_row([root], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?
                .ok_or_else(|| corrupt(root, "learning root is missing or deleted"))?;
            if parent.is_some() {
                return Err(corrupt(root, "learning root has a parent"));
            }
            if root == primary {
                primary_phase = Some(phase);
            }
        }
        primary_phase.expect("roots starts with primary")
    };

    let mut stmt = conn.prepare(
        "WITH RECURSIVE roots(run_id) AS (SELECT value FROM json_each(?1)), \
         tree(run_id) AS (SELECT run_id FROM roots \
            UNION SELECT child.run_id FROM run_contexts child JOIN tree ON child.parent_run_id = tree.run_id \
            WHERE child.run_id NOT IN (SELECT run_id FROM run_tombstones)) \
         SELECT c.run_id, c.parent_run_id, c.terminal_phase, c.snapshot_revision, c.message_count, \
                c.body_format, c.messages_len, c.checkpoints_len, c.config_len, c.non_restorable_reason \
         FROM run_contexts c JOIN tree USING(run_id) \
         ORDER BY CASE WHEN c.run_id = ?2 THEN 0 WHEN c.run_id IN roots THEN 1 ELSE 2 END, \
                  CASE WHEN c.run_id NOT IN roots THEN c.updated_at_ns END DESC, c.run_id",
    )?;
    let root_ids = run_messages::to_json(&serde_json::Value::from_iter(roots))?;
    let mut rows = stmt.query(params![root_ids, primary])?;
    let mut count = 0;
    let mut eligible = 0;
    let mut bytes = 0_i64;
    let mut first = Vec::new();
    let mut selected = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if row.get::<_, i64>(5)? != run_messages::BODY_FORMAT {
            return Err(StorageError::ConversionRequired {
                found: 0,
                detail: "a learning run header is not in the current body format",
            });
        }
        let messages_len: i64 = row.get(6)?;
        let checkpoints_len: i64 = row.get(7)?;
        let config_len: i64 = row.get(8)?;
        if messages_len < 2 || checkpoints_len <= 0 || config_len <= 0 {
            return Err(corrupt(&id, "invalid body lengths in learning header"));
        }
        let meta = RunMeta {
            id,
            parent: row.get(1)?,
            phase: row.get(2)?,
            revision: row.get(3)?,
            count: row.get(4)?,
            excluded: internal(row.get::<_, Option<String>>(9)?.as_deref()),
        };
        run_messages::validate_message_metadata(conn, &meta.id, meta.count, messages_len)?;
        count += 1;
        bytes = bytes
            .saturating_add(messages_len)
            .saturating_add(checkpoints_len)
            .saturating_add(config_len);
        if count <= MAX_RUNS && bytes <= MAX_BYTES {
            first.push(meta);
        } else {
            if !first.is_empty() {
                selected.extend(first.drain(..).filter(|meta| !meta.excluded));
                eligible = selected.len();
            }
            if !meta.excluded {
                eligible += 1;
                if selected.len() < MAX_RUNS {
                    selected.push(meta);
                }
            }
        }
    }

    if count <= MAX_RUNS && bytes <= MAX_BYTES {
        let mut runs = Vec::new();
        for meta in first {
            let header = run_messages::header(conn, &meta.id)?
                .ok_or_else(|| corrupt(&meta.id, "learning run disappeared"))?;
            let record = run_messages::assemble(conn, header)?;
            // Use the resolved config as before, even for excluded runs.
            if internal(
                run_messages::reason_of(&run_messages::parse_config(&record.config_json)?)
                    .as_deref(),
            ) {
                continue;
            }
            let messages: Vec<_> = serde_json::from_str(&record.messages_json)
                .map_err(|error| corrupt(&meta.id, error))?;
            runs.push(meta.with_messages(messages.into_iter().enumerate().collect()));
        }
        return Ok(LearningWindow {
            primary_phase,
            runs,
            omitted_runs: 0,
        });
    }

    // In the overflow path the metadata above is validated even for omitted runs,
    // but latent corruption in unexpanded bodies is not checked.
    let omitted_runs = eligible - selected.len();
    let ordinals = allocate(conn, &selected, MAX_BYTES)?;
    let mut runs = Vec::new();
    for (meta, ordinals) in selected.into_iter().zip(ordinals) {
        let messages = ordinals
            .into_iter()
            .rev()
            .map(|ordinal| {
                Ok((
                    ordinal,
                    run_messages::load_learning_message(conn, &meta.id, ordinal)?,
                ))
            })
            .collect::<Result<_, StorageError>>()?;
        runs.push(meta.with_messages(messages));
    }
    Ok(LearningWindow {
        primary_phase,
        runs,
        omitted_runs,
    })
}

pub(crate) fn internal(reason: Option<&str>) -> bool {
    reason.is_some_and(|reason| reason.contains("learning_purpose"))
}

fn allocate(
    conn: &Connection,
    runs: &[RunMeta],
    byte_limit: i64,
) -> Result<Vec<Vec<usize>>, StorageError> {
    let mut budget = byte_limit - 2 * runs.len() as i64; // array brackets for each run
    let mut before: Vec<_> = runs.iter().map(|run| run.count).collect();
    let mut selected = vec![Vec::new(); runs.len()];
    // Sweep one message at a time in priority order. No run goes beyond its
    // initial allocation until every other run has had that many opportunities.
    for rounds in [INITIAL_MESSAGES_PER_RUN, usize::MAX] {
        for _ in 0..rounds {
            let mut progress = false;
            for ((run, before), selected) in runs.iter().zip(&mut before).zip(&mut selected) {
                let comma = i64::from(!selected.is_empty());
                if *before == 0 || budget <= comma {
                    continue;
                }
                if let Some((ordinal, len)) =
                    run_messages::next_learning_message(conn, &run.id, *before, budget - comma)?
                {
                    selected.push(ordinal);
                    *before = ordinal;
                    budget -= len + comma;
                    progress = true;
                } else {
                    // Budget can only shrink, so this run cannot make more progress.
                    *before = 0;
                }
            }
            if !progress {
                return Ok(selected);
            }
        }
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::run_messages::fixtures::{insert, record};
    use serde_json::{Value, json};

    fn message(text: &str) -> Value {
        json!({"role":"user","content":[{"type":"text","text":text}]})
    }

    #[test]
    fn learning_window_shares_the_budget_before_extending_toward_older_messages() {
        let db = Database::open_in_memory().unwrap();
        let text = message("fit");
        let size = text.to_string().len() as i64;
        let runs: Vec<_> = ["root", "child"]
            .into_iter()
            .map(|id| {
                let mut row = record(id);
                row.messages_json = json!(vec![&text; 90]).to_string();
                insert(&db.conn, &row, 1);
                RunMeta {
                    id: id.into(),
                    parent: None,
                    phase: row.terminal_phase,
                    revision: 1,
                    count: 90,
                    excluded: false,
                }
            })
            .collect();
        // Exactly 129 messages across two arrays. The remainder goes to the root,
        // but not before the child has received its initial allocation.
        let selected = allocate(&db.conn, &runs, 129 * (size + 1) + 2).unwrap();
        assert_eq!(selected[0], (25..90).rev().collect::<Vec<_>>());
        assert_eq!(selected[1], (26..90).rev().collect::<Vec<_>>());
    }

    #[test]
    fn learning_window_preserves_full_evidence_then_prioritizes_a_129_run_tree() {
        let db = Database::open_in_memory().unwrap();
        let mut primary = record("primary");
        let messages: Vec<_> = (0..70)
            .map(|ordinal| message(&format!("m{ordinal}")))
            .collect();
        primary.messages_json = json!(messages).to_string();
        insert(&db.conn, &primary, 53);
        insert(&db.conn, &record("related"), 22);
        for index in 0..126 {
            let mut child = record(&format!("child-{index:03}"));
            child.parent_run_id = Some("primary".into());
            insert(&db.conn, &child, 1);
        }
        let related = ["related".into()];
        let full = db.learning_window("primary", &related).unwrap();
        assert_eq!(full.runs.len(), 128);
        assert_eq!(full.omitted_runs, 0);
        assert_eq!(full.runs[0].revision, 53);
        assert_eq!(
            full.runs[0].messages,
            messages.into_iter().enumerate().collect::<Vec<_>>()
        );

        let mut latest = record("child-new");
        latest.parent_run_id = Some("related".into());
        latest.updated_at_ns = 2;
        insert(&db.conn, &latest, 1);
        insert(&db.conn, &record("unrelated"), 1);
        let window = db.learning_window("primary", &related).unwrap();
        assert_eq!(window.runs.len(), 128);
        assert_eq!(window.omitted_runs, 1);
        assert_eq!(
            window.runs[0].messages.len(),
            70,
            "use leftover slots after the initial 64"
        );
        let ids: Vec<_> = window.runs.iter().map(|run| run.run_id.as_str()).collect();
        assert_eq!(&ids[..3], &["primary", "related", "child-new"]);
        assert_eq!(ids[127], "child-124");
        assert!(
            db.learning_lineage_contexts(&["primary".into(), "related".into()])
                .is_err()
        );
        for invalid in ["child-new", "absent"] {
            assert!(db.learning_window("primary", &[invalid.into()]).is_err());
        }
        db.conn
            .execute(
                "INSERT INTO run_tombstones VALUES ('related', 'thread', 'family')",
                [],
            )
            .unwrap();
        assert!(db.learning_window("primary", &related).is_err());
    }

    #[test]
    fn learning_window_skips_an_oversize_body_before_restoring_escaped_evidence() {
        let db = Database::open_in_memory().unwrap();
        let mut root = record("root");
        let escaped = message(&"\u{001a}\"\\文".repeat(2048));
        root.messages_json =
            json!([message("old evidence"), message("oversized"), escaped]).to_string();
        root.checkpoints_json = "[\"never read on overflow\"]".into();
        insert(&db.conn, &root, 8);
        // Model a whole message larger than the budget using its metadata.
        // Poison its skeleton and the checkpoint to detect any eager restoration.
        db.conn.execute_batch(
            "UPDATE run_contexts SET messages_len = messages_len + 16777216, checkpoints_json = 'invalid';
             UPDATE run_messages SET plain_len = plain_len + 16777216, skeleton = x'00' WHERE ordinal = 1;",
        ).unwrap();

        let window = db.learning_window("root", &[]).unwrap();
        let run = &window.runs[0];
        assert_eq!(run.message_count, 3);
        assert_eq!(
            run.messages,
            vec![(0, message("old evidence")), (2, escaped)]
        );
        db.conn
            .execute(
                "UPDATE run_messages SET msg_sha256 = zeroblob(32) WHERE ordinal = 2",
                [],
            )
            .unwrap();
        assert!(
            db.learning_window("root", &[])
                .err()
                .unwrap()
                .to_string()
                .contains("SHA-256")
        );
        db.conn
            .execute("DELETE FROM run_messages WHERE ordinal = 1", [])
            .unwrap();
        assert!(
            db.learning_window("root", &[])
                .err()
                .unwrap()
                .to_string()
                .contains("metadata")
        );
    }
}
