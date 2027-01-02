//! Target probing and revalidation. No runtime/storage dependency, target
//! configuration, production request entry, or capability advertisement.
use crate::CoreBinary;
#[cfg(target_os = "linux")]
use core_instance::handoff::elf_identity;
use core_instance::handoff::preflight_exec;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    future::Future,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};
#[path = "handoff_diagnostics.rs"]
pub mod diagnostics;
mod supervisor;

pub use crate::handoff_description::{HandoffDescription, ProtocolMismatch, SchemaRange};
impl HandoffDescription {
    fn validate(&self) -> io::Result<()> {
        if self.version != 2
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
        let elf = CoreBinary::explicit(&self.elf_path)?;
        if target_identity(&elf.0)? != self.build_identity {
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
#[derive(Debug, PartialEq, Eq)]
struct Fingerprint {
    device: u64,
    inode: u64,
    length: u64,
    ctime: i64,
    ctime_nsec: i64,
    digest: String,
}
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

/// The identity of a restart or Update target's final image: an ELF on Linux, a thin arm64
/// Mach-O on aarch64-darwin (ADR 0054 owner decision 6).
#[cfg(target_os = "linux")]
fn target_identity(path: &Path) -> io::Result<String> {
    elf_identity(path)
}
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn target_identity(path: &Path) -> io::Result<String> {
    core_instance::platform::darwin::image::target_identity(path)
}
fn check_containment(binary: &CoreBinary, root: Option<&Path>) -> io::Result<()> {
    if root.is_some_and(|root| binary.0 == root || !binary.0.starts_with(root)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "restart executable escapes resolver output directory",
        ));
    }
    Ok(())
}

/// A probe observation, not an exec authorization. 4b must compare compatibility
/// and re-probe at the final reversible point, then perform durable readback.
pub struct HandoffTarget {
    requested: PathBuf,
    output_root: Option<PathBuf>,
    binary: CoreBinary,
    entry: Fingerprint,
    elf: Fingerprint,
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
        Self::probe_within(path, None, limits, cancel).await
    }
    pub(super) async fn probe_within(
        path: &Path,
        output_root: Option<&Path>,
        limits: ProbeLimits,
        cancel: impl Future<Output = ()>,
    ) -> io::Result<Self> {
        let limits = limits.validate()?;
        preflight_exec()?;
        let binary = CoreBinary::explicit(path)?;
        check_containment(&binary, output_root)?;
        let entry = Fingerprint::read(&binary)?;
        let output = supervisor::probe(&binary.0, limits, cancel).await?;
        let description: HandoffDescription = serde_json::from_slice(&output)?;
        description.validate()?;
        let elf = CoreBinary::explicit(&description.elf_path)?;
        check_containment(&elf, output_root)?;
        let elf = Fingerprint::read(&elf)?;
        let target = Self {
            requested: path.to_owned(),
            output_root: output_root.map(Path::to_owned),
            binary,
            entry,
            elf,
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
    pub fn revalidate(&self) -> io::Result<()> {
        let binary = CoreBinary::explicit(&self.requested)?;
        let elf = CoreBinary::explicit(&self.description.elf_path)?;
        check_containment(&binary, self.output_root.as_deref())?;
        check_containment(&elf, self.output_root.as_deref())?;
        if binary.0 != self.binary.0
            || Fingerprint::read(&binary)? != self.entry
            || Fingerprint::read(&elf)? != self.elf
        {
            return Err(changed());
        }
        Ok(())
    }
}

/// Call at entry before creating a runtime, DB, owner, socket or ordinary service.
/// The description supplier is never evaluated for a normal boot.
pub fn describe_at_entry(
    entry: &core_instance::handoff::entry::EntryOptions,
    describe: impl FnOnce() -> io::Result<HandoffDescription>,
    mut output: impl io::Write,
) -> io::Result<bool> {
    if !entry.describe {
        return Ok(false);
    }
    let description = describe()?;
    description.validate()?;
    let data = serde_json::to_vec(&description)?;
    if data.len() > 16384 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "self-description too large",
        ));
    }
    output.write_all(&data)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_probe_timeout_is_fifteen_seconds() {
        assert_eq!(ProbeLimits::default().timeout, Duration::from_secs(15));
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

    #[test]
    fn ordinary_entry_does_not_evaluate_description_or_write_output() {
        let entry = core_instance::handoff::entry::EntryOptions::parse([]).unwrap();
        let mut output = Vec::new();
        assert!(
            !describe_at_entry(
                &entry,
                || panic!("ordinary bootstrap must not probe"),
                &mut output
            )
            .unwrap()
        );
        assert!(output.is_empty());
    }
}
