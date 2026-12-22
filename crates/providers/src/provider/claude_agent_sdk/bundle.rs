//! The verified Node + Claude Agent SDK + Claude Code unit (ADR 0048, decision 4).
//!
//! The Nix derivation `claude-agent-sdk-bridge` writes `bundle.json` (schema 2) with absolute
//! store paths. Its platform part has one of two shapes: Linux names the glibc loader and library
//! path the CLI ELF runs through; aarch64-darwin (ADR 0053 D1) names none and instead the `security`
//! stand-in of ADR 0053 D2. A host accepts only its own shape. Nothing here searches `PATH`, runs `npx`, downloads or updates:
//! a bundle is either exactly what its manifest names, with the Claude Code
//! executable matching the pinned SHA-256, or it is refused.

use std::{
    io::Read,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use sha2::{Digest, Sha256};

/// The Nix store path of the bridge bundle (`claude-agent-sdk-bridge` of `flake.nix`) that the Nix
/// build of the core was given at compile time, or `None` for any other build. This is the only
/// place the product gets a bundle without being configured with one: the path is part of the
/// binary, so Nix keeps the bundle in the closure and a new build carries the new bundle. It is
/// never read from the environment at run time and never searched for.
#[must_use]
pub const fn bundled_bundle() -> Option<&'static str> {
    option_env!("EVORCH_BUNDLED_CLAUDE_AGENT_SDK")
}

/// What `evorch-core --print-claude-agent-sdk-bundle` prints: [`bundled_bundle`], or `none`.
#[must_use]
pub fn bundled_bundle_line() -> String {
    bundled_bundle_line_of(bundled_bundle())
}

/// The bundle a managed profile signs in with and runs on: the one this build carries, or `None`.
/// Under the test-only feature a test names its own ([`set_managed_bundle_for_tests`]).
#[must_use]
pub fn managed_bundle() -> Option<PathBuf> {
    #[cfg(feature = "live-test-endpoints")]
    if let Some(dir) = MANAGED_BUNDLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    {
        return Some(dir);
    }
    bundled_bundle()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// Makes [`managed_bundle`] answer `dir` in this process. Tests only: no product build and no
/// configuration can reach it.
#[cfg(feature = "live-test-endpoints")]
pub fn set_managed_bundle_for_tests(dir: Option<PathBuf>) {
    *MANAGED_BUNDLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = dir;
}

#[cfg(feature = "live-test-endpoints")]
static MANAGED_BUNDLE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

fn bundled_bundle_line_of(bundled: Option<&str>) -> String {
    bundled
        .filter(|path| !path.is_empty())
        .map_or_else(|| "none".to_owned(), str::to_owned)
}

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

/// The `bundle.json` schema this core reads.
const BUNDLE_SCHEMA: u32 = 2;

/// Why a manifest of another schema is refused, and what to do: a configured bundle path that names
/// an older output (schema 1 before ADR 0053) must be repointed to a rebuilt one.
fn schema_refusal(schema: u32) -> String {
    format!(
        "bundle.json has schema {schema} but this core reads schema {BUNDLE_SCHEMA}: the bundle was \
         built from an older or newer evorch. Rebuild it with `nix build .#claude-agent-sdk-bridge` \
         and set the bundle path of the provider profile (`sdk_live.bundle`, `backend.live.bundle` \
         or `backend.offline_mock.bundle`) to the new output path"
    )
}

/// The platform part of a manifest that a host accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// `loader` and `library_path`, no stand-in.
    Linux,
    /// `security_standin` inside the bundle, no loader and no library path.
    Darwin,
}

impl Shape {
    const fn of_host() -> Option<Self> {
        if cfg!(target_os = "linux") {
            Some(Self::Linux)
        } else if cfg!(target_os = "macos") {
            Some(Self::Darwin)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct BridgeBundle {
    schema: u32,
    entry: PathBuf,
    node: PathBuf,
    cli: PathBuf,
    loader: Option<PathBuf>,
    library_path: Option<PathBuf>,
    security_standin: Option<PathBuf>,
    ro_paths: Vec<PathBuf>,
    sdk_version: String,
    claude_code_version: String,
    cli_sha256: String,
    node_version: String,
}

impl BridgeBundle {
    /// Reads `<dir>/bundle.json` and checks that every named path exists, is
    /// absolute, that the entry point and CLI (and on darwin the stand-in) live inside `dir`, and
    /// that the platform part is this host's shape.
    ///
    /// # Errors
    /// The manifest is unreadable, of another schema or another platform's shape, or names a
    /// missing path; or the host has no bundle shape at all.
    pub fn open(dir: &Path) -> Result<Self, BundleError> {
        let shape = Shape::of_host().ok_or_else(|| {
            BundleError::Invalid("this platform has no Claude Agent SDK bundle".to_owned())
        })?;
        Self::open_as(dir, shape)
    }

    fn open_as(dir: &Path, shape: Shape) -> Result<Self, BundleError> {
        let path = dir.join("bundle.json");
        let text = std::fs::read_to_string(&path).map_err(|source| BundleError::Manifest {
            path: path.clone(),
            source,
        })?;
        let bundle: Self = serde_json::from_str(&text).map_err(BundleError::Json)?;
        if bundle.schema != BUNDLE_SCHEMA {
            return Err(BundleError::Invalid(schema_refusal(bundle.schema)));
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
        match (
            shape,
            &bundle.loader,
            &bundle.library_path,
            &bundle.security_standin,
        ) {
            (Shape::Linux, Some(_), Some(_), None) => {}
            (Shape::Darwin, None, None, Some(standin)) => {
                if !inside(standin) {
                    return Err(BundleError::Invalid(
                        "the security stand-in is outside the bundle".to_owned(),
                    ));
                }
            }
            _ => {
                return Err(BundleError::Invalid(format!(
                    "the bundle is not of this platform's shape ({shape:?})"
                )));
            }
        }
        for path in [&bundle.node]
            .into_iter()
            .chain(bundle.platform_paths())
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

    /// Opens a bundle that is a Nix store output: the directory and every path its
    /// manifest names must resolve inside `/nix/store`, which nothing but the Nix
    /// daemon can write. This is the only way a configured path reaches the launcher,
    /// so a manifest cannot point the sandbox at a binary of someone else's choosing.
    ///
    /// # Errors
    /// [`Self::open`]'s, or a path that resolves outside the store.
    pub fn open_trusted(dir: &Path) -> Result<Self, BundleError> {
        Self::open_in_store(dir, Path::new("/nix/store"))
    }

    fn open_in_store(dir: &Path, store: &Path) -> Result<Self, BundleError> {
        let bundle = Self::open(dir)?;
        let in_store = |path: &Path| {
            path.canonicalize()
                .is_ok_and(|real| real.starts_with(store))
        };
        let named = [
            dir,
            bundle.entry.as_path(),
            bundle.node.as_path(),
            bundle.cli.as_path(),
        ];
        for path in named
            .into_iter()
            .chain(bundle.platform_paths().map(PathBuf::as_path))
            .chain(bundle.ro_paths.iter().map(PathBuf::as_path))
        {
            if !in_store(path) {
                return Err(BundleError::Invalid(format!(
                    "{} is not inside the Nix store",
                    path.display()
                )));
            }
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

    fn platform_paths(&self) -> impl Iterator<Item = &PathBuf> {
        [&self.loader, &self.library_path, &self.security_standin]
            .into_iter()
            .flatten()
    }

    /// The glibc loader the CLI ELF runs through: Linux bundles only.
    pub fn loader(&self) -> Option<&Path> {
        self.loader.as_deref()
    }

    /// The library path of the loader: Linux bundles only.
    pub fn library_path(&self) -> Option<&Path> {
        self.library_path.as_deref()
    }

    /// The `security` stand-in, alone in its directory (ADR 0053 D2): darwin bundles only.
    pub fn security_standin(&self) -> Option<&Path> {
        self.security_standin.as_deref()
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

    /// The SHA-256 the bundle pins the Claude Code executable to.
    pub fn cli_sha256(&self) -> &str {
        &self.cli_sha256
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_shape() -> Shape {
        Shape::of_host().expect("the tests run on Linux or macOS")
    }

    fn bundle_in(dir: &Path, cli_bytes: &[u8], sha: &str) -> PathBuf {
        bundle_of(dir, cli_bytes, sha, host_shape())
    }

    fn bundle_of(dir: &Path, cli_bytes: &[u8], sha: &str, shape: Shape) -> PathBuf {
        let tools = dir.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        let cli = dir.join("claude");
        let entry = dir.join("bridge.mjs");
        std::fs::write(&cli, cli_bytes).unwrap();
        std::fs::write(&entry, "").unwrap();
        let mut manifest = serde_json::json!({
            "schema": 2, "entry": entry, "node": tools, "cli": cli, "ro_paths": [tools],
            "sdk_version": "1", "claude_code_version": "2", "cli_sha256": sha, "node_version": "3"
        });
        match shape {
            Shape::Linux => {
                manifest["loader"] = serde_json::json!(tools);
                manifest["library_path"] = serde_json::json!(tools);
            }
            Shape::Darwin => {
                let standin = dir.join("standin/security");
                std::fs::create_dir_all(standin.parent().unwrap()).unwrap();
                std::fs::write(&standin, "").unwrap();
                manifest["security_standin"] = serde_json::json!(standin);
            }
        }
        std::fs::write(dir.join("bundle.json"), manifest.to_string()).unwrap();
        dir.to_path_buf()
    }

    type ManifestEdit = Box<dyn FnOnce(&mut serde_json::Value)>;

    fn edit_manifest(dir: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
        let path = dir.join("bundle.json");
        let mut manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        edit(&mut manifest);
        std::fs::write(path, manifest.to_string()).unwrap();
    }

    // Given: a Linux-shaped and a darwin-shaped manifest
    // When: each is opened as its own platform and as the other one
    // Then: each opens only as its own platform, and a darwin bundle exposes its stand-in and no
    //       loader while a Linux bundle exposes a loader and no stand-in
    #[test]
    fn a_bundle_opens_only_as_its_own_platform() {
        let linux = tempfile::tempdir().unwrap();
        let darwin = tempfile::tempdir().unwrap();
        let linux = bundle_of(linux.path(), b"abc", ABC_SHA, Shape::Linux);
        let darwin = bundle_of(darwin.path(), b"abc", ABC_SHA, Shape::Darwin);

        let opened = BridgeBundle::open_as(&linux, Shape::Linux).unwrap();
        assert!(opened.loader().is_some() && opened.library_path().is_some());
        assert!(opened.security_standin().is_none());
        let opened = BridgeBundle::open_as(&darwin, Shape::Darwin).unwrap();
        assert!(opened.loader().is_none() && opened.library_path().is_none());
        assert_eq!(
            opened.security_standin(),
            Some(darwin.join("standin/security").as_path())
        );

        for (dir, shape) in [(&linux, Shape::Darwin), (&darwin, Shape::Linux)] {
            assert!(matches!(
                BridgeBundle::open_as(dir, shape),
                Err(BundleError::Invalid(_))
            ));
        }
    }

    // Given: darwin manifests that also name a loader, that lack the stand-in, or whose stand-in
    //        is outside the bundle; and a Linux manifest that also names a stand-in
    // When: each is opened as its platform
    // Then: every one is refused
    #[test]
    fn a_mixed_or_incomplete_platform_part_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let foreign = outside.path().join("security");
        std::fs::write(&foreign, "").unwrap();
        let darwin_edits: [ManifestEdit; 3] = [
            Box::new(|m| m["loader"] = m["node"].clone()),
            Box::new(|m| {
                m.as_object_mut().unwrap().remove("security_standin");
            }),
            Box::new(move |m| m["security_standin"] = serde_json::json!(foreign)),
        ];
        for edit in darwin_edits {
            let dir = tempfile::tempdir().unwrap();
            let path = bundle_of(dir.path(), b"abc", ABC_SHA, Shape::Darwin);
            edit_manifest(&path, edit);
            assert!(matches!(
                BridgeBundle::open_as(&path, Shape::Darwin),
                Err(BundleError::Invalid(_))
            ));
        }
        let dir = tempfile::tempdir().unwrap();
        let path = bundle_of(dir.path(), b"abc", ABC_SHA, Shape::Linux);
        let standin = path.join("security");
        std::fs::write(&standin, "").unwrap();
        edit_manifest(&path, |m| {
            m["security_standin"] = serde_json::json!(standin)
        });
        assert!(matches!(
            BridgeBundle::open_as(&path, Shape::Linux),
            Err(BundleError::Invalid(_))
        ));
    }

    // Given: a manifest of the earlier schema 1, as a configured path to an older output names
    // When: it is opened
    // Then: it is refused with both schemas and how to rebuild and repoint the bundle path
    #[test]
    fn a_schema_1_manifest_is_refused_with_how_to_rebuild_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = bundle_in(dir.path(), b"abc", ABC_SHA);
        edit_manifest(&path, |m| m["schema"] = serde_json::json!(1));
        let Err(BundleError::Invalid(error)) = BridgeBundle::open(&path) else {
            panic!("a schema 1 manifest was not refused as invalid");
        };
        assert!(
            error.contains("schema 1")
                && error.contains("schema 2")
                && error.contains("nix build .#claude-agent-sdk-bridge")
                && error.contains("sdk_live.bundle"),
            "{error}"
        );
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
    fn only_a_bundle_inside_the_store_is_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let path = bundle_in(dir.path(), b"abc", ABC_SHA);
        let real = path.canonicalize().unwrap();
        // The directory is a store for this check: everything resolves inside it.
        assert!(BridgeBundle::open_in_store(&path, &real).is_ok());
        // The same bundle read against another store root is refused.
        let elsewhere = tempfile::tempdir().unwrap();
        assert!(matches!(
            BridgeBundle::open_in_store(&path, &elsewhere.path().canonicalize().unwrap()),
            Err(BundleError::Invalid(_))
        ));
        // The real store check refuses a temporary directory outright.
        assert!(matches!(
            BridgeBundle::open_trusted(&path),
            Err(BundleError::Invalid(_))
        ));
    }

    #[test]
    fn a_manifest_path_that_leaves_the_store_is_refused() {
        let store = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let path = bundle_in(store.path(), b"abc", ABC_SHA);
        // One closure path points outside the store.
        let mut manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path.join("bundle.json")).unwrap())
                .unwrap();
        manifest["ro_paths"] = serde_json::json!([store.path().join("tools"), outside.path()]);
        std::fs::write(path.join("bundle.json"), manifest.to_string()).unwrap();
        assert!(matches!(
            BridgeBundle::open_in_store(&path, &store.path().canonicalize().unwrap()),
            Err(BundleError::Invalid(_))
        ));
    }

    // Given: a build with a bundle path baked in, one without, and an empty value
    // When: the line the diagnostic prints is made
    // Then: the path is printed as it is and anything else is `none`
    #[test]
    fn the_bundled_bundle_line_is_the_path_or_none() {
        assert_eq!(
            bundled_bundle_line_of(Some("/nix/store/x-bridge")),
            "/nix/store/x-bridge"
        );
        assert_eq!(bundled_bundle_line_of(None), "none");
        assert_eq!(bundled_bundle_line_of(Some("")), "none");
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
