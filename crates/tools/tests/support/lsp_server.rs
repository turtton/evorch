use serde_json::{Value, json};
use std::io::{BufRead, Write};

fn read(input: &mut impl BufRead) -> Result<Value, Box<dyn std::error::Error>> {
    let mut size = None;
    loop {
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Err("EOF".into());
        }
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length:") {
            size = Some(value.trim().parse::<usize>()?);
        }
    }
    let mut bytes = vec![0; size.ok_or("length")?];
    input.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn send(value: &Value) -> Result<(), Box<dyn std::error::Error>> {
    let body = serde_json::to_vec(value)?;
    let mut out = std::io::stdout().lock();
    write!(out, "Content-Length: {}\r\n\r\n", body.len())?;
    out.write_all(&body)?;
    out.flush()?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = std::env::args().collect::<Vec<_>>();
    let mode = args.get(1).ok_or("mode")?;
    // The isolated Windows fixture has no host-side output directory.
    let pid = args.get(2);
    if let Some(pid) = pid {
        std::fs::write(pid, std::process::id().to_string())?;
    }
    #[cfg(windows)]
    if let Some(control) = args.get(3) {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

        let mut channel = std::fs::File::options()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(control)?;
        channel.write_all(&std::process::id().to_le_bytes())?;
        let mut ack = [0];
        channel.read_exact(&mut ack)?;
        assert_eq!(ack, [1]);
        channel.write_all(&[2])?;
    }
    let mut input = std::io::stdin().lock();
    let request = read(&mut input)?;
    assert_eq!(request["method"], "initialize");
    std::io::stderr().write_all(&vec![b'x'; 131072])?;
    send(&json!({"jsonrpc":"2.0","id":request["id"],"result":{"capabilities":{}}}))?;
    assert_eq!(read(&mut input)?["method"], "initialized");
    let opened = read(&mut input)?;
    assert_eq!(opened["method"], "textDocument/didOpen");
    if let Some(pid) = pid {
        std::fs::write(
            format!("{pid}.opened"),
            serde_json::to_vec(&opened["params"]["textDocument"])?,
        )?;
    } else {
        assert!(request["params"]["rootUri"].is_null());
        let document = &opened["params"]["textDocument"];
        assert_eq!(document["languageId"], "rust");
        assert_eq!(document["text"], "fn main() {}\n// 日本語");
        let uri = document["uri"].as_str().ok_or("uri")?;
        assert!(uri.starts_with("file:///"));
        assert!(uri.contains("%20") && uri.contains("%23") && uri.contains("%25"));
        assert!(uri.ends_with("%E4%BE%8B.rs"));
        assert!(!std::path::Path::new("private-marker").try_exists()?);
        // A batch for another document must never satisfy this call.
        send(
            &json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{"uri":"file:///another.rs","diagnostics":[]}}),
        )?;
    }
    match mode.as_str() {
        "crash" => std::process::exit(3),
        "hang" => {
            read(&mut input)?;
            return Err("unexpected input".into());
        }
        "malformed" => {
            std::io::stdout().write_all(b"Content-Length: 999999999\r\n\r\n")?;
            read(&mut input)?;
            return Ok(());
        }
        _ => {}
    }
    let diagnostics = (1..=4).map(|n| json!({"range":{"start":{"line":1,"character":2},"end":{"line":1,"character":4}},"severity":n,"code":n.to_string(),"message":format!("message {n}")})).collect::<Vec<_>>();
    let diagnostics = match mode.as_str() {
        "empty" => vec![],
        "secret" => vec![
            json!({"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},"severity":1,"code":"AKIAIOSFODNN7EXAMPLE","message":"secret message"}),
        ],
        _ => diagnostics,
    };
    send(
        &json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{"uri":opened["params"]["textDocument"]["uri"],"diagnostics":diagnostics}}),
    )?;
    let request = read(&mut input)?;
    assert_eq!(request["method"], "shutdown");
    if mode == "stall-shutdown" {
        std::thread::sleep(std::time::Duration::from_secs(60));
        return Err("unexpected shutdown".into());
    }
    send(&json!({"jsonrpc":"2.0","id":request["id"],"result":null}))?;
    assert_eq!(read(&mut input)?["method"], "exit");
    // A server may wait for the input pipe to close before exiting.
    assert_eq!(input.read_line(&mut String::new())?, 0);
    if let Some(pid) = pid {
        std::fs::write(format!("{pid}.exit"), "graceful")?;
    }
    Ok(())
}
