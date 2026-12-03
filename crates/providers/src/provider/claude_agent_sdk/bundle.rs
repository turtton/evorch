//! The verified Node + Claude Agent SDK + Claude Code unit (ADR 0048, decision 4).
//!
//! The Nix derivation `claude-agent-sdk-bridge` writes `bundle.json` with absolute
//! store paths. Nothing here searches `PATH`, runs `npx`, downloads or updates:
//! a bundle is either exactly what its manifest names, with the Claude Code
//! executable matching the pinned SHA-256, or it is refused.

use std::{
    io::Read,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    #[error("bundle manifest {path} cannot be read: {source}")]
    Manifest {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("bundle manifest is not valid JSON of the expected shape")]
    Json(#[source] serde_json::Error),
    #[error("bundle path {path} is unusable")]
    Path {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("bundle manifest is invalid: {0}")]
    Invalid(String),
    #[error("Claude Code executable hash {actual} does not match the pinned {expected}")]
    HashMismatch { expected: String, actual: String },
}

#[derive(Debug, Clone, Deserialize)]
pub struct BridgeBundle {
    schema: u32,
    entry: PathBuf,
    node: PathBuf,
    cli: PathBuf,
    loader: PathBuf,
    library_path: PathBuf,
    ro_paths: Vec<PathBuf>,
    sdk_version: String,
    claude_code_version: String,
    cli_sha256: String,
    node_version: String,
}

impl BridgeBundle {
    /// Reads `<dir>/bundle.json` and checks that every named path exists, is
    /// absolute, and that the entry point and CLI live inside `dir`.
    ///
    /// # Errors
    /// The manifest is unreadable, of another schema, or names a missing path.
    pub fn open(dir: &Path) -> Result<Self, BundleError> {
        let path = dir.join("bundle.json");
        let text = std::fs::read_to_string(&path).map_err(|source| BundleError::Manifest {
            path: path.clone(),
            source,
        })?;
        let bundle: Self = serde_json::from_str(&text).map_err(BundleError::Json)?;
        if bundle.schema != 1 {
            return Err(BundleError::Invalid(format!(
                "unsupported schema {}",
                bundle.schema
            )));
        }
        let root = dir.canonicalize().map_err(|source| BundleError::Path {
            path: dir.to_path_buf(),
            source,
        })?;
        let inside = |path: &Path| {
            path.canonicalize()
                .is_ok_and(|real| real.starts_with(&root))
        };
        if !inside(&bundle.entry) || !inside(&bundle.cli) {
            return Err(BundleError::Invalid(
                "entry point or CLI is outside the bundle".to_owned(),
            ));
        }
        for path in [&bundle.node, &bundle.loader, &bundle.library_path]
            .into_iter()
            .chain(&bundle.ro_paths)
        {
            if !path.is_absolute() || !path.exists() {
                return Err(BundleError::Invalid(format!(
                    "{} does not exist",
                    path.display()
                )));
            }
        }
        if bundle.cli_sha256.len() != 64 {
            return Err(BundleError::Invalid(
                "cli_sha256 is not a SHA-256".to_owned(),
            ));
        }
        Ok(bundle)
    }

    /// Hashes the Claude Code executable (about 200 MB; run it on a blocking thread).
    ///
    /// # Errors
    /// The file is unreadable or its SHA-256 differs from the pinned one.
    pub fn verify_cli(&self) -> Result<(), BundleError> {
        let io = |source: std::io::Error| BundleError::Path {
            path: self.cli.clone(),
            source,
        };
        let mut file = std::fs::File::open(&self.cli).map_err(io)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 1 << 20];
        loop {
            let read = file.read(&mut buffer).map_err(io)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        let actual = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        if actual == self.cli_sha256 {
            Ok(())
        } else {
            Err(BundleError::HashMismatch {
                expected: self.cli_sha256.clone(),
                actual,
            })
        }
    }

    pub fn entry(&self) -> &Path {
        &self.entry
    }

    pub fn node(&self) -> &Path {
        &self.node
    }

    pub fn cli(&self) -> &Path {
        &self.cli
    }

    pub fn loader(&self) -> &Path {
        &self.loader
    }

    pub fn library_path(&self) -> &Path {
        &self.library_path
    }

    pub fn ro_paths(&self) -> &[PathBuf] {
        &self.ro_paths
    }

    pub fn sdk_version(&self) -> &str {
        &self.sdk_version
    }

    pub fn claude_code_version(&self) -> &str {
        &self.claude_code_version
    }

    pub fn node_version(&self) -> &str {
        &self.node_version
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle_in(dir: &Path, cli_bytes: &[u8], sha: &str) -> PathBuf {
        let tools = dir.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        let cli = dir.join("claude");
        let entry = dir.join("bridge.mjs");
        std::fs::write(&cli, cli_bytes).unwrap();
        std::fs::write(&entry, "").unwrap();
        let manifest = serde_json::json!({
            "schema": 1, "entry": entry, "node": tools, "cli": cli, "loader": tools,
            "library_path": tools, "ro_paths": [tools], "sdk_version": "1", "claude_code_version": "2",
            "cli_sha256": sha, "node_version": "3"
        });
        std::fs::write(dir.join("bundle.json"), manifest.to_string()).unwrap();
        dir.to_path_buf()
    }

    const EMPTY_SHA: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const ABC_SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn a_matching_bundle_opens_and_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = BridgeBundle::open(&bundle_in(dir.path(), b"abc", ABC_SHA)).unwrap();
        bundle.verify_cli().unwrap();
        assert_eq!(bundle.sdk_version(), "1");
    }

    #[test]
    fn a_changed_cli_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = BridgeBundle::open(&bundle_in(dir.path(), b"abd", ABC_SHA)).unwrap();
        assert!(matches!(
            bundle.verify_cli(),
            Err(BundleError::HashMismatch { .. })
        ));
        let empty = tempfile::tempdir().unwrap();
        assert!(
            BridgeBundle::open(&bundle_in(empty.path(), b"", EMPTY_SHA))
                .unwrap()
                .verify_cli()
                .is_ok()
        );
    }

    #[test]
    fn a_missing_or_foreign_manifest_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            BridgeBundle::open(dir.path()),
            Err(BundleError::Manifest { .. })
        ));
        let other = tempfile::tempdir().unwrap();
        let outside = bundle_in(other.path(), b"abc", ABC_SHA);
        // The manifest names files outside the directory it is read from.
        std::fs::copy(outside.join("bundle.json"), dir.path().join("bundle.json")).unwrap();
        assert!(matches!(
            BridgeBundle::open(dir.path()),
            Err(BundleError::Invalid(_))
        ));
    }
}
