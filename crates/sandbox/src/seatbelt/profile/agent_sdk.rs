//! The profile of the Claude Agent SDK child on macOS (ADR 0053 D3, D4): a dedicated boundary,
//! compiled like the run_js worker's rather than from a shell mount plan.
//!
//! What the child gets, all by real path: read and map-execute of the runtime closure, read of
//! the few paths the launch names (a CA file, and the shared working directory, listed but not
//! written), read-write of its own directories (HOME, TMPDIR, transcripts), read-write of the credential store's contents but not of the store
//! itself (so it cannot be renamed or replaced), the metadata of every ancestor as a literal,
//! execute of exactly the allowlisted executables, and outbound connections to the one loopback
//! port of the host's relay. A sign-in launch may also bind and accept on loopback, for the
//! CLI's OAuth callback listener. Everything else falls to `(deny default)`, the Keychain and
//! every Unix socket included.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::{HEADER, Params, SeatbeltProfile};
use crate::SandboxError;

/// What one launch of the child may reach (see the [module documentation](self)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSdkBoundary {
    /// The only files the child may execute: Node, the CLI it starts and the `security`
    /// stand-in.
    pub executables: Vec<PathBuf>,
    /// The runtime closure (`ro_paths` of `bundle.json`).
    pub runtime: Vec<PathBuf>,
    /// Files and directories the child may read by their own path, but not write: a CA file, and
    /// the shared working directory of every launch (ADR 0053 D3), whose entries it cannot reach.
    pub read_files: Vec<PathBuf>,
    /// The launch's own read-write directories.
    pub writable: Vec<PathBuf>,
    /// The credential store, whose contents are read-write but which itself is not.
    pub store: Option<PathBuf>,
    /// The loopback port of the host's relay listener.
    pub proxy_port: u16,
    /// A sign-in launch: binding and accepting on loopback is allowed too.
    pub loopback_listener: bool,
}

impl SeatbeltProfile {
    /// Compiles the profile of one Claude Agent SDK launch. Every path must be absolute and
    /// real (`/private/var`, not `/var`).
    ///
    /// # Errors
    /// A path is relative, or the boundary names no executable or no relay port.
    pub fn compile_agent_sdk(boundary: &AgentSdkBoundary) -> Result<Self, SandboxError> {
        let invalid = |detail: String| SandboxError::InvalidSpec { detail };
        if boundary.executables.is_empty() {
            return Err(invalid(
                "the agent SDK boundary names no executable".to_owned(),
            ));
        }
        if boundary.proxy_port == 0 {
            return Err(invalid(
                "the agent SDK boundary names no relay port".to_owned(),
            ));
        }
        let roots: Vec<&Path> = boundary
            .executables
            .iter()
            .chain(&boundary.runtime)
            .chain(&boundary.read_files)
            .chain(&boundary.writable)
            .chain(&boundary.store)
            .map(PathBuf::as_path)
            .collect();
        if let Some(relative) = roots.iter().find(|path| !path.is_absolute()) {
            return Err(invalid(format!(
                "an agent SDK sandbox path is not absolute: {}",
                relative.display()
            )));
        }
        let mut params = Params::default();
        let mut source = String::from(HEADER);
        source.push_str(crate::seatbelt::base::AGENT_SDK);
        let ancestors: BTreeSet<&Path> = roots
            .iter()
            .flat_map(|root| root.ancestors().skip(1))
            .filter(|ancestor| *ancestor != Path::new("/") && !roots.contains(ancestor))
            .collect();
        for ancestor in ancestors {
            let name = params.name(ancestor);
            source.push_str(&format!(
                "(allow file-read-metadata (literal (param \"{name}\")))\n"
            ));
        }
        for runtime in &boundary.runtime {
            let name = params.name(runtime);
            source.push_str(&format!(
                "(allow file-read* file-map-executable (subpath (param \"{name}\")))\n"
            ));
        }
        for file in &boundary.read_files {
            let name = params.name(file);
            source.push_str(&format!(
                "(allow file-read* (literal (param \"{name}\")))\n"
            ));
        }
        for dir in &boundary.writable {
            let name = params.name(dir);
            source.push_str(&format!(
                "(allow file-read* file-write* (subpath (param \"{name}\")))\n"
            ));
        }
        if let Some(store) = &boundary.store {
            let name = params.name(store);
            // The last matching rule wins: the store's contents are writable, the store itself
            // only readable, so it cannot be removed, renamed or replaced.
            source.push_str(&format!(
                "(allow file-read* file-write* (subpath (param \"{name}\")))\n\
                 (deny file-write* (literal (param \"{name}\")))\n"
            ));
        }
        for executable in &boundary.executables {
            let name = params.name(executable);
            source.push_str(&format!(
                "(allow process-exec (literal (param \"{name}\")))\n\
                 (allow file-read* file-map-executable (literal (param \"{name}\")))\n"
            ));
        }
        source.push_str(&format!(
            "(allow network-outbound (remote ip \"localhost:{}\"))\n",
            boundary.proxy_port
        ));
        if boundary.loopback_listener {
            source.push_str(
                "(allow network-bind (local ip \"localhost:*\"))\n\
                 (allow network-inbound (local ip \"localhost:*\"))\n",
            );
        }
        Ok(Self {
            source,
            params: params.list,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boundary() -> AgentSdkBoundary {
        AgentSdkBoundary {
            executables: vec![
                PathBuf::from("/nix/store/b-bundle/bin/node"),
                PathBuf::from("/nix/store/b-bundle/standin/security"),
            ],
            runtime: vec![PathBuf::from("/nix/store/b-bundle")],
            read_files: vec![
                PathBuf::from("/private/var/ca/trusted.pem"),
                PathBuf::from("/private/tmp/cw/work"),
            ],
            writable: vec![PathBuf::from("/Users/u/run/home")],
            store: Some(PathBuf::from("/Users/u/profile/store")),
            proxy_port: 40123,
            loopback_listener: false,
        }
    }

    fn param(profile: &SeatbeltProfile, path: &str) -> String {
        profile
            .params()
            .iter()
            .find(|(_, value)| value == Path::new(path))
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| panic!("{path} has no parameter"))
    }

    // Given: the boundary of an inference launch
    // When: it is compiled
    // Then: the profile denies by default, executes only the allowlist, reads the shared working
    //       directory without writing it, writes only the launch's own directories and the store's
    //       contents (never the store itself), connects only to the
    //       relay's loopback port, names no Unix socket or Mach service, and holds no path text
    #[test]
    fn an_inference_launch_reaches_only_its_boundary() {
        let profile = SeatbeltProfile::compile_agent_sdk(&boundary()).unwrap();
        let source = profile.source();
        let (node, store, home, work) = (
            param(&profile, "/nix/store/b-bundle/bin/node"),
            param(&profile, "/Users/u/profile/store"),
            param(&profile, "/Users/u/run/home"),
            param(&profile, "/private/tmp/cw/work"),
        );

        assert!(source.starts_with("(version 1)\n(deny default)\n"));
        assert!(source.contains(&format!(
            "(allow process-exec (literal (param \"{node}\")))"
        )));
        assert_eq!(source.matches("(allow process-exec ").count(), 2);
        assert!(source.contains(&format!(
            "(allow file-read* file-write* (subpath (param \"{home}\")))"
        )));
        assert!(source.contains(&format!("(allow file-read* (literal (param \"{work}\")))")));
        assert!(
            !source
                .lines()
                .any(|line| line.contains("file-write") && line.contains(&format!("\"{work}\""))),
            "the working directory is never writable"
        );
        let allow_store = source
            .find(&format!(
                "(allow file-read* file-write* (subpath (param \"{store}\")))"
            ))
            .unwrap();
        let deny_store = source
            .find(&format!("(deny file-write* (literal (param \"{store}\")))"))
            .unwrap();
        assert!(allow_store < deny_store, "the store itself stays read-only");
        assert!(source.contains("(allow network-outbound (remote ip \"localhost:40123\"))"));
        assert_eq!(source.matches("network-outbound").count(), 1);
        assert!(!source.contains("network-bind"));
        assert!(!source.contains("mach-lookup"));
        assert!(!source.contains("/Users/"));
        assert!(!source.contains("/nix/store"));
        param(&profile, "/Users/u/profile");
        param(&profile, "/Users");
    }

    // Given: the boundary of a sign-in launch
    // When: it is compiled
    // Then: binding and accepting are allowed on loopback only, and outbound stays the relay port
    #[test]
    fn a_sign_in_launch_may_listen_on_loopback_only() {
        let profile = SeatbeltProfile::compile_agent_sdk(&AgentSdkBoundary {
            loopback_listener: true,
            ..boundary()
        })
        .unwrap();
        let source = profile.source();

        assert!(source.contains("(allow network-bind (local ip \"localhost:*\"))"));
        assert!(source.contains("(allow network-inbound (local ip \"localhost:*\"))"));
        assert_eq!(source.matches("network-outbound").count(), 1);
    }

    // Given: boundaries with a relative path, no executable or no relay port
    // When: each is compiled
    // Then: each is refused
    #[test]
    fn an_incomplete_boundary_is_refused() {
        for broken in [
            AgentSdkBoundary {
                writable: vec![PathBuf::from("run/home")],
                ..boundary()
            },
            AgentSdkBoundary {
                executables: Vec::new(),
                ..boundary()
            },
            AgentSdkBoundary {
                proxy_port: 0,
                ..boundary()
            },
        ] {
            assert!(
                SeatbeltProfile::compile_agent_sdk(&broken).is_err(),
                "{broken:?}"
            );
        }
    }
}
