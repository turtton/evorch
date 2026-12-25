//! A libtest harness writes to stdout before running its first test, so this
//! test starts a copy of itself without a harness, like the renderer helper.
#[cfg(windows)]
fn main() -> std::io::Result<()> {
    use renderer_ipc::{Channel, stdio_channels};
    use std::{
        io::{Read, Write},
        process::Command,
        time::Duration,
    };
    if std::env::args().nth(1).as_deref() == Some("--child") {
        let (mut control, mut frames) = Channel::take_stdio()?;
        println!("must not appear on the frame channel");
        let mut message = [0; 4];
        control.read_exact(&mut message)?;
        frames.write_all(&message)?;
        frames.read_exact(&mut message)?;
        control.write_all(&message)?;
        return Ok(());
    }
    let mut pair = stdio_channels()?;
    let timeout = Some(Duration::from_secs(10));
    pair.control.set_read_timeout(timeout)?;
    pair.frames.set_read_timeout(timeout)?;
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--child")
        .stdin(pair.helper_stdin)
        .stdout(pair.helper_stdout)
        .spawn()?;
    pair.control.write_all(b"ping")?;
    let mut message = [0; 4];
    pair.frames.read_exact(&mut message)?;
    assert_eq!(&message, b"ping");
    pair.frames.write_all(b"pong")?;
    pair.control.read_exact(&mut message)?;
    assert_eq!(&message, b"pong");
    assert!(child.wait()?.success());
    assert_eq!(pair.control.read(&mut message)?, 0);
    Ok(())
}

#[cfg(not(windows))]
fn main() {}
