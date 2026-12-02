use super::*;

fn put(catalog: &mut JobCatalog, run: &str, uid: &str, thread: &str, seq: u64) {
    catalog.insert(
        serde_json::from_value(serde_json::json!({
            "thread": thread, "run": run, "job_uid": uid, "handle": "job-1",
            "state": "running", "observed_seq": seq.to_string(),
        }))
        .unwrap(),
    );
}

// Given: jobs of two runs and two threads, all with the same handle, observed in a different
//        order than their ids sort
// When: the jobs of one run are asked for
// Then: only that run's jobs of that thread are returned, the one the host observed last first
#[test]
fn the_jobs_of_a_run_are_its_own_whatever_the_handle_and_newest_first() {
    let mut catalog = JobCatalog::default();
    put(&mut catalog, "run-a", "uid-1", "thread", 5);
    put(&mut catalog, "run-a", "uid-2", "thread", 9);
    put(&mut catalog, "run-b", "uid-3", "thread", 7);
    put(&mut catalog, "run-a", "uid-4", "other", 11);
    let thread = ThreadId::new("thread").unwrap();
    let ids = |run: &str| -> Vec<String> {
        catalog
            .of_run(&thread, &RunId::new(run).unwrap())
            .iter()
            .map(|job| job.job_uid.clone())
            .collect()
    };
    assert_eq!(ids("run-a"), ["uid-2", "uid-1"]);
    assert_eq!(ids("run-b"), ["uid-3"]);
    assert!(ids("run-c").is_empty());
}
