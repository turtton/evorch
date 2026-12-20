//! Fixed test pipeline. Every process is launched from the verified owner,
//! never by another process in the container or by reading its output.
use super::*;
use windows_sys::Win32::System::JobObjects::IsProcessInJob;

#[test]
fn both_ends_of_the_pipeline_are_independent_restricted_primaries() {
    let root = tempfile::tempdir().unwrap();
    let profile = Profile::new().unwrap();
    let stage = fixture_with(&root.path().join("job"), profile.id);
    let fixture = fixture::install(&stage, "pipeline", &[]);
    let shell = Shell::installed().unwrap();
    let (input, unused) = io::pipe().unwrap();
    drop(unused);
    let (rx, tx) = io::pipe().unwrap();
    let (result, out) = io::pipe().unwrap();
    let (diagnostics, err) = io::pipe().unwrap();

    let producer = Suspended::create(
        &stage,
        Program::Script(&shell, "echo pipeline-marker!".as_ref()),
        &input,
        &tx,
        &err,
    )
    .unwrap();
    producer.verify(&stage).unwrap();
    let consumer = Suspended::in_job(
        &stage,
        Program::Fixture(&fixture),
        &rx,
        &out,
        &err,
        producer.job.try_clone().unwrap(),
        process::Children::Restricted,
    )
    .unwrap();
    consumer.verify(&stage).unwrap();
    let mut member = 0;
    // SAFETY: both handles refer to the live, suspended launches above.
    let ok = unsafe {
        IsProcessInJob(
            consumer.process.as_raw_handle(),
            producer.job.as_raw_handle(),
            &mut member,
        )
    };
    assert_ne!(ok, 0);
    assert_ne!(member, 0);
    drop((input, rx, tx, out, err));

    let drain = |pipe: io::PipeReader| {
        std::thread::spawn(move || {
            let mut bytes = vec![];
            pipe.take(8192).read_to_end(&mut bytes).unwrap();
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let output = drain(result);
    let error = drain(diagnostics);
    let deadline = Instant::now() + Duration::from_secs(15);
    consumer.resume().unwrap();
    producer.resume().unwrap();
    let first = producer.wait(deadline.saturating_duration_since(Instant::now()));
    // The consumer waits for EOF as well as the marker. Extra inherited
    // write ends, including its own copy, would keep this blocked.
    let second = consumer.wait(deadline.saturating_duration_since(Instant::now()));
    producer.retire().unwrap();
    consumer.retire().unwrap();
    let out = output.join().unwrap();
    let err = error.join().unwrap();
    assert_eq!(first.unwrap(), 0, "{out} {err}");
    assert_eq!(second.unwrap(), 0, "{out} {err}");
    assert!(
        out.contains("pipeline completed") && err.is_empty(),
        "{out} {err}"
    );
    drop((producer, consumer, fixture, shell, stage));
    profile.close().unwrap();
    root.close().unwrap();
}

#[test]
fn partial_launch_never_releases_a_suspended_producer() {
    let root = tempfile::tempdir().unwrap();
    let profile = Profile::new().unwrap();
    let stage = fixture_with(&root.path().join("job"), profile.id);
    let shell = Shell::installed().unwrap();
    let (input, _hold) = io::pipe().unwrap();
    let (rx, tx) = io::pipe().unwrap();
    let (_read, err) = io::pipe().unwrap();
    let script = r#"echo unapproved>"%EVORCH_TEST_SCRATCH%\marker""#;
    let producer = Suspended::create(
        &stage,
        Program::Script(&shell, script.as_ref()),
        &input,
        &tx,
        &err,
    )
    .unwrap();
    producer.verify(&stage).unwrap();
    let process = producer.process.try_clone().unwrap();
    let _retained = producer.job.try_clone().unwrap();
    let failed = Suspended::in_job(
        &stage,
        Program::Script(&shell, "bad\0argument".as_ref()),
        &rx,
        &err,
        &err,
        producer.job.try_clone().unwrap(),
        process::Children::Restricted,
    );
    assert!(matches!(failed, Err(e) if e.kind() == io::ErrorKind::InvalidInput));
    drop(producer);
    require_gone(&process);
    assert!(!stage.scratch.join("marker").try_exists().unwrap());
    drop(stage);
    profile.close().unwrap();
    root.close().unwrap();
}
