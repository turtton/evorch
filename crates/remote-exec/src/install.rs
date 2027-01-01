//! Placing the executor bundle in an environment.
//!
//! The bundle is content-addressed: `.evorch/bin/<bid>/` holds the executor, the guard
//! helper and its manifest, and `ready`, which is written only after the three published
//! files were read back and matched. Every exec here runs at the environment's root with no
//! working directory and no variables. No exec is repeated within one install, and an
//! upload whose outcome is unknown is never sent again: the destination is read instead.

use std::io;
use std::path::Path;

use cloud::{
    CloudError, CloudProvider, EnvironmentId, ExecOutcome, ExecSpec, ExecStream, Op, RelPath,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::layout;

/// Where the distribution puts the environment bundle (ADR 0056), relative to the directory
/// of the core's real ELF. Nothing of the product reads it yet.
pub const SHIPPED_BUNDLE_DIR: &str = "../libexec/evorch-cloud-env";
/// Names a bundle directory instead, for tests. Nothing of the product reads it yet.
pub const BUNDLE_DIR_ENV: &str = "EVORCH_CLOUD_ENV_BUNDLE";

const MAX_MANIFEST: usize = 64 * 1024;
const MAX_EXECUTOR: u64 = 1024 * 1024 * 1024;
const MAX_HELPER: u64 = 256 * 1024 * 1024;
const HELPER_NAME: &str = "evorch-process-guard";
const EXECUTOR_MODE: u32 = 0o555;
const MANIFEST_MODE: u32 = 0o444;
/// The exit code of the probe and the launcher for a layout that must not be used.
pub(crate) const LAYOUT_EXIT: u8 = 95;

/// `$1`: bundle id, `$2`: the helper's path inside the bundle. Prints `ready`, `need` or,
/// with exit 95, `layout`.
const PROBE: &str = r#"d=.evorch/bin/$1
refuse() { printf 'layout\n'; exit 95; }
for p in project .evorch .evorch/bin "$d" "$d/evorch-tool-executor" "$d/guard-bundle.json" "$d/ready"; do
  [ -h "$p" ] && refuse
done
p=$d
IFS=/
for part in $2; do
  p=$p/$part
  [ -h "$p" ] && refuse
done
unset IFS
[ -d project ] || refuse
if [ -f "$d/ready" ] && [ "$(head -c 128 -- "$d/ready")" = "$1" ] && [ -f "$d/evorch-tool-executor" ] && [ -f "$d/guard-bundle.json" ] && [ -f "$d/$2" ]; then
  printf 'ready\n'
else
  mkdir -p -- "$d" || exit 94
  printf 'need\n'
fi"#;

/// `$1`: bundle id, then files inside it. Prints one line per file: its digest, `L` for a
/// symlink, `-` for anything that is not a file.
const INVENTORY: &str = r#"cd -P -- ".evorch/bin/$1" || exit 96
shift
for f in "$@"; do
  if [ -h "$f" ]; then echo L
  elif [ -f "$f" ]; then sha256sum < "$f" | cut -c1-64
  else echo -
  fi
done"#;

#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    #[error("the bundle could not be read")]
    Io(#[from] io::Error),
    #[error("the guard manifest is larger than its limit or not a manifest")]
    Manifest,
    #[error("the guard helper path of the manifest is not canonical")]
    HelperPath,
    #[error("the guard helper does not match the manifest")]
    HelperMismatch,
    #[error("the executor is not an x86-64 ELF executable")]
    Executor,
}

#[derive(Debug, Deserialize)]
struct Manifest {
    purpose: String,
    helper: ManifestHelper,
}

#[derive(Debug, Deserialize)]
struct ManifestHelper {
    file: String,
    size_bytes: u64,
    sha256: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// The guard's own rule for the helper path. Checked before the path is ever opened.
fn parse_manifest(bytes: &[u8]) -> Result<Manifest, BundleError> {
    if bytes.len() > MAX_MANIFEST {
        return Err(BundleError::Manifest);
    }
    let manifest: Manifest = serde_json::from_slice(bytes).map_err(|_| BundleError::Manifest)?;
    let digest = &manifest.helper.sha256;
    let digest_ok = digest.len() == 64
        && digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    let development = manifest.purpose == "development"
        && manifest.helper.file == format!(".evorch-guard/{digest}/{HELPER_NAME}");
    if !digest_ok || (manifest.helper.file != HELPER_NAME && !development) {
        return Err(BundleError::HelperPath);
    }
    Ok(manifest)
}

/// Reads a regular file below `dir` without following a symlink at any component.
fn read_below(dir: &Path, relative: &str, limit: u64) -> io::Result<Vec<u8>> {
    use io::Read;
    use rustix::fs::{Mode, OFlags, openat};

    let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut parent = std::fs::File::open(dir)?;
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        let extra = if parts.peek().is_some() {
            OFlags::DIRECTORY
        } else {
            OFlags::NONBLOCK
        };
        parent = openat(&parent, part, OFlags::RDONLY | flags | extra, Mode::empty())?.into();
    }
    if !parent.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    parent.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("the file is over its limit"));
    }
    Ok(bytes)
}

/// The executor, the guard helper and its manifest that are placed together.
#[derive(Debug, Clone)]
pub struct ExecutorBundle {
    executor: Vec<u8>,
    helper: Vec<u8>,
    manifest: Vec<u8>,
    helper_path: String,
    bid: String,
}

impl ExecutorBundle {
    /// # Errors
    /// The parts do not form a bundle an environment may run.
    pub fn from_parts(
        executor: Vec<u8>,
        helper: Vec<u8>,
        manifest: Vec<u8>,
    ) -> Result<Self, BundleError> {
        let parsed = parse_manifest(&manifest)?;
        if parsed.helper.size_bytes != helper.len() as u64
            || parsed.helper.sha256 != hex(&sha256(&helper))
        {
            return Err(BundleError::HelperMismatch);
        }
        // ELF magic, 64 bit, x86-64.
        if !executor.starts_with(b"\x7fELF\x02") || executor.get(18..20) != Some(&[62, 0]) {
            return Err(BundleError::Executor);
        }
        let mut id = Sha256::new();
        id.update(sha256(&executor));
        id.update(sha256(&helper));
        id.update(sha256(&manifest));
        Ok(Self {
            bid: hex(&id.finalize()),
            helper_path: parsed.helper.file,
            executor,
            helper,
            manifest,
        })
    }

    /// Reads a bundle directory. Synchronous: call it from a blocking thread.
    ///
    /// # Errors
    /// A file is missing or unusable, or the parts do not form a bundle.
    pub fn load(dir: &Path) -> Result<Self, BundleError> {
        let manifest = read_below(dir, layout::GUARD_MANIFEST_FILE, MAX_MANIFEST as u64)?;
        let parsed = parse_manifest(&manifest)?;
        let helper = read_below(dir, &parsed.helper.file, MAX_HELPER)?;
        let executor = read_below(dir, layout::EXECUTOR_FILE, MAX_EXECUTOR)?;
        Self::from_parts(executor, helper, manifest)
    }

    /// The content address of the bundle.
    #[must_use]
    pub fn bid(&self) -> &str {
        &self.bid
    }

    /// The helper's path inside the bundle directory.
    #[must_use]
    pub fn helper_path(&self) -> &str {
        &self.helper_path
    }

    fn files(&self) -> [(&str, u32, &[u8]); 3] {
        [
            (layout::EXECUTOR_FILE, EXECUTOR_MODE, &self.executor),
            (&self.helper_path, EXECUTOR_MODE, &self.helper),
            (layout::GUARD_MANIFEST_FILE, MANIFEST_MODE, &self.manifest),
        ]
    }
}

#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    /// A component of the layout is a symlink, or the checkout is not a directory.
    #[error("the environment's layout cannot be used (exit {code})")]
    Layout { code: u8 },
    /// What was published does not match the bundle.
    #[error("the published bundle does not match")]
    Verify,
    #[error("the upload failed")]
    Upload(#[source] CloudError),
    /// An upload's outcome is unknown and the destination could not be shown to match.
    #[error("the state of an upload destination is unknown")]
    DestinationUnknown,
    #[error("an exec failed")]
    Exec(#[source] CloudError),
    #[error("the environment answered in an unexpected form")]
    Protocol,
}

/// Runs a command to its end with its input closed, keeping at most `limit` bytes of
/// output.
pub(crate) async fn run_bounded(
    provider: &dyn CloudProvider,
    env: &EnvironmentId,
    spec: &ExecSpec,
    limit: usize,
) -> Result<(ExecOutcome, Vec<u8>), CloudError> {
    let ExecStream {
        mut stdin,
        stdout,
        mut control,
    } = provider.exec(env, spec).await?;
    // Nothing is written; a command that is already gone closed it first.
    let _ = stdin.shutdown().await;
    drop(stdin);
    let mut output = Vec::new();
    stdout
        .take(limit as u64 + 1)
        .read_to_end(&mut output)
        .await
        .map_err(|source| CloudError::Io {
            op: Op::Exec,
            source,
        })?;
    if output.len() > limit {
        let _ = control.kill();
        return Err(CloudError::NotConfirmed { op: Op::Exec });
    }
    Ok((control.wait().await?, output))
}

async fn script(
    provider: &dyn CloudProvider,
    env: &EnvironmentId,
    script: &str,
    args: &[&str],
    limit: usize,
) -> Result<String, InstallError> {
    let argv = [
        "bash",
        "--noprofile",
        "--norc",
        "-c",
        script,
        "evorch-install",
    ]
    .into_iter()
    .chain(args.iter().copied());
    let spec = ExecSpec::new(argv).map_err(InstallError::Exec)?;
    let (outcome, output) = run_bounded(provider, env, &spec, limit)
        .await
        .map_err(InstallError::Exec)?;
    match outcome {
        ExecOutcome::Exited(0) => String::from_utf8(output).map_err(|_| InstallError::Protocol),
        ExecOutcome::Exited(code @ LAYOUT_EXIT) => Err(InstallError::Layout { code }),
        ExecOutcome::Exited(_) => Err(InstallError::Protocol),
        ExecOutcome::TransportEnded | ExecOutcome::Killed => {
            Err(InstallError::Exec(CloudError::NotConfirmed {
                op: Op::Exec,
            }))
        }
    }
}

async fn ready(
    provider: &dyn CloudProvider,
    env: &EnvironmentId,
    bundle: &ExecutorBundle,
) -> Result<bool, InstallError> {
    let args = [bundle.bid.as_str(), bundle.helper_path.as_str()];
    match script(provider, env, PROBE, &args, 8).await?.as_str() {
        "ready\n" => Ok(true),
        "need\n" => Ok(false),
        _ => Err(InstallError::Protocol),
    }
}

/// Whether each of `files` is published with its content.
async fn inventory(
    provider: &dyn CloudProvider,
    env: &EnvironmentId,
    bid: &str,
    files: &[(&str, u32, &[u8])],
) -> Result<Vec<bool>, InstallError> {
    let mut args = vec![bid];
    args.extend(files.iter().map(|(name, _, _)| *name));
    let output = script(provider, env, INVENTORY, &args, 1024).await?;
    let lines: Vec<&str> = output.lines().collect();
    if lines.len() != files.len() {
        return Err(InstallError::Protocol);
    }
    Ok(files
        .iter()
        .zip(lines)
        .map(|((_, _, content), line)| line == hex(&sha256(content)))
        .collect())
}

/// Whether the upload left its outcome unknown. It then may or may not be published.
fn unknown(error: &CloudError) -> bool {
    matches!(
        error,
        CloudError::OutcomeUnknown {
            op: Op::Upload | Op::Exec
        }
    )
}

async fn upload(
    provider: &dyn CloudProvider,
    env: &EnvironmentId,
    bid: &str,
    name: &str,
    mode: u32,
    content: &[u8],
) -> Result<(), CloudError> {
    let dest = RelPath::new(format!("{}/{name}", layout::bundle_dir(bid)))?;
    let data = Box::new(io::Cursor::new(content.to_vec()));
    provider.upload(env, &dest, mode, data).await
}

/// Places `bundle` in the environment unless it is there already.
///
/// # Errors
/// See [`InstallError`]. Nothing is retried; a later install starts again from the probe.
pub async fn install(
    provider: &dyn CloudProvider,
    env: &EnvironmentId,
    bundle: &ExecutorBundle,
) -> Result<(), InstallError> {
    if ready(provider, env, bundle).await? {
        return Ok(());
    }
    let files = bundle.files();
    let published = inventory(provider, env, &bundle.bid, &files).await?;
    for (file, published) in files.iter().zip(published) {
        if published {
            continue;
        }
        let (name, mode, content) = *file;
        match upload(provider, env, &bundle.bid, name, mode, content).await {
            Ok(()) => {}
            Err(error) if unknown(&error) => {
                let read = inventory(provider, env, &bundle.bid, &[*file]).await;
                if !matches!(read.as_deref(), Ok([true])) {
                    return Err(InstallError::DestinationUnknown);
                }
            }
            Err(error) => return Err(InstallError::Upload(error)),
        }
    }
    let published = inventory(provider, env, &bundle.bid, &files).await?;
    if !published.into_iter().all(|matches| matches) {
        return Err(InstallError::Verify);
    }
    let marker = format!("{}\n", bundle.bid);
    let written = upload(
        provider,
        env,
        &bundle.bid,
        layout::READY_FILE,
        MANIFEST_MODE,
        marker.as_bytes(),
    )
    .await;
    let uncertain = match written {
        Ok(()) => false,
        Err(error) if unknown(&error) => true,
        Err(error) => return Err(InstallError::Upload(error)),
    };
    match ready(provider, env, bundle).await {
        Ok(true) => Ok(()),
        _ if uncertain => Err(InstallError::DestinationUnknown),
        Ok(false) => Err(InstallError::Verify),
        Err(error) => Err(error),
    }
}
