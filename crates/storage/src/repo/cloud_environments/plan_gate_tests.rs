use rusqlite::Connection;

use super::tests::{Fixture, cloud, count, creation_counts, linked, new_lane, retry_of};
use super::*;
use crate::Database;
use crate::conversation_plan::PlanLinkOutcome;
use crate::lanes::LanePolicy;
use crate::plan_write_gate::{PlanWriteGate, PlanWritePoint, PlanWriteResolution};

// Given: a plan-linked cloud lane whose new leaf makes a plan revision
// When: the process stops before or after that commit, reopens and retries the same request
// Then: the lane, leaf and binding are all absent or all present, and the retry ends with one
// of each
#[test]
fn a_stop_around_the_revision_commit_keeps_lane_and_binding_together() {
    for point in [PlanWritePoint::BeforeCommit, PlanWritePoint::AfterCommit] {
        let f = Fixture::new();
        let gate = PlanWriteGate::new();
        gate.arm(point);
        let writer = {
            let gate = gate.clone();
            let config = f.config.clone();
            std::thread::spawn(move || {
                let db = Database::open(&config).unwrap();
                crate::plan_write_gate::install(gate);
                let new = new_lane(1, LanePolicy::Attached);
                linked(&db, &config, &new, None, Some(&cloud())).map(|_| ())
            })
        };
        assert_eq!(gate.wait_reached(), point);
        let committed = point == PlanWritePoint::AfterCommit;
        let expected = if committed { [1; 5] } else { [0; 5] };
        let observer = Connection::open(&f.config.db_path).unwrap();
        assert_eq!(creation_counts(&observer), expected, "{point:?}");
        drop(observer);
        gate.resolve(PlanWriteResolution::Stop);
        assert!(writer.join().unwrap().is_err(), "{point:?}");

        let db = f.db();
        assert_eq!(creation_counts(&db.conn), expected, "{point:?}");
        let retry = retry_of(1, LanePolicy::Attached);
        let again = linked(&db, &f.config, &retry, None, Some(&cloud())).unwrap();
        assert_eq!(again.creation.created, !committed);
        assert!(matches!(
            again.applied.unwrap().link,
            Some(PlanLinkOutcome::Bound { .. } | PlanLinkOutcome::AlreadyBound { .. })
        ));
        // Without the first commit the retry is the creation, with its own IDs and time.
        let (lane_id, thread_id, bound_at_ns) = if committed {
            ("lane-1", "thread-1", 7)
        } else {
            ("lane-1-retry", "thread-1-retry", 999)
        };
        let stored = CloudBindingRead::Bound(CloudBinding {
            thread_id: thread_id.into(),
            lane_id: lane_id.into(),
            provider: ProviderTag::Fly,
            project_key: cloud().project_key,
            bound_at_ns,
            destroy: None,
        });
        assert_eq!(
            all_bindings(&db.conn).unwrap(),
            std::slice::from_ref(&stored)
        );
        let whole = [
            "lanes",
            "conversation_plan_links",
            "conversation_plan_history",
        ]
        .map(|table| count(&db.conn, table));
        assert_eq!(whole, [1; 3], "{point:?}");

        if committed {
            let refused = linked(&db, &f.config, &retry, None, None);
            assert!(matches!(
                refused,
                Err(StorageError::LaneConflict(
                    LaneConflictReason::CreationKeyReused
                ))
            ));
            assert_eq!(all_bindings(&db.conn).unwrap(), [stored]);
        }
    }
}
