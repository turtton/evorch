use std::{io, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    time::Instant,
};

/// Hang cap for the endpoint wait, not a success criterion. Launch completes on
/// events: the `DevTools listening on` stderr line (success), or stderr EOF when
/// Chromium exits (error, immediately). A deadline can only be the third outcome,
/// "Chromium neither announced nor exited"; stderr gives no signal for that case,
/// so a time bound is the only way to stop waiting. It is sized well above a cold
/// start on a loaded shared CI runner (a whole four-launch test took up to 21.6 s
/// there, which a 20 s cap turned into flaky failures) and matches the 60 s
/// startup budget the Claude Agent SDK session uses.
pub(in crate::agent) const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const TOTAL: usize = 256 * 1024;
const LINE: usize = 16 * 1024;
const PREFIX: &str = "DevTools listening on ";

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

pub(super) async fn read(
    reader: impl AsyncRead + Unpin,
    exec_ok: Instant,
    timeout: Duration,
) -> io::Result<String> {
    tokio::time::timeout_at(exec_ok + timeout, parse(reader))
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("Chromium endpoint exceeded absolute {timeout:?} deadline"),
            )
        })?
}

async fn parse(reader: impl AsyncRead + Unpin) -> io::Result<String> {
    let mut reader = BufReader::new(reader);
    let mut total = 0;
    let mut line = Vec::new();
    loop {
        let bytes = reader.fill_buf().await?;
        if bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Chromium stderr ended before endpoint",
            ));
        }
        let used = bytes
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |i| i + 1);
        total += used;
        if total > TOTAL {
            return Err(invalid("Chromium stderr exceeds 256 KiB"));
        }
        if line.len() + used > LINE {
            return Err(invalid("Chromium stderr line exceeds 16 KiB"));
        }
        line.extend_from_slice(&bytes[..used]);
        reader.consume(used);
        if line.last() != Some(&b'\n') {
            continue;
        }
        let text =
            std::str::from_utf8(&line).map_err(|_| invalid("Chromium stderr is not UTF-8"))?;
        if let Some(endpoint) = text.trim_end_matches(['\r', '\n']).strip_prefix(PREFIX) {
            validate(endpoint)?;
            return Ok(endpoint.to_owned());
        }
        line.clear();
    }
}

fn validate(endpoint: &str) -> io::Result<()> {
    let url = url::Url::parse(endpoint).map_err(|_| invalid("invalid Chromium endpoint"))?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if url.scheme() != "ws"
        || !loopback
        || url.port().is_none_or(|p| p == 0)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url
            .path()
            .strip_prefix("/devtools/browser/")
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        || endpoint.chars().any(char::is_whitespace)
    {
        return Err(invalid(
            "Chromium endpoint must be a loopback browser WebSocket",
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "endpoint_tests.rs"]
mod tests;
