//! Test actual terminal detection inside a verified LPAC process.
use super::*;
use crate::{job::JobSession, terminal::Master};
use std::{io::Write, sync::mpsc, thread};

#[test]
fn isolated_terminal_is_a_real_console_with_unicode_input_and_combined_output() {
    let root = tempfile::tempdir().unwrap();
    let profile = Profile::new().unwrap();
    let stage = fixture_with(&root.path().join("job"), profile.id);
    let fixture = fixture::install(&stage, "terminal", &[]);
    let start = Instant::now();
    let master = Master::new(80, 24).unwrap();
    let mut owner = JobSession::default();
    let group = owner
        .start_terminal(
            || Suspended::in_terminal(&stage, Program::Fixture(&fixture), &master),
            |child| child.verify(&stage).map(|_| ()),
        )
        .unwrap();
    let leader = group.leader().unwrap();
    let mut reader = master.try_clone_reader().unwrap();
    let mut writer = master.take_writer().unwrap();
    assert!(master.take_writer().is_err());
    assert!(master.try_clone_reader().is_err());
    let (tx, rx) = mpsc::channel();
    let drain = thread::spawn(move || {
        let mut output = vec![];
        let mut buffer = [0; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if output.len() + n > 2 * 1024 * 1024 {
                        break;
                    }
                    output.extend_from_slice(&buffer[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
                Err(e) => panic!("ConPTY read error: {e}"),
            }
        }
        let _ = tx.send(output);
    });
    assert!(master.resize(0, 25).is_err());
    master.resize(110, 25).unwrap();
    let started = start.elapsed();
    owner.resume().unwrap();
    let sent = writer.write_all("端末ready\r\n".as_bytes());
    let code = owner.wait(Duration::from_secs(30));
    let ended = start.elapsed();
    owner.finish().unwrap();
    assert!(crate::job::has_exited(leader).unwrap());
    assert!(group.leader().is_none());
    drop((writer, master));
    let out = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    drain.join().unwrap();
    eprintln!(
        "LPAC ConPTY start {started:?}, run {:?}, retire and drain {:?}",
        ended - started,
        start.elapsed() - ended
    );
    let text = String::from_utf8_lossy(&out);
    let tail = String::from_utf8_lossy(&out[out.len().saturating_sub(1536)..]);
    assert_eq!(code.unwrap(), 0, "{tail}");
    sent.unwrap();
    assert!(
        text.contains("xxxxx")
            && text.contains("terminal-finished")
            && text.contains("combined-error"),
        "{tail}"
    );
    drop((fixture, stage));
    profile.close().unwrap();
    root.close().unwrap();
}
