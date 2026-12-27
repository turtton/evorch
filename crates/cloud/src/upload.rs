//! The default single-file upload over the exec stream, in two stages: transfer into a
//! temporary file beside the destination and check its digest, then rename it onto the
//! destination. Only a line the publishing script prints decides what happened to the
//! destination.
//!
//! A provider that uses it has to return [`CloudError::NotFound`], [`CloudError::NotAwake`],
//! [`CloudError::NotConfirmed`], [`CloudError::Unreachable`], [`CloudError::Unauthorized`],
//! [`CloudError::RateLimited`] and a 4xx [`CloudError::Provider`] from `exec` only when the
//! command did not start. See [`publish_not_started`].

use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{
    CloudError, CloudProvider, EnvironmentId, ExecSpec, ExecStream, Op, RelPath, UploadReject,
};

/// `$1`: destination. Prints the temporary file's path, fills it from stdin, prints its digest.
const STAGE: &str = r#"umask 077; d=$(dirname -- "$1"); mkdir -p -- "$d" && t=$(mktemp "$d/.evorch-upload.XXXXXXXXXX") && printf "%s\n" "$t" && cat > "$t" && sha256sum < "$t" | cut -c1-64"#;

/// `$1`: temporary file, `$2`: digest, `$3`: octal mode, `$4`: destination. A `rejected` line
/// is printed only on paths where nothing was renamed: a failed `mv` proves that only while
/// the temporary file is still there.
const PUBLISH: &str = r#"if [ -d "$4" ] && [ ! -L "$4" ]; then printf "rejected destination-not-file\n"; exit 3; fi
if [ "$(sha256sum < "$1" | cut -c1-64)" != "$2" ]; then printf "rejected digest\n"; exit 3; fi
chmod "$3" "$1" || { printf "rejected chmod\n"; exit 3; }
if mv -fT -- "$1" "$4"; then printf "published\n"; else [ -e "$1" ] && printf "rejected mv\n"; exit 3; fi"#;

/// Longest accepted first line: the temporary file's path.
const MAX_PATH_LINE: usize = 4096;
/// Most output accepted after the path line: the digest.
const MAX_DIGEST_OUTPUT: usize = 128;
/// Most output accepted from the publishing script.
const MAX_PUBLISH_OUTPUT: usize = 64;
const TEMP_NAME: &str = "/.evorch-upload.";
const TEMP_SUFFIX: usize = 10;

pub(crate) async fn over_exec<P: CloudProvider + ?Sized>(
    provider: &P,
    env: &EnvironmentId,
    dest: &RelPath,
    mode: u32,
    data: Box<dyn AsyncRead + Send + Unpin>,
) -> Result<(), CloudError> {
    if mode > 0o7777 {
        return Err(CloudError::InvalidInput { what: "file mode" });
    }
    // The prefix keeps a destination that starts with `-` from being read as an option.
    let dest = format!("./{}", dest.as_str());
    let mut temporary = None;
    let result = async {
        let digest = stage(provider, env, &dest, data, &mut temporary).await?;
        // A successful stage has recorded the path; without one nothing can be published.
        let Some(path) = temporary.as_deref() else {
            return Err(rejected(UploadReject::MalformedResponse));
        };
        publish(provider, env, &dest, path, &digest, mode).await
    }
    .await;
    if let Err(error) = &result {
        tracing::debug!(
            op = Op::Upload.as_str(),
            kind = error.kind().as_str(),
            "upload did not complete"
        );
        // After an unknown outcome the temporary file may already be the destination.
        if matches!(error, CloudError::UploadRejected { .. })
            && let Some(path) = temporary
        {
            remove(provider, env, path).await;
        }
    }
    result
}

fn rejected(reason: UploadReject) -> CloudError {
    CloudError::UploadRejected { reason }
}

/// Transfers `data` into a new temporary file and returns its digest once the environment
/// reports the same one. `temporary` receives the file's path as soon as it is known.
async fn stage<P: CloudProvider + ?Sized>(
    provider: &P,
    env: &EnvironmentId,
    dest: &str,
    data: Box<dyn AsyncRead + Send + Unpin>,
    temporary: &mut Option<String>,
) -> Result<String, CloudError> {
    let spec = ExecSpec::new(["sh", "-c", STAGE, "sh", dest])?;
    let ExecStream {
        stdin,
        mut stdout,
        mut control,
    } = provider
        .exec(env, &spec)
        .await
        .map_err(|error| match error {
            // Staging never publishes, so a command that may have started rejects the
            // upload. Its temporary file has no known name and stays.
            CloudError::OutcomeUnknown { .. } => rejected(UploadReject::TransferFailed),
            other => other,
        })?;
    let result = async {
        let (line, rest) = path_line(&mut stdout).await?;
        *temporary = Some(temporary_path(dest, &line)?);
        // Both directions run together: an environment that stops reading while it writes
        // must not stall the transfer before the output limit is reached.
        let (sent, reported) = tokio::try_join!(send(stdin, data), reported_digest(stdout, rest))?;
        if sent != reported {
            return Err(rejected(UploadReject::DigestMismatch));
        }
        Ok(sent)
    }
    .await;
    if result.is_err() {
        // The stream is abandoned either way; a failure to signal changes nothing.
        let _ = control.kill();
    }
    result
}

/// The first output line, at most [`MAX_PATH_LINE`] bytes, and whatever was read after it.
async fn path_line(
    stdout: &mut (dyn AsyncRead + Send + Unpin),
) -> Result<(Vec<u8>, Vec<u8>), CloudError> {
    let mut buffer = vec![0; MAX_PATH_LINE + 1];
    let mut filled = 0;
    loop {
        if let Some(end) = buffer[..filled].iter().position(|byte| *byte == b'\n') {
            let rest = buffer[end + 1..filled].to_vec();
            buffer.truncate(end);
            return Ok((buffer, rest));
        }
        if filled == buffer.len() {
            return Err(rejected(UploadReject::ResponseTooLarge));
        }
        match stdout.read(&mut buffer[filled..]).await {
            Ok(0) => return Err(rejected(UploadReject::MalformedResponse)),
            Ok(read) => filled += read,
            Err(_) => return Err(rejected(UploadReject::TransferFailed)),
        }
    }
}

/// The temporary path, accepted only in the destination's directory and with the name form
/// the script asks `mktemp` for: it is later renamed and removed.
fn temporary_path(dest: &str, line: &[u8]) -> Result<String, CloudError> {
    let parent = dest.rsplit_once('/').map_or(".", |(parent, _)| parent);
    std::str::from_utf8(line)
        .ok()
        .filter(|path| {
            path.strip_prefix(parent)
                .and_then(|name| name.strip_prefix(TEMP_NAME))
                .is_some_and(|suffix| {
                    suffix.len() == TEMP_SUFFIX && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
                })
        })
        .map(str::to_owned)
        .ok_or_else(|| rejected(UploadReject::MalformedResponse))
}

/// Sends all of `data`, closes the input and returns the digest of what was sent.
async fn send(
    mut stdin: Box<dyn AsyncWrite + Send + Unpin>,
    mut data: Box<dyn AsyncRead + Send + Unpin>,
) -> Result<String, CloudError> {
    let mut hasher = Sha256::new();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let read = data
            .read(&mut chunk)
            .await
            .map_err(|error| rejected(UploadReject::SourceFailed(error)))?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
        stdin
            .write_all(&chunk[..read])
            .await
            .map_err(|_| rejected(UploadReject::TransferFailed))?;
    }
    stdin
        .shutdown()
        .await
        .map_err(|_| rejected(UploadReject::TransferFailed))?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// The rest of the staging output, which must be one digest line and then the end.
async fn reported_digest(
    stdout: Box<dyn AsyncRead + Send + Unpin>,
    mut output: Vec<u8>,
) -> Result<String, CloudError> {
    let limit = (MAX_DIGEST_OUTPUT + 1).saturating_sub(output.len());
    stdout
        .take(limit as u64)
        .read_to_end(&mut output)
        .await
        .map_err(|_| rejected(UploadReject::TransferFailed))?;
    if output.len() > MAX_DIGEST_OUTPUT {
        return Err(rejected(UploadReject::ResponseTooLarge));
    }
    match output.split_last() {
        Some((b'\n', digest))
            if digest.len() == 64
                && digest
                    .iter()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
        {
            Ok(String::from_utf8_lossy(digest).into_owned())
        }
        _ => Err(rejected(UploadReject::MalformedResponse)),
    }
}

/// Renames the temporary file onto the destination. Without a line that proves publishing,
/// or refusal before it, the outcome is unknown.
async fn publish<P: CloudProvider + ?Sized>(
    provider: &P,
    env: &EnvironmentId,
    dest: &str,
    temporary: &str,
    digest: &str,
    mode: u32,
) -> Result<(), CloudError> {
    let mode = format!("{mode:o}");
    let spec = ExecSpec::new(["sh", "-c", PUBLISH, "sh", temporary, digest, &mode, dest])?;
    let ExecStream {
        stdin,
        stdout,
        control: _control,
    } = provider.exec(env, &spec).await.map_err(|error| {
        if publish_not_started(&error) {
            error
        } else {
            CloudError::OutcomeUnknown { op: Op::Upload }
        }
    })?;
    drop(stdin);
    let unknown = CloudError::OutcomeUnknown { op: Op::Upload };
    let mut output = Vec::new();
    if stdout
        .take(MAX_PUBLISH_OUTPUT as u64 + 1)
        .read_to_end(&mut output)
        .await
        .is_err()
    {
        return Err(unknown);
    }
    match output.as_slice() {
        b"published\n" => Ok(()),
        b"rejected destination-not-file\n" => Err(rejected(UploadReject::DestinationNotFile)),
        b"rejected digest\n" => Err(rejected(UploadReject::DigestMismatch)),
        b"rejected chmod\n" | b"rejected mv\n" => Err(rejected(UploadReject::PublishFailed)),
        _ => Err(unknown),
    }
}

/// Whether an `exec` that failed to open proves that the publishing script never ran.
///
/// This follows from where the providers raise these errors, not from what the types mean
/// in general. Anything else, a local I/O error among them, may follow a start.
fn publish_not_started(error: &CloudError) -> bool {
    matches!(
        error,
        CloudError::InvalidInput { .. }
            | CloudError::TokenMissing
            | CloudError::Credential(_)
            | CloudError::NotFound { op: Op::Exec }
            | CloudError::NotAwake { op: Op::Exec }
            | CloudError::NotConfirmed { op: Op::Exec }
            | CloudError::Unreachable { op: Op::Exec }
            | CloudError::Unauthorized { op: Op::Exec }
            | CloudError::RateLimited { op: Op::Exec, .. }
            | CloudError::Provider {
                op: Op::Exec,
                status: Some(400..=499),
            }
    )
}

/// Best effort: a temporary file that stays behind is harmless.
async fn remove<P: CloudProvider + ?Sized>(provider: &P, env: &EnvironmentId, path: String) {
    let Ok(spec) = ExecSpec::new(["rm", "-f", "--", &path]) else {
        return;
    };
    if let Ok(mut stream) = provider.exec(env, &spec).await {
        let _ = stream.control.wait().await;
    }
}
