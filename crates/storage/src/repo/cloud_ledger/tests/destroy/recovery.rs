//! Acceptance tests of what a restore is told of a thread's environments and of the read that
//! does not go through the writer (U3b-4b PR-b).

use std::sync::{Arc, Barrier};

use super::*;
use crate::StorageHandle;
use crate::cloud_ledger::{
    EnvironmentsUnknown, NewCloudDispatch, RecoveryEnvironment, hold_dispatch_commit,
};

fn entry(incarnation: Option<u32>, env: Option<&str>, state: State) -> IncarnationStateEntry {
    IncarnationStateEntry {
        incarnation,
        env: env.map(|name| (ProviderTag::Fly, name.into())),
        state,
    }
}

fn told(incarnations: Vec<IncarnationStateEntry>) -> ThreadCloudIncarnations {
    ThreadCloudIncarnations {
        binding: BindingPresence::Bound,
        incarnations,
        unattributed_rows: false,
    }
}

fn environment(env_name: &str, incarnation: u64, state: State) -> RecoveryEnvironment {
    RecoveryEnvironment {
        env_name: env_name.into(),
        incarnation,
        state,
    }
}

// T1
// Given: listings with readable rows, with rows that cannot be identified and with none
// When: the environments of each are asked for
// Then: readable, unknown and none are told apart
#[test]
fn a_listing_tells_readable_unknown_and_none_apart() {
    let readable = [
        entry(Some(1), Some("env-1"), State::Live),
        entry(Some(2), Some("env-2"), State::DestroyConfirmed),
        entry(Some(u32::MAX), Some("env-3"), State::Unknown),
    ];
    assert_eq!(
        told(readable.to_vec()).recovery_environments(),
        Ok(vec![
            environment("env-1", 1, State::Live),
            environment("env-2", 2, State::DestroyConfirmed),
            environment("env-3", 4_294_967_295, State::Unknown),
        ])
    );

    for unidentified in [
        entry(None, Some("env-4"), State::Unknown),
        entry(Some(4), None, State::Unknown),
    ] {
        let mut listing = told(vec![readable[0].clone(), unidentified]);
        assert_eq!(
            listing.recovery_environments(),
            Err(EnvironmentsUnknown::UnidentifiedRow)
        );
        listing.unattributed_rows = true;
        assert_eq!(
            listing.recovery_environments(),
            Err(EnvironmentsUnknown::UnattributedRows)
        );
    }

    for binding in [
        BindingPresence::Absent,
        BindingPresence::Bound,
        BindingPresence::Unreadable,
    ] {
        let mut listing = ThreadCloudIncarnations {
            binding,
            ..told(Vec::new())
        };
        assert_eq!(listing.recovery_environments(), Ok(Vec::new()));
        listing.unattributed_rows = true;
        assert_eq!(
            listing.recovery_environments(),
            Err(EnvironmentsUnknown::UnattributedRows)
        );
    }
}

/// What the read and the writer answer for a thread, which must be the same.
fn both(handle: &StorageHandle, thread_id: &str) -> ThreadCloudIncarnations {
    let read = handle.read_cloud_thread_incarnations(thread_id).unwrap();
    assert_eq!(
        read,
        handle.cloud_thread_incarnations(thread_id.into()).unwrap(),
        "{thread_id}"
    );
    read
}

// T2
// Given: a lane in each state, and a thread without a binding
// When: each is read without the writer and through it, before and after a reopen, and then
// with rows that cannot be identified, attributed or read
// Then: both answer alike; a broken row of one thread leaves the others alone, a blob thread
// ID makes every thread unknown, and a missing table is an error
#[test]
fn the_read_answers_as_the_writer_does() {
    let (f, db) = ready(5);
    close_of(&db, 2);
    destroy(&db, lane_target(3), by_human()).unwrap();
    let confirmed = destroy(&db, lane_target(4), by_human()).unwrap();
    answer(&db, confirmed.op_id, DestroyOutcomeTag::Confirmed).unwrap();
    // A destroy of lane 5 whose provider cannot be read.
    let at = epoch(&db).0;
    plant_destroy(
        &db,
        &format!("101,'lane','future','zzz','thread-5',1,'human','cli','c',{at},1"),
    );
    let states = [
        State::Live,
        State::Closing,
        State::DestroyRecorded,
        State::DestroyConfirmed,
        State::Unknown,
    ];

    let told_of_each = |handle: &StorageHandle| {
        for (lane, state) in (1..).zip(states) {
            assert_eq!(
                both(handle, &thread(lane)).recovery_environments(),
                Ok(vec![environment(&format!("env-{lane}"), 1, state)])
            );
        }
        let unbound = both(handle, &thread(9));
        assert_eq!(unbound.binding, BindingPresence::Absent);
        assert_eq!(unbound.recovery_environments(), Ok(Vec::new()));
    };
    let storage = Storage::open(f.config.clone()).unwrap();
    told_of_each(&storage.handle());
    storage.close();
    let storage = Storage::open(f.config.clone()).unwrap();
    let handle = storage.handle();
    told_of_each(&handle);

    let second = both(&handle, &thread(2));
    corrupt(
        &db.conn,
        "cloud_incarnations",
        "UPDATE cloud_incarnations SET env_name=X'00' WHERE thread_id='thread-1'",
    );
    assert_eq!(
        both(&handle, &thread(1)).recovery_environments(),
        Err(EnvironmentsUnknown::UnidentifiedRow)
    );
    assert_eq!(both(&handle, &thread(2)), second);

    plant(
        &db.conn,
        "cloud_incarnations",
        &format!("INSERT INTO cloud_incarnations VALUES (X'00',1,'fly','lost',{at},1)"),
    );
    for lane in [1, 2, 9] {
        assert_eq!(
            both(&handle, &thread(lane)).recovery_environments(),
            Err(EnvironmentsUnknown::UnattributedRows),
            "lane {lane}"
        );
    }

    db.conn
        .execute_batch("DROP TABLE cloud_destroy_ops")
        .unwrap();
    assert!(handle.read_cloud_thread_incarnations(&thread(2)).is_err());
    storage.close();
}

// T3
// Given: a writer held inside a write transaction, before its commit
// When: a lane is read without the writer
// Then: the read answers with what was committed; the writer is released only after it returned
#[test]
fn the_read_does_not_wait_for_a_held_writer() {
    const RECORD: &str = "00000000-0000-4000-8000-0000000b4b03";
    let (f, _db) = ready(1);
    let storage = Storage::open(f.config.clone()).unwrap();
    let handle = storage.handle();
    let committed = handle.cloud_thread_incarnations(thread(1)).unwrap();

    let barrier = Arc::new(Barrier::new(2));
    hold_dispatch_commit(RECORD, Arc::clone(&barrier));
    let writing = handle.clone();
    let writer = std::thread::spawn(move || {
        writing.record_cloud_dispatch(NewCloudDispatch {
            record_id: RECORD.into(),
            run_id: "run".into(),
            interruption: "interruption".into(),
            call_id: "call".into(),
            parent_call_id: None,
            tool: "read".into(),
            env_id: "env-1".into(),
            incarnation: 1,
            at_ns: 1,
        })
    });
    barrier.wait();
    let read = handle.read_cloud_thread_incarnations(&thread(1));
    // Released before the assertions, so that a failure does not leave the writer held.
    barrier.wait();
    writer.join().unwrap().unwrap().unwrap();
    assert_eq!(read.unwrap(), committed);
    storage.close();
}
