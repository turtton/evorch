//! What a core build says about itself: the formats it reads and writes, its protocol and its
//! platform. A clean seal records the running build's description on every platform that seals
//! (Linux and aarch64-darwin); probing a restart or Update target with it stays in `handoff`.
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf};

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
            core_instance::running_build_identity()?,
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
            version: 2,
            elf_path: std::env::current_exe()?,
            build_identity,
            handoff_format,
            restart_format,
            snapshot_format,
            schema,
            protocol,
            platform: running_platform(),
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
}

/// The platform a description names, which a restart or Update target must match.
pub fn running_platform() -> String {
    let os = if cfg!(target_os = "linux") {
        "linux"
    } else {
        "darwin"
    };
    format!("{os}-{}", std::env::consts::ARCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_running_description_names_this_build_and_platform() {
        let schema = SchemaRange {
            minimum: 1,
            maximum: 4,
        };
        let description =
            HandoffDescription::for_running(1, 7, 2, schema, 6, "catalog".into()).unwrap();
        let expected = if cfg!(target_os = "linux") {
            format!("linux-{}", std::env::consts::ARCH)
        } else {
            "darwin-aarch64".to_owned()
        };
        assert_eq!(description.platform, expected);
        assert_eq!(
            description.build_identity,
            core_instance::running_build_identity().unwrap()
        );
        assert!(description.build_identity.starts_with("sha256:"));
        description
            .require(1, 7, 2, 4, 6, &expected)
            .expect("a description accepts its own platform");
    }
}
