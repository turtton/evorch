//! Target probing and revalidation. No runtime/storage dependency, target
//! configuration, production request entry, or capability advertisement.
use crate::CoreBinary;
pub use crate::diagnostics;
#[cfg(target_os = "linux")]
use core_instance::handoff::{elf_identity as image_identity, preflight_exec};
use core_instance::{
    Instance,
    handoff::{BlockedShutdownSignals, HandoffRecord, PreparedExec},
    running_build_identity,
};
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};
use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::{convert::Infallible, fs::File, io::Read, os::unix::fs::MetadataExt};
use std::{
    future::Future,
    io,
    path::{Path, PathBuf},
    time::Duration,
};
#[cfg_attr(windows, path = "handoff/windows_probe.rs")]
mod supervisor;
#[path = "handoff_targets.rs"]
pub mod targets;

/// The workbench protocol versions of a refused handoff target. Carried inside
/// the `io::Error` returned by [`HandoffDescription::require`]; recover it with
/// [`ProtocolMismatch::of`] rather than by reading the error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("workbench protocol mismatch: required v{required}, target v{target}")]
pub struct ProtocolMismatch {
    /// The running core's version.
    pub required: u32,
    /// The version the target describes.
    pub target: u32,
}

impl ProtocolMismatch {
    pub fn of(error: &io::Error) -> Option<Self> {
        error.get_ref()?.downcast_ref::<Self>().copied()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchemaRange {
    pub minimum: u32,
    pub maximum: u32,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffDescription {
    pub version: u32,
    /// Final ELF, not the entrypoint wrapper.
    pub elf_path: PathBuf,
    pub build_identity: String,
    pub handoff_format: u32,
    pub restart_format: u32,
    pub snapshot_format: u32,
    pub schema: SchemaRange,
    pub protocol: u32,
    pub platform: String,
    pub tool_catalog: String,
}
// Windows v3 explicitly supports measuring the live predecessor of a
// different build. An older successor would refuse it only after capture.
const DESCRIPTION_VERSION: u32 = if cfg!(windows) { 3 } else { 2 };

impl HandoffDescription {
    /// Used by a self-description entry *before* all ordinary initialization.
    pub fn for_running(
        handoff_format: u32,
        restart_format: u32,
        snapshot_format: u32,
        schema: SchemaRange,
        protocol: u32,
        tool_catalog: String,
    ) -> io::Result<Self> {
        Self::for_running_with_verified_identity(
            running_build_identity()?,
            handoff_format,
            restart_format,
            snapshot_format,
            schema,
            protocol,
            tool_catalog,
        )
    }

    /// When entry has already measured the running ELF, reuse its verified
    /// whole-file identity (`sha256:<hex>`) instead of hashing it again.
    pub fn for_running_with_verified_identity(
        build_identity: String,
        handoff_format: u32,
        restart_format: u32,
        snapshot_format: u32,
        schema: SchemaRange,
        protocol: u32,
        tool_catalog: String,
    ) -> io::Result<Self> {
        Ok(Self {
            version: DESCRIPTION_VERSION,
            elf_path: std::env::current_exe()?,
            build_identity,
            handoff_format,
            restart_format,
            snapshot_format,
            schema,
            protocol,
            platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            tool_catalog,
        })
    }
    pub fn require(
        &self,
        handoff: u32,
        restart: u32,
        snapshot: u32,
        schema: u32,
        protocol: u32,
        platform: &str,
    ) -> io::Result<()> {
        // A protocol difference is the one cause a person can act on (a cold
        // restart), so it is carried as a typed cause. It wins over any other
        // difference found at the same time; the target is refused either way.
        if self.protocol != protocol {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                ProtocolMismatch {
                    required: protocol,
                    target: self.protocol,
                },
            ));
        }
        if self.handoff_format != handoff
            || self.restart_format != restart
            || self.snapshot_format != snapshot
            || schema < self.schema.minimum
            || schema > self.schema.maximum
            || self.platform != platform
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "incompatible handoff target",
            ));
        }
        Ok(())
    }
    fn validate(&self) -> io::Result<()> {
        if self.version != DESCRIPTION_VERSION
            || self.handoff_format == 0
            || self.restart_format == 0
            || self.snapshot_format == 0
            || self.protocol == 0
            || self.schema.minimum > self.schema.maximum
            || self.schema.minimum == 0
            || [&self.build_identity, &self.platform, &self.tool_catalog]
                .iter()
                .any(|s| s.is_empty() || s.len() > 256 || s.contains('\0'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid self-description",
            ));
        }
        Ok(())
    }

    fn require_measured_build(&self, actual: &str) -> io::Result<()> {
        if actual != self.build_identity {
            return Err(changed());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Copy)]
pub struct ProbeLimits {
    pub timeout: Duration,
    pub output_bytes: usize,
}
impl Default for ProbeLimits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(15),
            output_bytes: 16384,
        }
    }
}
impl ProbeLimits {
    fn validate(self) -> io::Result<Self> {
        if self.timeout.is_zero()
            || self.timeout > Duration::from_secs(60)
            || self.output_bytes == 0
            || self.output_bytes > 65536
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "probe limits: 1..=65536 bytes and (0,60s]",
            ));
        }
        Ok(self)
    }
}
#[cfg(windows)]
fn image_identity(path: &Path) -> io::Result<String> {
    let _pins = core_instance::handoff::pin_running_image(path)?;
    running_build_identity()
}

// CurrentImage always identifies the actual mapped executable. A configured
// copy of that build is handled separately by PinnedImage.
#[cfg(windows)]
#[derive(Debug, PartialEq, Eq)]
struct Fingerprint(String);
#[cfg(windows)]
impl Fingerprint {
    fn read(binary: &CoreBinary) -> io::Result<Self> {
        image_identity(&binary.0).map(Self)
    }
}
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
struct Fingerprint {
    device: u64,
    inode: u64,
    length: u64,
    ctime: i64,
    ctime_nsec: i64,
    digest: String,
}
#[cfg(target_os = "linux")]
impl Fingerprint {
    fn read(binary: &CoreBinary) -> io::Result<Self> {
        let mut file = File::open(&binary.0)?;
        let m = file.metadata()?;
        let mut hash = Sha256::new();
        let mut buf = [0; 65536];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
        }
        Ok(Self {
            device: m.dev(),
            inode: m.ino(),
            length: m.len(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
            digest: format!("{:x}", hash.finalize()),
        })
    }
}
fn changed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "handoff target changed")
}

/// Executable recorded at startup, not the wrapper used to start this process. A
/// replaced/deleted path never silently resolves to a different current build.
pub struct CurrentImage {
    path: PathBuf,
    fingerprint: Fingerprint,
}
/// Compatibility name for the Linux entrypoint.
#[cfg(target_os = "linux")]
pub type CurrentElf = CurrentImage;
impl CurrentImage {
    pub fn record() -> io::Result<Self> {
        let current = Self::record_path(&std::env::current_exe()?)?;
        #[cfg(target_os = "linux")]
        let live = std::fs::metadata("/proc/self/exe")?;
        #[cfg(target_os = "linux")]
        if current.fingerprint.device != live.dev()
            || current.fingerprint.inode != live.ino()
            || format!("sha256:{}", current.fingerprint.digest) != running_build_identity()?
        {
            return Err(changed());
        }
        Ok(current)
    }
    fn record_path(path: &Path) -> io::Result<Self> {
        let binary = CoreBinary::explicit(path)?;
        #[cfg(target_os = "linux")]
        image_identity(&binary.0)?;
        Ok(Self {
            fingerprint: Fingerprint::read(&binary)?,
            path: binary.0,
        })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn revalidate(&self) -> io::Result<CoreBinary> {
        let binary = CoreBinary::explicit(&self.path)?;
        if Fingerprint::read(&binary)? != self.fingerprint {
            return Err(changed());
        }
        Ok(binary)
    }
}

fn check_containment(binary: &CoreBinary, root: Option<&Path>) -> io::Result<()> {
    // The Windows probe has pinned every ancestor of the executable,
    // including the original output directory, before any canonicalization.
    #[cfg(windows)]
    let canonical = root.map(Path::canonicalize).transpose()?;
    #[cfg(windows)]
    let root = canonical.as_deref();
    if root.is_some_and(|root| binary.0 == root || !binary.0.starts_with(root)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "restart executable escapes resolver output directory",
        ));
    }
    Ok(())
}

/// Only trusted preflight of a named local target can construct the
/// configured variant. Preserve that source across the capture-time reprobe.
#[derive(Clone)]
enum Source {
    Direct,
    #[cfg(windows)]
    Configured(String),
    Resolved {
        root: PathBuf,
        #[cfg(windows)]
        id: String,
    },
}
impl Source {
    fn output(&self) -> Option<&Path> {
        match self {
            Self::Resolved { root, .. } => Some(root),
            _ => None,
        }
    }
}

/// A probe observation, not an exec authorization. 4b must compare compatibility
/// and re-probe at the final reversible point, then perform durable readback.
pub struct HandoffTarget {
    requested: PathBuf,
    source: Source,
    binary: CoreBinary,
    #[cfg(target_os = "linux")]
    entry: Fingerprint,
    #[cfg(target_os = "linux")]
    elf: Fingerprint,
    #[cfg(windows)]
    image: core_instance::handoff::PinnedImage,
    description: HandoffDescription,
}
impl HandoffTarget {
    pub async fn probe(path: &Path, limits: ProbeLimits) -> io::Result<Self> {
        Self::probe_cancellable(path, limits, std::future::pending()).await
    }
    pub async fn probe_cancellable(
        path: &Path,
        limits: ProbeLimits,
        cancel: impl Future<Output = ()>,
    ) -> io::Result<Self> {
        Self::probe_within(path, Source::Direct, limits, cancel).await
    }
    /// Run only a trusted, locally configured update's Core. A full update
    /// can change the protocol and snapshot format, so it does not impose
    /// the additional compatibility checks of an in-place Core handoff.
    pub async fn probe_update(
        output: &crate::update_paths::Output,
        target_id: &str,
        limits: ProbeLimits,
        cancel: impl Future<Output = ()>,
    ) -> io::Result<Self> {
        #[cfg(windows)]
        let source = Source::Resolved {
            id: target_id.to_owned(),
            root: output.root.clone(),
        };
        // A Linux launcher can wrap an ELF in a different Nix store path.
        #[cfg(target_os = "linux")]
        let source = {
            let _ = target_id;
            Source::Direct
        };
        Self::probe_within(&output.core.path, source, limits, cancel).await
    }
    async fn probe_within(
        path: &Path,
        source: Source,
        limits: ProbeLimits,
        cancel: impl Future<Output = ()>,
    ) -> io::Result<Self> {
        let limits = limits.validate()?;
        #[cfg(target_os = "linux")]
        preflight_exec()?;
        #[cfg(windows)]
        let (output, image) = supervisor::probe(path, source.clone(), limits, cancel).await?;
        let output_root = source.output();
        let binary = CoreBinary::explicit(path)?;
        check_containment(&binary, output_root)?;
        #[cfg(target_os = "linux")]
        let entry = Fingerprint::read(&binary)?;
        #[cfg(target_os = "linux")]
        let output = supervisor::probe(&binary.0, limits, cancel).await?;
        let description: HandoffDescription = serde_json::from_slice(&output)?;
        description.validate()?;
        #[cfg(windows)]
        windows_security::installation::same_name(image.path(), &description.elf_path)?;
        let elf = CoreBinary::explicit(&description.elf_path)?;
        check_containment(&elf, output_root)?;
        #[cfg(target_os = "linux")]
        let elf = {
            description.require_measured_build(&image_identity(&elf.0)?)?;
            Fingerprint::read(&elf)?
        };
        #[cfg(windows)]
        {
            description.require_measured_build(image.build())?;
            image.revalidate(&description.elf_path)?;
        }
        let target = Self {
            requested: path.to_owned(),
            source,
            binary,
            #[cfg(target_os = "linux")]
            entry,
            #[cfg(target_os = "linux")]
            elf,
            #[cfg(windows)]
            image,
            description,
        };
        target.revalidate()?;
        Ok(target)
    }
    pub fn description(&self) -> &HandoffDescription {
        &self.description
    }
    pub fn canonical_entrypoint(&self) -> &Path {
        &self.binary.0
    }
    /// Capture-time re-probe. A changed build/catalog/format is a reversible
    /// cancellation, not permission to replace the recorded transaction target.
    pub async fn reprobe(&self, limits: ProbeLimits) -> io::Result<()> {
        self.reprobe_cancellable(limits, std::future::pending())
            .await
    }
    pub async fn reprobe_cancellable(
        &self,
        limits: ProbeLimits,
        cancel: impl Future<Output = ()>,
    ) -> io::Result<()> {
        self.revalidate()?;
        let next = Self::probe_within(&self.requested, self.source.clone(), limits, cancel).await?;
        if next.description != self.description {
            return Err(changed());
        }
        #[cfg(windows)]
        next.image.revalidate(self.image.path())?;
        #[cfg(target_os = "linux")]
        if next.entry != self.entry || next.elf != self.elf {
            return Err(changed());
        }
        Ok(())
    }
    pub fn revalidate(&self) -> io::Result<()> {
        let binary = CoreBinary::explicit(&self.requested)?;
        let elf = CoreBinary::explicit(&self.description.elf_path)?;
        check_containment(&binary, self.source.output())?;
        check_containment(&elf, self.source.output())?;
        if binary.0 != self.binary.0 {
            return Err(changed());
        }
        #[cfg(windows)]
        {
            self.image.revalidate(&binary.0)?;
            self.image.revalidate(&elf.0)?;
        }
        #[cfg(target_os = "linux")]
        if Fingerprint::read(&binary)? != self.entry || Fingerprint::read(&elf)? != self.elf {
            return Err(changed());
        }
        Ok(())
    }
    /// Retain the exact validated target across the platform's final
    /// preparation. No new target selection is allowed under the exit fence.
    pub fn prepare_exec<'a>(
        &self,
        instance: &'a Instance,
        signals: &'a BlockedShutdownSignals,
        args: &[OsString],
        record: HandoffRecord,
    ) -> io::Result<PreparedExec<'a>> {
        if record.successor_build != self.description.build_identity {
            return Err(changed());
        }
        #[cfg(target_os = "linux")]
        return instance.prepare_exec_handoff(signals, self.canonical_entrypoint(), args, record);
        #[cfg(windows)]
        instance.prepare_pinned_handoff(signals, &self.image, args, record)
    }

    /// # Safety
    /// All Instance::exec_handoff final-fence requirements apply. An error is
    /// FailedClosed; retain Instance, never acquire again or retry automatically.
    #[cfg(target_os = "linux")]
    pub unsafe fn exec(
        &self,
        instance: &Instance,
        signals: &BlockedShutdownSignals,
        args: &[OsString],
        record: HandoffRecord,
    ) -> io::Result<Infallible> {
        self.revalidate()?;
        if record.successor_build != self.description.build_identity {
            return Err(changed());
        }
        unsafe { instance.exec_handoff(signals, &self.binary.0, args, record) }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn default_probe_timeout_is_fifteen_seconds() {
        assert_eq!(ProbeLimits::default().timeout, Duration::from_secs(15));
    }

    #[test]
    fn current_rejects_identical_bytes_in_a_replacement_inode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("elf");
        fs::copy(std::env::current_exe().unwrap(), &p).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        let current = CurrentImage::record_path(&p).unwrap();
        let replacement = dir.path().join("replacement");
        fs::copy(&p, &replacement).unwrap();
        fs::rename(replacement, &p).unwrap();
        assert!(current.revalidate().is_err());
        fs::remove_file(&p).unwrap();
        assert!(current.revalidate().is_err());
    }
    #[test]
    fn compatibility_checks_inclusive_schema_edges() {
        let d = HandoffDescription::for_running(
            1,
            7,
            2,
            SchemaRange {
                minimum: 3,
                maximum: 5,
            },
            6,
            "catalog".into(),
        )
        .unwrap();
        for schema in [3, 4, 5] {
            d.require(1, 7, 2, schema, 6, &d.platform).unwrap();
        }
        for schema in [2, 6] {
            assert!(d.require(1, 7, 2, schema, 6, &d.platform).is_err());
        }
        assert!(d.require(9, 7, 2, 4, 6, &d.platform).is_err());
        assert!(d.require(1, 8, 2, 4, 6, &d.platform).is_err());
        assert!(d.require(1, 7, 9, 4, 6, &d.platform).is_err());
        assert!(d.require(1, 7, 2, 4, 9, &d.platform).is_err());
        assert!(d.require(1, 7, 2, 4, 6, "other").is_err());
    }

    fn described(protocol: u32) -> HandoffDescription {
        HandoffDescription::for_running(
            1,
            7,
            2,
            SchemaRange {
                minimum: 3,
                maximum: 5,
            },
            protocol,
            "catalog".into(),
        )
        .unwrap()
    }

    #[test]
    fn protocol_mismatch_names_both_versions_in_the_right_direction() {
        // The target describes v3: a running core that requires v2 is behind
        // it, and one that requires v4 is ahead of it. `required` is always the
        // running core's number.
        let target = described(3);
        target
            .require(1, 7, 2, 4, 3, &target.platform)
            .expect("equal protocol is compatible");
        for (required, expected) in [(2, 3), (4, 3)] {
            let error = target
                .require(1, 7, 2, 4, required, &target.platform)
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert_eq!(
                ProtocolMismatch::of(&error),
                Some(ProtocolMismatch {
                    required,
                    target: expected
                })
            );
        }
        // Another difference at the same time does not hide the protocol one.
        let error = target.require(9, 7, 2, 4, 2, "other").unwrap_err();
        assert_eq!(
            ProtocolMismatch::of(&error),
            Some(ProtocolMismatch {
                required: 2,
                target: 3
            })
        );
    }

    #[test]
    fn other_mismatches_and_broken_descriptions_carry_no_protocol_cause() {
        let target = described(3);
        for error in [
            target.require(9, 7, 2, 4, 3, &target.platform).unwrap_err(),
            target.require(1, 8, 2, 4, 3, &target.platform).unwrap_err(),
            target.require(1, 7, 9, 4, 3, &target.platform).unwrap_err(),
            target.require(1, 7, 2, 6, 3, &target.platform).unwrap_err(),
            target.require(1, 7, 2, 4, 3, "other").unwrap_err(),
        ] {
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert_eq!(ProtocolMismatch::of(&error), None);
        }
        // A description with an invalid protocol never reaches `require`: it is
        // refused as broken, without a protocol diagnostic.
        let mut broken = described(3);
        broken.protocol = 0;
        let error = broken.validate().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(ProtocolMismatch::of(&error), None);
        assert_eq!(ProtocolMismatch::of(&io::Error::other("unrelated")), None);
    }
}

#[cfg(all(test, windows))]
#[test]
fn an_old_windows_descriptor_or_a_different_measurement_is_ineligible() {
    let mut description = HandoffDescription::for_running_with_verified_identity(
        "measured".into(),
        1,
        2,
        3,
        SchemaRange {
            minimum: 1,
            maximum: 2,
        },
        4,
        "catalog".into(),
    )
    .unwrap();
    description.validate().unwrap();
    description.require_measured_build("measured").unwrap();
    assert!(description.require_measured_build("other").is_err());
    description.version = 2;
    assert!(description.validate().is_err());
}
