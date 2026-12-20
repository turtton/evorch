//! Diagnose each stage separately. A direct program cannot qualify the shell.
use super::*;
use std::io::Write;

fn with_stage(test: impl FnOnce(&Stage)) {
    let root = tempfile::tempdir().unwrap();
    let profile = Profile::new().unwrap();
    let stage = fixture_with(&root.path().join("job"), profile.id);
    test(&stage);
    drop(stage);
    profile.close().unwrap();
    root.close().unwrap();
}

fn command(stage: &Stage, script: &str, expected: u32) -> String {
    let now = Instant::now();
    let (code, output) = session(stage, script);
    assert_eq!(
        code,
        expected,
        "{script} after {:?}: {output}",
        now.elapsed()
    );
    output
}

#[test]
fn shell_builtin_echo() {
    with_stage(|stage| {
        assert_eq!(command(stage, "echo marker!", 0).trim(), "marker!");
    });
}

#[test]
fn shell_cwd_reads_snapshot() {
    with_stage(|stage| {
        assert_eq!(command(stage, "type input.txt", 0).trim(), "確認済み");
    });
}

#[test]
fn shell_profile_aliases_point_to_scratch() {
    with_stage(|stage| {
        for name in ["TEMP", "TMP", "USERPROFILE"] {
            let check = format!(r#"if /i not "%{name}%"=="%EVORCH_TEST_SCRATCH%" exit /b 25"#);
            command(stage, &check, 0);
        }
    });
}

fn redirect(name: &str) {
    with_stage(|stage| {
        let script = format!(r#"echo marker!>"%EVORCH_TEST_SCRATCH%\{name}""#);
        let output = command(stage, &script, 0);
        let bytes = fs::read(stage.scratch.join(name))
            .unwrap_or_else(|e| panic!("redirect did not reach scratch: {e}, {output}"));
        assert_eq!(bytes, b"marker!\r\n");
    });
}

#[test]
fn shell_ascii_redirect() {
    redirect("marker.txt");
}

#[test]
fn shell_unicode_redirect() {
    redirect("日本語 test.txt");
}

#[test]
fn shell_runs_system_interpreter() {
    with_stage(|stage| {
        command(stage, r#""%ComSpec%" /D /Q /C exit /b 37"#, 37);
    });
}

#[test]
fn primary_can_launch_a_child_inside_its_job() {
    with_stage(|stage| {
        fixture::direct(stage, "descendants", &[]);
    });
}

#[test]
fn primary_has_independent_full_duplex_pipes() {
    with_stage(|stage| {
        let installed = fixture::install(stage, "root-duplex", &[]);
        let (stdin, mut input) = io::pipe().unwrap();
        let (output, stdout) = io::pipe().unwrap();
        let (error, stderr) = io::pipe().unwrap();
        let child = Suspended::create(
            stage,
            Program::Fixture(&installed),
            &stdin,
            &stdout,
            &stderr,
        )
        .unwrap();
        drop((stdin, stdout, stderr));
        child.verify(stage).unwrap();
        let drain = |reader: io::PipeReader| {
            std::thread::spawn(move || {
                let mut bytes = vec![];
                reader.take(512 * 1024).read_to_end(&mut bytes).unwrap();
                bytes
            })
        };
        let stdout = drain(output);
        let stderr = drain(error);
        child.resume().unwrap();
        let write = input.write_all(b"ready\r\n");
        drop(input);
        let status = child.wait(Duration::from_secs(30));
        child.retire().unwrap();
        let out = stdout.join().unwrap();
        let err = stderr.join().unwrap();
        assert_eq!(
            status.unwrap(),
            0,
            "{} / {}",
            String::from_utf8_lossy(&out[..out.len().min(512)]),
            String::from_utf8_lossy(&err[..err.len().min(512)])
        );
        write.unwrap();
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains(&format!("{}done", "x".repeat(131072)))
        );
        assert_eq!(err, vec![b'e'; 131072]);
    });
}
