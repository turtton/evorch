//! The product bwrap boundary of the resident Claude Agent SDK child (ADR 0048,
//! decision 4). Linux only.
//!
//! Unlike [`crate::BwrapConfig`] this boundary has no workspace, no home, no tool
//! caches and no host environment: the child sees a read-only runtime closure, an
//! empty `/work`, private tmpfs `/tmp` and `/home`, the one writable directory
//! that holds this run's SDK transcript, the egress relay socket and nothing else.
//! The network namespace is always unshared; there is no switch to turn that off
//! and no fallback to a weaker launch. Credentials travel in the process
//! environment, never in argv.

use std::{
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
};

use crate::{error::SandboxError, owned::OwnedCommand};

pub const SANDBOX_HOME: &str = "/home/sdk";
pub const SANDBOX_TMP: &str = "/tmp";
pub const SANDBOX_WORK: &str = "/work";
pub const SANDBOX_CONFIG_DIR: &str = "/session/config";
pub const SANDBOX_RELAY_SOCKET: &str = "/run/evorch/egress.sock";

/// What the inference child is allowed to see.
#[derive(Debug, Clone)]
pub struct InferenceSandbox {
    bwrap: PathBuf,
    runtime_ro: Vec<PathBuf>,
    loader: Option<PathBuf>,
    config_dir: PathBuf,
    relay_socket: PathBuf,
    extra_ro_files: Vec<(PathBuf, PathBuf)>,
}

impl InferenceSandbox {
    /// Verifies bubblewrap with the isolation this boundary needs (user, PID and
    /// network namespaces) and the inputs it will mount. `ledger` registers the
    /// probe process. Any failure is a refusal to start.
    ///
    /// # Errors
    /// bubblewrap is missing or cannot create the namespaces, or an input path
    /// is missing, relative, or (for the relay) not a socket.
    pub fn detect(
        runtime_ro: Vec<PathBuf>,
        loader: Option<PathBuf>,
        config_dir: PathBuf,
        relay_socket: PathBuf,
        ledger: Option<&crate::SpawnLedger>,
    ) -> Result<Self, SandboxError> {
        let bwrap = crate::bwrap::locate_bwrap().ok_or_else(|| SandboxError::BwrapUnavailable {
            detail: "bwrap 実行ファイルが見つかりません".to_owned(),
        })?;
        Self::detect_with_program(&bwrap, runtime_ro, loader, config_dir, relay_socket, ledger)
    }

    /// [`detect`](Self::detect) for an explicit bubblewrap executable.
    ///
    /// # Errors
    /// As [`detect`](Self::detect).
    pub fn detect_with_program(
        bwrap: &Path,
        runtime_ro: Vec<PathBuf>,
        loader: Option<PathBuf>,
        config_dir: PathBuf,
        relay_socket: PathBuf,
        ledger: Option<&crate::SpawnLedger>,
    ) -> Result<Self, SandboxError> {
        crate::bwrap::probe_owned(bwrap, ledger)?;
        Self::with_program(
            bwrap.to_path_buf(),
            runtime_ro,
            loader,
            config_dir,
            relay_socket,
        )
    }

    fn with_program(
        bwrap: PathBuf,
        runtime_ro: Vec<PathBuf>,
        loader: Option<PathBuf>,
        config_dir: PathBuf,
        relay_socket: PathBuf,
    ) -> Result<Self, SandboxError> {
        let invalid = |detail: String| SandboxError::InvalidSpec { detail };
        let existing = |path: &Path, what: &str| {
            if !path.is_absolute() || !path.exists() {
                return Err(invalid(format!(
                    "{what} は存在する絶対パスでなければなりません: {}",
                    path.display()
                )));
            }
            Ok(())
        };
        for path in runtime_ro.iter().chain(loader.iter()) {
            existing(path, "実行環境のパス")?;
        }
        existing(&config_dir, "SDK 設定ディレクトリ")?;
        if !config_dir.is_dir() {
            return Err(invalid(format!(
                "SDK 設定ディレクトリがディレクトリではありません: {}",
                config_dir.display()
            )));
        }
        existing(&relay_socket, "中継ソケット")?;
        let is_socket =
            std::fs::symlink_metadata(&relay_socket).is_ok_and(|meta| meta.file_type().is_socket());
        if !is_socket {
            return Err(invalid(format!(
                "中継ソケットがソケットではありません: {}",
                relay_socket.display()
            )));
        }
        Ok(Self {
            bwrap,
            runtime_ro,
            loader,
            config_dir,
            relay_socket,
            extra_ro_files: Vec::new(),
        })
    }

    /// Makes one more host file visible read-only (for example a test CA file).
    ///
    /// # Errors
    /// The host path is not an existing absolute path or the sandbox path is not absolute.
    pub fn with_ro_file(mut self, host: PathBuf, sandbox: PathBuf) -> Result<Self, SandboxError> {
        if !host.is_absolute() || !host.is_file() || !sandbox.is_absolute() {
            return Err(SandboxError::InvalidSpec {
                detail: format!("読み取り専用ファイルの指定が不正です: {}", host.display()),
            });
        }
        self.extra_ro_files.push((host, sandbox));
        Ok(self)
    }

    /// The bwrap argument vector. `program` and `args` run inside the boundary.
    pub fn argv(&self, program: &Path, args: &[String]) -> Vec<String> {
        let mut argv: Vec<String> = [
            "--die-with-parent",
            "--new-session",
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-net",
        ]
        .map(str::to_owned)
        .to_vec();
        let mut push = |flag: &str, first: &str, second: Option<&str>| {
            argv.push(flag.to_owned());
            argv.push(first.to_owned());
            if let Some(second) = second {
                argv.push(second.to_owned());
            }
        };
        for path in &self.runtime_ro {
            let path = path.to_string_lossy();
            push("--ro-bind", &path, Some(&path));
        }
        if let Some(loader) = &self.loader {
            let name = loader
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            push(
                "--ro-bind",
                &loader.to_string_lossy(),
                Some(&format!("/lib64/{name}")),
            );
        }
        for (host, sandbox) in &self.extra_ro_files {
            push(
                "--ro-bind",
                &host.to_string_lossy(),
                Some(&sandbox.to_string_lossy()),
            );
        }
        push("--proc", "/proc", None);
        push("--dev", "/dev", None);
        push("--tmpfs", SANDBOX_TMP, None);
        push("--tmpfs", SANDBOX_WORK, None);
        push("--dir", SANDBOX_HOME, None);
        push(
            "--bind",
            &self.config_dir.to_string_lossy(),
            Some(SANDBOX_CONFIG_DIR),
        );
        push(
            "--bind",
            &self.relay_socket.to_string_lossy(),
            Some(SANDBOX_RELAY_SOCKET),
        );
        push("--chdir", SANDBOX_WORK, None);
        argv.push("--".to_owned());
        argv.push(program.to_string_lossy().into_owned());
        argv.extend(args.iter().cloned());
        argv
    }

    /// A guard-ownable command whose whole environment is `env`; nothing is
    /// inherited, and a secret in `env` never appears in argv.
    pub fn command(
        &self,
        program: &Path,
        args: &[String],
        env: &[(String, String)],
    ) -> OwnedCommand {
        let mut command = OwnedCommand::new(&self.bwrap);
        command
            .args(self.argv(program, args))
            .env_clear()
            .envs(env.iter().cloned());
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, InferenceSandbox) {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let socket = dir.path().join("relay.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let sandbox = InferenceSandbox::with_program(
            PathBuf::from("/bin/bwrap"),
            vec![runtime],
            None,
            config,
            socket,
        )
        .unwrap();
        (dir, sandbox)
    }

    #[test]
    fn the_argv_unshares_the_network_and_mounts_only_the_listed_inputs() {
        let (dir, sandbox) = fixture();
        let argv = sandbox.argv(Path::new("/runtime/node"), &["bridge.mjs".to_owned()]);
        assert!(argv.contains(&"--unshare-net".to_owned()));
        assert!(argv.contains(&"--unshare-pid".to_owned()));
        assert!(!argv.contains(&"--share-net".to_owned()));
        let separator = argv.iter().position(|a| a == "--").unwrap();
        assert_eq!(&argv[separator + 1..], ["/runtime/node", "bridge.mjs"]);
        let binds: Vec<&String> = argv[..separator]
            .windows(3)
            .filter(|w| w[0].ends_with("bind"))
            .map(|w| &w[1])
            .collect();
        // Every host path comes from one of the explicit inputs.
        let allowed = [
            dir.path().join("runtime"),
            dir.path().join("config"),
            dir.path().join("relay.sock"),
        ];
        for host in binds {
            assert!(
                allowed.iter().any(|a| a.to_str() == Some(host)),
                "unexpected bind of {host}"
            );
        }
        assert!(
            !argv
                .iter()
                .any(|a| a == "/" || a == "/home" || a == "/run" || a == "/etc")
        );
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "--tmpfs" && w[1] == SANDBOX_WORK)
        );
    }

    #[test]
    fn missing_inputs_refuse_the_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let build = |runtime: &str, config: PathBuf, socket: PathBuf| {
            InferenceSandbox::with_program(
                PathBuf::from("/bin/bwrap"),
                vec![PathBuf::from(runtime)],
                None,
                config,
                socket,
            )
        };
        assert!(
            build(
                "/nonexistent-runtime",
                dir.path().to_path_buf(),
                dir.path().join("none.sock")
            )
            .is_err()
        );
        let plain_file = dir.path().join("plain");
        std::fs::write(&plain_file, "x").unwrap();
        // A regular file is not a relay socket.
        assert!(build("/", dir.path().to_path_buf(), plain_file).is_err());
        // A relative runtime path is refused.
        assert!(
            build(
                "relative",
                dir.path().to_path_buf(),
                dir.path().join("none.sock")
            )
            .is_err()
        );
    }
}
