//! Exercise the production two-process supervisor with fixed programs.
//! Neither process is authorized to launch the other.
use super::*;
use crate::job::{PipeSession, Pipes};
use windows_sys::Win32::System::JobObjects::IsProcessInJob;

struct Pair {
    owner: PipeSession,
    pipes: Pipes,
    producer: OwnedHandle,
    consumer: OwnedHandle,
}
impl Pair {
    fn new(stage: &Stage, a: Program<'_>, b: Program<'_>) -> Self {
        let mut owner = PipeSession::default();
        let mut handles = None;
        let pipes = owner
            .start_pipeline(
                |input, output, error| Suspended::create(stage, a, input, output, error),
                |input, output, error, job| {
                    Suspended::in_job(
                        stage,
                        b,
                        input,
                        output,
                        error,
                        job,
                        process::Children::Restricted,
                    )
                },
                |producer, consumer| {
                    producer.verify(stage)?;
                    consumer.verify(stage)?;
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
                    handles = Some((producer.process.try_clone()?, consumer.process.try_clone()?));
                    Ok(())
                },
            )
            .unwrap();
        let (producer, consumer) = handles.unwrap();
        Self {
            owner,
            pipes,
            producer,
            consumer,
        }
    }

    fn run(mut self) -> (u32, Vec<u8>, Vec<u8>) {
        let drain = |pipe: io::PipeReader| {
            std::thread::spawn(move || {
                let mut bytes = vec![];
                pipe.take(512 * 1024).read_to_end(&mut bytes).unwrap();
                bytes
            })
        };
        let output = drain(self.pipes.output);
        let error = drain(self.pipes.error);
        drop(self.pipes.input);
        self.owner.resume().unwrap();
        let result = self.owner.wait(Duration::from_secs(15));
        self.owner.finish().unwrap();
        assert!(self.pipes.group.leader().is_none());
        require_gone(&self.producer);
        require_gone(&self.consumer);
        let out = output.join().unwrap();
        let err = error.join().unwrap();
        (result.unwrap(), out, err)
    }
}

#[test]
fn both_ends_of_the_pipeline_are_independent_restricted_primaries() {
    for (mode, script) in [
        ("pipeline", "echo pipeline-marker!"),
        ("root-duplex", "echo ready"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let profile = Profile::new().unwrap();
        let stage = fixture_with(&root.path().join("job"), profile.id);
        let fixture = fixture::install(&stage, mode, &[]);
        let shell = Shell::installed().unwrap();
        let (code, out, err) = Pair::new(
            &stage,
            Program::Script(&shell, script.as_ref()),
            Program::Fixture(&fixture),
        )
        .run();
        let text = String::from_utf8_lossy(&out);
        assert_eq!(code, 0, "{text} {}", String::from_utf8_lossy(&err));
        if mode == "pipeline" {
            // The consumer waits for EOF as well as the marker. Any extra
            // inherited writer, including its own, would keep it blocked.
            assert!(text.contains("pipeline completed") && err.is_empty());
        } else {
            assert!(text.contains(&"x".repeat(131072)) && text.contains("done"));
            assert_eq!(err, vec![b'e'; 131072]);
        }
        drop((fixture, shell, stage));
        profile.close().unwrap();
        root.close().unwrap();
    }
}

#[test]
fn partial_launch_never_releases_a_suspended_producer() {
    let root = tempfile::tempdir().unwrap();
    let profile = Profile::new().unwrap();
    let stage = fixture_with(&root.path().join("job"), profile.id);
    let shell = Shell::installed().unwrap();
    let script = r#"echo unapproved>"%EVORCH_SCRATCH%\marker""#;
    let mut owner = PipeSession::default();
    let mut retained = None;
    let failed = owner.start_pipeline(
        |input, output, error| {
            let producer = Suspended::create(
                &stage,
                Program::Script(&shell, script.as_ref()),
                input,
                output,
                error,
            )?;
            retained = Some((producer.process.try_clone()?, producer.job.try_clone()?));
            Ok(producer)
        },
        |input, output, error, job| {
            Suspended::in_job(
                &stage,
                Program::Script(&shell, "bad\0argument".as_ref()),
                input,
                output,
                error,
                job,
                process::Children::Restricted,
            )
        },
        |_, _| panic!("verification after a failed launch"),
    );
    assert!(matches!(failed, Err(e) if e.kind() == io::ErrorKind::InvalidInput));
    assert!(owner.resume().is_err());
    owner.finish().unwrap();
    require_gone(&retained.unwrap().0);
    assert!(!stage.scratch.join("marker").try_exists().unwrap());
    drop(stage);
    profile.close().unwrap();
    root.close().unwrap();
}

#[test]
fn failed_resume_keeps_cleanup_proof_only_when_the_consumer_ran() {
    for fail_at in [1, 2] {
        let root = tempfile::tempdir().unwrap();
        let profile = Profile::new().unwrap();
        let stage = fixture_with(&root.path().join("job"), profile.id);
        let shell = Shell::installed().unwrap();
        let script = r#"echo unapproved>"%EVORCH_SCRATCH%\marker""#;
        let mut pair = Pair::new(
            &stage,
            Program::Script(&shell, script.as_ref()),
            Program::Script(&shell, "set /p answer=".as_ref()),
        );
        let mut calls = 0;
        let failed = pair.owner.resume_with(|| {
            calls += 1;
            if calls == fail_at {
                Err(io::ErrorKind::Interrupted.into())
            } else {
                Ok(())
            }
        });
        assert!(matches!(failed,Err(e) if e.kind()==io::ErrorKind::Interrupted));
        assert_eq!(calls, fail_at);
        assert_eq!(pair.owner.resumed(), fail_at == 2);
        assert!(pair.owner.resume().is_err());
        assert!(pair.owner.wait(Duration::ZERO).is_err());
        pair.owner.finish().unwrap();
        require_gone(&pair.producer);
        require_gone(&pair.consumer);
        assert!(pair.pipes.group.leader().is_none());
        assert!(!stage.scratch.join("marker").try_exists().unwrap());
        drop((pair, stage));
        profile.close().unwrap();
        root.close().unwrap();
    }
}

#[test]
fn early_consumer_exit_does_not_leave_a_blocked_producer() {
    let root = tempfile::tempdir().unwrap();
    let profile = Profile::new().unwrap();
    let parent = root.path().join("job");
    let stage = fixture_with(&parent, profile.id);
    fs::write(parent.join("bulk.txt"), vec![b'x'; 131072]).unwrap();
    stage
        .stage_file(
            &crate::open_private(&parent).unwrap(),
            Path::new("bulk.txt"),
            131072,
        )
        .unwrap();
    let shell = Shell::installed().unwrap();
    // The consumer never reads. A stray copy of the read end would leave
    // the producer waiting indefinitely once the buffer was full.
    let (code, _, _) = Pair::new(
        &stage,
        Program::Script(&shell, "type bulk.txt".as_ref()),
        Program::Script(&shell, "exit 3".as_ref()),
    )
    .run();
    assert_ne!(code, 0);
    drop(stage);
    profile.close().unwrap();
    root.close().unwrap();
}
