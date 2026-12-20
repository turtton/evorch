//! bubblewrap による Linux コマンド隔離を提供します。

mod home;
use home::prepare_home_aliases;

#[cfg(test)]
mod home_tests;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    boundary::BoundaryMount,
    config::SandboxConfig,
    error::SandboxError,
    exec::{CommandSpec, InheritedFds, Sandbox, WrappedCommand, merge_environment},
};

const OUTPUT_DIR_ENV: &str = "EVORCH_OUTPUT_DIR";

/// 機能確認済み bubblewrap 実行方式。
#[derive(Debug, Clone)]
pub struct BwrapSandbox {
    program: PathBuf,
    config: SandboxConfig,
    scratch: PathBuf,
    _owned_scratch: Option<Arc<crate::scratch::Scratch>>,
    /// Why this bubblewrap cannot bind a descriptor, when its probe showed so.
    /// Only Linux probes; elsewhere no launch passes descriptors at all.
    fd_binds_refused: Option<String>,
}

impl BwrapSandbox {
    pub fn detect(config: SandboxConfig) -> Result<Self, SandboxError> {
        Self::detect_with_program(&automatic_program()?, config)
    }

    pub fn detect_with_program(
        program: &Path,
        config: SandboxConfig,
    ) -> Result<Self, SandboxError> {
        let fd_binds_refused = probe_with_fd_binds(program, None)?;
        Self::from_probed_program(program, config, fd_binds_refused)
    }

    pub fn detect_owned(
        config: SandboxConfig,
        ledger: &crate::SpawnLedger,
    ) -> Result<Self, SandboxError> {
        let program = automatic_program()?;
        let fd_binds_refused = probe_with_fd_binds(&program, Some(ledger))?;
        Self::from_probed_program(&program, config, fd_binds_refused)
    }

    fn from_probed_program(
        program: &Path,
        config: SandboxConfig,
        fd_binds_refused: Option<String>,
    ) -> Result<Self, SandboxError> {
        let unavailable = |error: std::io::Error| SandboxError::Unavailable {
            detail: format!("/var/tmp の作業領域を作成できません: {error}"),
        };
        let (scratch, owned) = match &config.boundary.scratch {
            Some(path) => {
                crate::scratch::ensure_layout(path).map_err(unavailable)?;
                (path.clone(), None)
            }
            None => {
                let owned = crate::scratch::Scratch::new().map_err(unavailable)?;
                (owned.path().to_path_buf(), Some(Arc::new(owned)))
            }
        };
        Ok(Self {
            program: program.to_path_buf(),
            config,
            scratch,
            _owned_scratch: owned,
            fd_binds_refused,
        })
    }

    /// Inspect arguments; `wrap` additionally prepares and validates HOME aliases.
    /// A pinned source appears as `--bind-fd`/`--ro-bind-fd` with the slot its
    /// descriptor would take; the descriptors themselves are not kept.
    pub fn build_argv(&self, spec: &CommandSpec) -> Result<Vec<String>, SandboxError> {
        let plan = self
            .config
            .boundary
            .mount_plan(Some(&self.scratch), self.config.isolate_processes);
        Ok(self.argv_for_mounts(spec, &plan.mounts)?.0)
    }

    fn argv_for_mounts(
        &self,
        spec: &CommandSpec,
        mounts: &[BoundaryMount],
    ) -> Result<(Vec<String>, InheritedFds), SandboxError> {
        self.argv_with_pins(spec, mounts, &mut pin_source)
    }

    /// The arguments, and the descriptors they name as 3, 4, ... in order.
    ///
    /// A source the plan already resolved (a fixed root) is not given to
    /// bubblewrap by pathname, which it would resolve again: `pin` opens it
    /// without following any link, once per source, and every mount of that
    /// source binds the same descriptor, each mount in a slot of its own. A
    /// source replaced by a link after it was pinned therefore redirects none
    /// of its mounts.
    ///
    /// A mount inside one bound from a descriptor, whose source is the matching
    /// path inside that source, is opened through that descriptor too: the
    /// command sees that path through the descriptor, so this mount covers the
    /// same file even after the outer source was renamed away and replaced.
    /// When the path does not exist there, nothing is left to cover and the
    /// mount is omitted.
    ///
    /// An automatic cache whose source does not exist is omitted together with
    /// its projections. Any other source that cannot be opened is left out
    /// where that only withholds access; where it is a read-only mount over a
    /// writable one, leaving it out would widen access, and wrapping fails.
    fn argv_with_pins(
        &self,
        spec: &CommandSpec,
        mounts: &[BoundaryMount],
        pin: &mut dyn FnMut(&Path) -> std::io::Result<std::os::fd::OwnedFd>,
    ) -> Result<(Vec<String>, InheritedFds), SandboxError> {
        use crate::boundary::PathAccess;
        struct Emitted<'a> {
            mount: &'a BoundaryMount,
            fd: Option<Arc<std::os::fd::OwnedFd>>,
        }
        let mut args = vec!["--die-with-parent".to_owned()];
        let mut fds = Vec::new();
        let mut pinned = std::collections::HashMap::new();
        let mut emitted = Vec::<Emitted>::new();
        if self.config.isolate_processes {
            args.push("--unshare-pid".to_owned());
        }
        let boundary = &self.config.boundary;
        for mount in mounts {
            let restricts = mount.access == PathAccess::ReadOnly
                && emitted.iter().any(|e| {
                    e.mount.access == PathAccess::ReadWrite
                        && mount.sandbox.starts_with(&e.mount.sandbox)
                });
            let refuse = |error: &dyn std::fmt::Display| {
                Err(SandboxError::InvalidSpec {
                    detail: format!(
                        "cannot pin {} to bind it read-only at {}: {error}",
                        mount.host.display(),
                        mount.sandbox.display()
                    ),
                })
            };
            let beneath = emitted
                .iter()
                .rev()
                .find(|e| mount.sandbox.starts_with(&e.mount.sandbox))
                .and_then(|e| {
                    let parent = e.fd.as_ref()?;
                    let relative = mount.sandbox.strip_prefix(&e.mount.sandbox).ok()?;
                    (!relative.as_os_str().is_empty() && mount.host == e.mount.host.join(relative))
                        .then(|| (Arc::clone(parent), relative.to_owned()))
                });
            let fd = if let Some((parent, relative)) = beneath {
                match pin_beneath(&parent, &relative) {
                    Ok(fd) => Some(Arc::new(fd)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) if restricts => return refuse(&error),
                    Err(_) => continue,
                }
            } else if mount.cache && !mount.host.exists() {
                continue;
            } else if mount.fixed_root {
                let fd = pinned
                    .entry(mount.host.as_path())
                    .or_insert_with(|| pin(&mount.host).map(Arc::new).map_err(|e| e.to_string()))
                    .clone();
                match fd {
                    Ok(fd) => Some(fd),
                    Err(error) if restricts => return refuse(&error),
                    Err(_) => continue,
                }
            } else {
                None
            };
            match &fd {
                Some(fd) => {
                    if let Some(error) = &self.fd_binds_refused {
                        return Err(SandboxError::Unavailable {
                            detail: format!(
                                "{} cannot bind a descriptor (--bind-fd/--ro-bind-fd), which {} needs; \
                                 use a newer bubblewrap, such as the one the flake pins ({error})",
                                self.program.display(),
                                mount.host.display()
                            ),
                        });
                    }
                    let slot = 3 + fds.len();
                    fds.push(Arc::clone(fd));
                    args.extend([
                        mount.fd_flag().to_owned(),
                        slot.to_string(),
                        mount.sandbox.to_string_lossy().into_owned(),
                    ]);
                }
                None => args.extend([
                    mount.flag().to_owned(),
                    mount.host.to_string_lossy().into_owned(),
                    mount.sandbox.to_string_lossy().into_owned(),
                ]),
            }
            emitted.push(Emitted { mount, fd });
        }
        args.extend(["--dev".to_owned(), "/dev".to_owned()]);
        args.extend(["--proc".to_owned(), "/proc".to_owned()]);
        if !self.config.allow_network {
            args.push("--unshare-net".to_owned());
        }
        let cwd = match spec.cwd.as_ref() {
            Some(path) if path.is_absolute() => path.clone(),
            Some(path) => boundary.workspace_root.join(path),
            None => boundary.workspace_root.clone(),
        };
        args.extend(["--chdir".to_owned(), cwd.to_string_lossy().into_owned()]);
        args.push(spec.program.clone());
        args.extend(spec.args.iter().cloned());
        Ok((args, InheritedFds(fds)))
    }
}

/// Opens `path` from `/` one component at a time without following a link,
/// so the descriptor names the source the plan chose or nothing. A final
/// component that is a link is refused as well.
fn pin_source(path: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    let relative = path
        .strip_prefix("/")
        .map_err(|_| std::io::Error::other("bind source is not a plain absolute path"))?;
    let root = rustix::fs::open("/", pin_flags().0, rustix::fs::Mode::empty())?;
    pin_beneath(&root, relative)
}

/// The open flags of a directory on the way and of the last component.
fn pin_flags() -> (rustix::fs::OFlags, rustix::fs::OFlags) {
    use rustix::fs::OFlags;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    return (
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
    );
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    return (
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
    );
}

/// Opens `relative` below the directory `base` the way [`pin_source`] opens a
/// path below `/`: plain components only, no link followed, a final link refused.
fn pin_beneath(
    base: &std::os::fd::OwnedFd,
    relative: &Path,
) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::path::Component;
    let (directory, leaf) = pin_flags();
    let names = relative
        .components()
        .map(|component| match component {
            Component::Normal(name) => Ok(name),
            _ => Err(std::io::Error::other(
                "bind source is not a plain absolute path",
            )),
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut current = base.try_clone()?;
    for (index, name) in names.iter().enumerate() {
        let flags = if index + 1 == names.len() {
            leaf
        } else {
            directory
        };
        current = rustix::fs::openat(&current, *name, flags, rustix::fs::Mode::empty())?;
    }
    if rustix::fs::FileType::from_raw_mode(rustix::fs::fstat(&current)?.st_mode)
        == rustix::fs::FileType::Symlink
    {
        return Err(std::io::Error::other("bind source is a link"));
    }
    Ok(current)
}

impl Sandbox for BwrapSandbox {
    fn with_network_access(&self) -> Result<Arc<dyn Sandbox>, SandboxError> {
        let mut networked = self.clone();
        networked.config.allow_network = true;
        Ok(Arc::new(networked))
    }

    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        // An ownership transition may have emptied a shared directory since detection.
        crate::scratch::ensure_layout(&self.scratch).map_err(|error| {
            SandboxError::Unavailable {
                detail: format!("/var/tmp の作業領域を作成できません: {error}"),
            }
        })?;
        let plan = self
            .config
            .boundary
            .mount_plan(Some(&self.scratch), self.config.isolate_processes);
        prepare_home_aliases(&plan, &self.scratch)?;
        let (args, fds) = self.argv_for_mounts(&spec, &plan.mounts)?;
        let mut env = merge_environment(spec.extra_env);
        env.retain(|(key, _)| {
            !matches!(
                key.as_str(),
                "HOME" | "TMPDIR" | "CARGO_HOME" | "RUSTUP_HOME"
            )
        });
        env.extend([
            ("HOME".to_owned(), "/tmp/home".to_owned()),
            (
                "TMPDIR".to_owned(),
                self.scratch.to_string_lossy().into_owned(),
            ),
            ("CARGO_HOME".to_owned(), "/tmp/home/.cargo".to_owned()),
            ("RUSTUP_HOME".to_owned(), "/tmp/home/.rustup".to_owned()),
        ]);
        // The host's tool output root (`tools::output`) is mounted read-only, so an
        // evorch started inside the sandbox stores its outputs in the scratch instead.
        if !env.iter().any(|(key, _)| key == OUTPUT_DIR_ENV) {
            env.push((
                OUTPUT_DIR_ENV.to_owned(),
                self.scratch.to_string_lossy().into_owned(),
            ));
        }
        let mut fallback = "/tmp/home/.cargo/bin".to_owned();
        if self.config.isolate_processes {
            fallback.push_str(":/usr/bin:/bin");
            // Nix system profiles live under unmounted /run. Their canonical
            // store paths are already read-only mounted, including bash needed
            // by compiler/linker wrappers. No additional host mount is needed.
            if let Ok(system_bin) = Path::new("/run/current-system/sw/bin").canonicalize()
                && system_bin.starts_with("/nix/store")
            {
                fallback.push(':');
                fallback.push_str(&system_bin.to_string_lossy());
            }
        }
        if let Some((_, path)) = env.iter_mut().find(|(key, _)| key == "PATH") {
            // Preserve host-selected compiler priority (notably Nix wrappers).
            // Rustup and mounted system binaries supply missing host paths.
            path.push(':');
            path.push_str(&fallback);
        } else if self.config.isolate_processes {
            env.push(("PATH".to_owned(), fallback));
        }
        Ok(WrappedCommand {
            fds,
            program: self.program.to_string_lossy().into_owned(),
            args,
            cwd: None,
            inherit_env: false,
            env,
        })
    }
}

/// Runs bubblewrap once with the features every sandbox here needs. Its
/// process is registered in `ledger`, when there is one: once
/// the ledger's spawn fence is closed the probe does not start.
pub(crate) fn probe_owned(
    program: &Path,
    ledger: Option<&crate::SpawnLedger>,
) -> Result<(), SandboxError> {
    let unavailable = |detail: String| SandboxError::Unavailable { detail };
    let mut command = crate::owned::OwnedCommand::new(program);
    command
        .args([
            "--ro-bind",
            "/",
            "/",
            "--unshare-net",
            "--die-with-parent",
            "true",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = crate::owned::OwnedSession::spawn_owned(
        ledger,
        crate::ChildKind::Other,
        Some("bwrap-probe"),
        &mut command,
    )
    .and_then(|session| session.output(None))
    .map_err(|error| unavailable(error.to_string()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(unavailable(format!(
            "機能確認が終了コード {} で失敗しました",
            output.status
        )))
    }
}

/// Probes `program` with a descriptor bind (`--ro-bind-fd`) first, so a capable
/// bubblewrap costs one launch. When that fails, the plain probe decides
/// whether the sandbox is usable at all; if it is, the result keeps the
/// descriptor probe's error, and a mount that needs a descriptor refuses to
/// wrap with it instead of falling back to a pathname.
///
/// Only Linux passes descriptors to a launch, so elsewhere only the plain probe runs.
fn probe_with_fd_binds(
    program: &Path,
    ledger: Option<&crate::SpawnLedger>,
) -> Result<Option<String>, SandboxError> {
    if !cfg!(target_os = "linux") {
        probe_owned(program, ledger)?;
        return Ok(None);
    }
    match probe_fd_binds(program, ledger) {
        Ok(()) => Ok(None),
        Err(fd_error) => {
            probe_owned(program, ledger)?;
            Ok(Some(fd_error))
        }
    }
}

/// The plain probe's features plus `/` bound from a descriptor opened like a pinned source.
fn probe_fd_binds(program: &Path, ledger: Option<&crate::SpawnLedger>) -> Result<(), String> {
    let root = pin_source(Path::new("/")).map_err(|error| error.to_string())?;
    let mut command = crate::owned::OwnedCommand::new(program);
    command
        .args([
            "--ro-bind-fd",
            "3",
            "/",
            "--unshare-net",
            "--die-with-parent",
            "true",
        ])
        .inherit_fds([Arc::new(root)])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    crate::owned::OwnedSession::spawn_owned(
        ledger,
        crate::ChildKind::Other,
        Some("bwrap-fd-probe"),
        &mut command,
    )
    .and_then(|session| session.output(None))
    .map_err(|error| error.to_string())
    .and_then(|output| {
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "the descriptor-bind probe ended with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    })
}

/// The bubblewrap that [`BwrapSandbox::detect`] and [`BwrapSandbox::detect_owned`] find on their
/// own. See [`locate_bwrap`] for the platform rule.
fn automatic_program() -> Result<PathBuf, SandboxError> {
    if !cfg!(target_os = "linux") {
        return Err(SandboxError::Unavailable {
            detail: format!(
                "bubblewrap is Linux-only; no bwrap is looked up or run on {} (ADR 0052)",
                std::env::consts::OS
            ),
        });
    }
    locate_bwrap().ok_or_else(|| SandboxError::Unavailable {
        detail: "bwrap 実行ファイルが見つかりません".to_owned(),
    })
}

/// The first executable `bwrap` on `PATH`, else the pinned Nix store path.
/// Nothing is spawned: a lookup helper would be an unregistered child.
///
/// Linux only (ADR 0052): elsewhere this finds nothing, so a `bwrap` on `PATH` is never run,
/// whichever caller asks. A test that needs a bwrap there passes it explicitly with
/// [`BwrapSandbox::detect_with_program`].
pub(crate) fn locate_bwrap() -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let on_path = std::env::var_os("PATH")
        .and_then(|path| locate_bwrap_on_path(&path, &std::env::current_dir().ok()?));
    if on_path.is_some() {
        return on_path;
    }
    let fallback =
        PathBuf::from("/nix/store/lqndphylsxqwbwm804n473pb4sqb98sh-bubblewrap-0.11.2/bin/bwrap");
    fallback.exists().then_some(fallback)
}

// Freeze relative/empty PATH entries against the lookup cwd, not a later tool's cwd.
fn locate_bwrap_on_path(path: &std::ffi::OsStr, cwd: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path).find_map(|directory| {
        let candidate = cwd.join(directory).join("bwrap");
        let meta = candidate.metadata().ok()?;
        (meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            .then(|| candidate.canonicalize().ok())
            .flatten()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boundary::{LivePaths, PathAccess, SandboxBoundary, platform_system_regions};

    #[test]
    fn relative_and_empty_path_entries_are_frozen_to_absolute_executables() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let bin = cwd.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let executable = bin.join("bwrap");
        std::fs::write(&executable, "fixture").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            locate_bwrap_on_path(std::ffi::OsStr::new("missing:bin"), &cwd),
            Some(executable.clone())
        );
        assert_eq!(
            locate_bwrap_on_path(std::ffi::OsStr::new(""), &bin),
            Some(executable.clone())
        );
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(locate_bwrap_on_path(std::ffi::OsStr::new("bin"), &cwd).is_none());
    }

    pub(super) fn sandbox(config: SandboxConfig) -> BwrapSandbox {
        let owned = Arc::new(crate::scratch::Scratch::in_temporary_base().unwrap());
        BwrapSandbox {
            program: PathBuf::from("bwrap"),
            config,
            scratch: owned.path().to_path_buf(),
            _owned_scratch: Some(owned),
            fd_binds_refused: None,
        }
    }

    pub(super) fn is_mount(flag: &str) -> bool {
        matches!(
            flag,
            "--bind" | "--bind-try" | "--ro-bind" | "--ro-bind-try" | "--bind-fd" | "--ro-bind-fd"
        )
    }

    /// The path a pinned source descriptor names now.
    pub(super) fn fd_path(fd: &std::os::fd::OwnedFd) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap()
        }
        #[cfg(target_vendor = "apple")]
        {
            use std::os::unix::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_vec(
                rustix::fs::getpath(fd).unwrap().into_bytes(),
            ))
        }
    }

    /// Every mount of `args` as (flag, source, destination). A descriptor mount
    /// is shown with its pathname flag and the path its descriptor names.
    pub(super) fn mounts(args: &[String], fds: &InheritedFds) -> Vec<[String; 3]> {
        let mut found = Vec::new();
        let mut index = 0;
        while index + 2 < args.len() {
            let window = &args[index..index + 3];
            if !is_mount(&window[0]) {
                index += 1;
                continue;
            }
            let mount = match window[0].strip_suffix("-fd") {
                Some(flag) => {
                    let slot: usize = window[1].parse().unwrap();
                    let source = fd_path(&fds.0[slot - 3]);
                    [
                        flag.to_owned(),
                        source.to_string_lossy().into_owned(),
                        window[2].clone(),
                    ]
                }
                None => [window[0].clone(), window[1].clone(), window[2].clone()],
            };
            found.push(mount);
            index += 3;
        }
        found
    }

    /// The mounts `sandbox` would pass for `spec`, with pinned sources resolved.
    pub(super) fn planned_mounts(sandbox: &BwrapSandbox, spec: &CommandSpec) -> Vec<[String; 3]> {
        let plan = sandbox
            .config
            .boundary
            .mount_plan(Some(&sandbox.scratch), sandbox.config.isolate_processes);
        let (args, fds) = sandbox.argv_for_mounts(spec, &plan.mounts).unwrap();
        mounts(&args, &fds)
    }

    pub(super) fn spec(cwd: Option<PathBuf>) -> CommandSpec {
        CommandSpec {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), "true".to_owned()],
            cwd,
            extra_env: Vec::new(),
        }
    }

    // Given: 既定構成 / When: 引数を構築 / Then: 読取 bind・作業領域・一時 HOME・ネットワーク拒否が含まれる
    #[test]
    fn default_argv_contains_isolation() {
        let sandbox = sandbox(SandboxConfig::new(PathBuf::from("/workspace")));
        let scratch = sandbox.scratch.to_string_lossy().into_owned();
        let argv = sandbox.build_argv(&spec(None)).unwrap();
        assert!(
            argv.windows(3)
                .any(|args| args == ["--bind", "/workspace", "/workspace"])
        );
        assert!(
            argv.windows(3)
                .any(|args| args[0] == "--bind" && args[1] == scratch && args[2] == "/tmp")
        );
        assert!(
            argv.windows(3)
                .any(|args| args[0] == "--bind" && args[1] == scratch && args[2] == args[1])
        );
        assert!(!argv.iter().any(|arg| arg == "--tmpfs"));
        assert!(argv.contains(&"--unshare-net".to_owned()));
        let mounted = planned_mounts(&sandbox, &spec(None));
        for path in platform_system_regions() {
            let path = path.to_str().unwrap();
            assert!(
                mounted
                    .iter()
                    .any(|m| m[0].starts_with("--ro-bind") && m[1] == path && m[2] == path),
                "{path}"
            );
        }
    }

    // Given: ネットワーク許可構成 / When: 引数を構築 / Then: ネットワーク分離を指定しない
    #[test]
    fn allow_network_omits_unshare() {
        let argv = sandbox(SandboxConfig::new(PathBuf::from("/workspace")).allow_network(true))
            .build_argv(&spec(None))
            .unwrap();
        assert!(!argv.contains(&"--unshare-net".to_owned()));
    }

    #[test]
    fn private_processes_are_opt_in_and_preserved_with_network_access() {
        let rustup = tempfile::tempdir().unwrap();
        let toolchains = rustup.path().join("toolchains");
        std::fs::create_dir(&toolchains).unwrap();
        std::fs::write(rustup.path().join("settings.toml"), "private settings").unwrap();
        let mut config = SandboxConfig::new(PathBuf::from("/workspace"));
        config.boundary.rustup_home = Some(rustup.path().to_path_buf());
        let default = sandbox(config.clone());
        let mut command = spec(None);
        command.extra_env = vec![(
            "PATH".into(),
            "/preferred/bin:/run/current-system/sw/bin".into(),
        )];
        let path = |wrapped: &WrappedCommand| {
            wrapped
                .env
                .iter()
                .find(|(key, _)| key == "PATH")
                .unwrap()
                .1
                .clone()
        };
        assert_eq!(
            path(&default.wrap(command.clone()).unwrap()),
            "/preferred/bin:/run/current-system/sw/bin:/tmp/home/.cargo/bin"
        );
        assert!(
            !default
                .build_argv(&spec(None))
                .unwrap()
                .iter()
                .any(|arg| arg == "--unshare-pid")
        );
        let toolchains = toolchains.to_string_lossy().into_owned();
        assert!(
            !default
                .build_argv(&command)
                .unwrap()
                .windows(3)
                .any(|args| {
                    args[0] == "--ro-bind" && args[1] == toolchains && args[2] == toolchains
                })
        );
        let isolated = sandbox(config.isolate_processes());
        for boundary in [
            isolated.wrap(command.clone()).unwrap(),
            isolated
                .with_network_access()
                .unwrap()
                .wrap(command)
                .unwrap(),
        ] {
            assert!(boundary.args.iter().any(|arg| arg == "--unshare-pid"));
            assert!(boundary.args.windows(3).any(|args| {
                args[0] == "--ro-bind" && args[1] == toolchains && args[2] == toolchains
            }));
            for forbidden in [
                rustup.path().to_path_buf(),
                rustup.path().join("settings.toml"),
            ] {
                assert!(!boundary.args.windows(3).any(|args| {
                    args[0] == "--ro-bind" && args[2] == forbidden.to_string_lossy()
                }));
            }
            assert!(path(&boundary).starts_with(
                "/preferred/bin:/run/current-system/sw/bin:/tmp/home/.cargo/bin:/usr/bin:/bin"
            ));
        }
    }

    #[test]
    fn network_only_variant_preserves_every_other_boundary() {
        let sandbox = sandbox(
            SandboxConfig::new(PathBuf::from("/workspace"))
                .ro_bind("/opt/readonly")
                .rw_bind("/opt/writable"),
        );
        let command = spec(Some(PathBuf::from("/workspace/sub")));
        let original = sandbox.wrap(command.clone()).expect("isolated wrap");
        let network = sandbox
            .with_network_access()
            .expect("network variant")
            .wrap(command)
            .expect("network wrap");
        assert!(original.args.contains(&"--unshare-net".to_owned()));
        assert!(!network.args.contains(&"--unshare-net".to_owned()));
        assert_eq!(
            network.args,
            original
                .args
                .into_iter()
                .filter(|arg| arg != "--unshare-net")
                .collect::<Vec<_>>()
        );
        assert_eq!(network.program, original.program);
        assert_eq!(network.env, original.env);
    }

    // Given: 個別作業ディレクトリ / When: 引数を構築 / Then: 指定ディレクトリへ移動する
    #[test]
    fn spec_cwd_overrides_workspace() {
        let argv = sandbox(SandboxConfig::new(PathBuf::from("/workspace")))
            .build_argv(&spec(Some(PathBuf::from("/workspace/sub"))))
            .unwrap();
        assert!(
            argv.windows(2)
                .any(|args| args == ["--chdir", "/workspace/sub"])
        );
    }

    // Given: 追加の読み取り bind / When: 引数を構築 / Then: 追加パスが含まれる
    #[test]
    fn extra_ro_bind_is_included() {
        let argv = sandbox(SandboxConfig::new(PathBuf::from("/workspace")).ro_bind("/opt/data"))
            .build_argv(&spec(None))
            .unwrap();
        assert!(
            argv.windows(3)
                .any(|args| args == ["--ro-bind-try", "/opt/data", "/opt/data"])
        );
    }

    // Given: 追加の読み書き bind / When: 引数を構築 / Then: 必須 bind として追加パスが含まれる
    #[test]
    fn rw_bind_appends_bind_flag() {
        let argv =
            sandbox(SandboxConfig::new(PathBuf::from("/workspace")).rw_bind("/repo/.git/objects"))
                .build_argv(&spec(None))
                .unwrap();
        assert!(
            argv.windows(3)
                .any(|args| args == ["--bind", "/repo/.git/objects", "/repo/.git/objects"])
        );
    }

    // Given: 読取親 bind と読み書き子 bind / When: 引数を構築 / Then: 子 bind が親 bind を後から上書きする
    #[test]
    fn rw_binds_ordered_after_ro_binds() {
        let argv = sandbox(
            SandboxConfig::new(PathBuf::from("/workspace"))
                .ro_bind("/repo/.git")
                .rw_bind("/repo/.git/objects"),
        )
        .build_argv(&spec(None))
        .unwrap();
        let ro_bind_index = argv
            .windows(3)
            .position(|args| args == ["--ro-bind-try", "/repo/.git", "/repo/.git"])
            .expect("読み取り親 bind が含まれるはずです");
        let rw_bind_index = argv
            .windows(3)
            .position(|args| args == ["--bind", "/repo/.git/objects", "/repo/.git/objects"])
            .expect("読み書き子 bind が含まれるはずです");
        assert!(ro_bind_index < rw_bind_index);
    }

    // Given: 存在しない bwrap / When: 機能確認 / Then: 利用不可として閉じる
    #[test]
    fn missing_program_fails_closed() {
        let result = BwrapSandbox::detect_with_program(
            Path::new("/nonexistent/bwrap"),
            SandboxConfig::new(PathBuf::from("/workspace")),
        );
        assert!(matches!(result, Err(SandboxError::Unavailable { .. })));
    }

    // Given: a recording bwrap first on PATH / When: bwrap is detected automatically, with and
    // without a ledger / Then: it ran only on Linux; elsewhere detection fails before any lookup
    // (ADR 0052). Passing the same program explicitly still runs it on every platform.
    #[test]
    fn automatic_detection_runs_a_bwrap_on_path_only_on_linux() {
        let fake = crate::fake_bwrap::FakeBwrap::run_isolated(
            "bwrap::tests::automatic_detection_runs_a_bwrap_on_path_only_on_linux",
            || {
                let dir = tempfile::tempdir().unwrap();
                let ledger = crate::SpawnLedger::new();
                let results = [
                    BwrapSandbox::detect(SandboxConfig::new(dir.path().into())).map(drop),
                    BwrapSandbox::detect_owned(SandboxConfig::new(dir.path().into()), &ledger)
                        .map(drop),
                ];
                for result in results {
                    if cfg!(target_os = "linux") {
                        result.expect("the fake bwrap passes the probe");
                    } else {
                        assert!(matches!(result, Err(SandboxError::Unavailable { .. })));
                    }
                }
            },
        );
        let Some(fake) = fake else { return };
        assert_eq!(fake.ran(), cfg!(target_os = "linux"));
        let dir = tempfile::tempdir().unwrap();
        BwrapSandbox::detect_with_program(&fake.program(), SandboxConfig::new(dir.path().into()))
            .expect("an explicit program is still probed");
        assert!(fake.ran(), "the explicit program was run");
    }

    // Given: 機能確認を通過する疑似 bwrap / When: 構築してコマンドを包む / Then: プログラムは検出結果を使う
    #[test]
    fn wrap_uses_detected_program() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("テンポラリディレクトリを作成できるはずです");
        let script = dir.path().join("fake-bwrap");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").expect("疑似 bwrap を作成できるはずです");
        // fs::write はハンドルを閉じてから返るため、後続の実行で ETXTBSY にならない。
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("疑似 bwrap に実行権限を設定できるはずです");
        let sandbox = BwrapSandbox::detect_with_program(
            &script,
            SandboxConfig::new(PathBuf::from("/workspace")),
        )
        .expect("サンドボックスを構築できるはずです");
        let wrapped = sandbox.wrap(spec(None)).expect("コマンドを包めるはずです");
        assert_eq!(
            wrapped.program,
            script.display().to_string(),
            "ラップ結果のプログラムは検出された bwrap を使うはずです"
        );
    }

    // Given: a boundary with every region kind / When: building bwrap argv from it /
    // Then: every region is mounted and every host-path mount is a listed region
    #[test]
    fn bwrap_mounts_exactly_the_boundary_regions() {
        let cache = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cache.path().join("registry/src")).unwrap();
        std::fs::create_dir_all(cache.path().join("bin")).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let mut boundary = SandboxBoundary::new(PathBuf::from("/workspace"))
            .cargo_cache(cache.path())
            .read_only("/opt/readonly")
            .read_write("/opt/writable")
            .with_scratch(scratch.path());
        boundary.rustup_home = None;
        let config = SandboxConfig::from_boundary(boundary);
        let regions = config.boundary().regions();
        let sandbox = BwrapSandbox {
            program: PathBuf::from("bwrap"),
            scratch: scratch.path().to_path_buf(),
            _owned_scratch: None,
            fd_binds_refused: None,
            config,
        };
        let argv = sandbox.build_argv(&spec(None)).unwrap();
        let mounts = planned_mounts(&sandbox, &spec(None))
            .into_iter()
            .map(|[flag, source, destination]| (flag, source, destination))
            .collect::<Vec<_>>();
        for region in &regions {
            let host = region.path.to_string_lossy();
            let mounted = mounts.iter().any(|(flag, source, _)| {
                *source == host
                    && match region.access {
                        crate::PathAccess::ReadWrite => flag.starts_with("--bind"),
                        crate::PathAccess::ReadOnly => flag.starts_with("--ro-bind"),
                    }
            });
            let missing_cache = !region.path.exists() && region.path.starts_with(cache.path());
            assert!(mounted || missing_cache, "{host} is not mounted: {argv:?}");
        }
        for (_, source, _) in &mounts {
            assert!(
                regions
                    .iter()
                    .any(|region| region.path == Path::new(source)),
                "{source} is mounted but not in the boundary"
            );
        }
    }

    // Given: a read-only region whose parent also contains the project root /
    // When: building bwrap argv / Then: the shared parent is not mounted, so the
    // shell sees only the boundary regions that file tools also check
    #[test]
    fn read_only_sibling_does_not_mount_the_shared_parent() {
        let config =
            SandboxConfig::new(PathBuf::from("/srv/repos/project")).ro_bind("/srv/repos/other");
        let regions = config.boundary().regions();
        let argv = sandbox(config).build_argv(&spec(None)).unwrap();

        assert!(
            !argv.iter().any(|arg| arg == "/srv/repos"),
            "parent of a read-only region was mounted: {argv:?}"
        );
        assert!(
            argv.windows(3)
                .any(|args| args == ["--ro-bind-try", "/srv/repos/other", "/srv/repos/other"])
        );
        for args in argv
            .windows(3)
            .filter(|args| matches!(args[0].as_str(), "--ro-bind" | "--ro-bind-try"))
        {
            assert!(
                regions
                    .iter()
                    .any(|region| region.path == Path::new(&args[1])),
                "{} is mounted but not in the boundary",
                args[1]
            );
        }
    }

    // Given: a configured scratch directory / When: wrapping / Then: it is bound at its host
    // path and at /tmp, TMPDIR names the host path, and HOME and caches stay under /tmp/home
    #[test]
    fn configured_scratch_is_shared_by_host_path_and_tmp() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("thread");
        let cache = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cache.path().join("registry/src")).unwrap();
        let mut config = SandboxConfig::new(PathBuf::from("/workspace"))
            .cargo_cache(cache.path())
            .scratch_dir(&path);
        config.boundary.rustup_home = None;
        let sandbox = BwrapSandbox {
            program: PathBuf::from("bwrap"),
            scratch: path.clone(),
            _owned_scratch: None,
            fd_binds_refused: None,
            config,
        };
        let wrapped = sandbox.wrap(spec(None)).unwrap();
        assert!(path.join("home/.cargo").is_dir());
        let host = path.to_string_lossy().into_owned();
        let tmp = wrapped
            .args
            .windows(3)
            .position(|args| args == ["--bind", host.as_str(), "/tmp"])
            .unwrap();
        let same = wrapped
            .args
            .windows(3)
            .position(|args| args == ["--bind", host.as_str(), host.as_str()])
            .unwrap();
        let cache_mount = wrapped
            .args
            .windows(3)
            .position(|args| args[0] == "--ro-bind" && args[2] == "/tmp/home/.cargo/registry/src")
            .unwrap();
        assert!(tmp < cache_mount && same < cache_mount);
        for (key, value) in [
            ("TMPDIR", host.as_str()),
            ("HOME", "/tmp/home"),
            ("CARGO_HOME", "/tmp/home/.cargo"),
            ("RUSTUP_HOME", "/tmp/home/.rustup"),
            ("EVORCH_OUTPUT_DIR", host.as_str()),
        ] {
            assert!(
                wrapped.env.contains(&(key.to_owned(), value.to_owned())),
                "{key}: {:?}",
                wrapped.env
            );
        }
        let networked = sandbox
            .with_network_access()
            .unwrap()
            .wrap(spec(None))
            .unwrap();
        assert!(networked.env.contains(&("TMPDIR".to_owned(), host.clone())));
    }

    // Given: bubblewrap 方式 / When: コマンドを包む / Then: HOME は隔離先へ固定される
    #[test]
    fn wrapped_environment_overrides_home() {
        let wrapped = sandbox(SandboxConfig::new(PathBuf::from("/workspace")))
            .wrap(spec(None))
            .expect("コマンドを包めるはずです");
        assert!(
            wrapped
                .env
                .contains(&("HOME".to_owned(), "/tmp/home".to_owned()))
        );
    }

    // Given: 出力先を明示したコマンド / When: コマンドを包む / Then: scratch で上書きしない
    #[test]
    fn explicit_output_dir_is_kept() {
        let mut command = spec(None);
        command.extra_env = vec![("EVORCH_OUTPUT_DIR".into(), "/workspace/out".into())];
        let wrapped = sandbox(SandboxConfig::new(PathBuf::from("/workspace")))
            .wrap(command)
            .expect("コマンドを包めるはずです");
        let outputs: Vec<_> = wrapped
            .env
            .iter()
            .filter(|(key, _)| key == "EVORCH_OUTPUT_DIR")
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(outputs, ["/workspace/out"]);
    }

    // Given: a command whose extra environment also names the sandbox's forced variables
    // When: the command is wrapped
    // Then: the forced values win once each, and the other extra variables pass through
    #[test]
    fn forced_variables_win_over_extra_environment() {
        let mut command = spec(None);
        command.extra_env = ["HOME", "TMPDIR", "CARGO_HOME", "RUSTUP_HOME"]
            .into_iter()
            .map(|key| (key.to_owned(), "/host".to_owned()))
            .chain([("CARGO_NET_OFFLINE".to_owned(), "true".to_owned())])
            .collect();
        let sandbox = sandbox(SandboxConfig::new(PathBuf::from("/workspace")));
        let scratch = sandbox.scratch.to_string_lossy().into_owned();

        let wrapped = sandbox.wrap(command).expect("コマンドを包めるはずです");

        for (key, value) in [
            ("HOME", "/tmp/home"),
            ("TMPDIR", scratch.as_str()),
            ("CARGO_HOME", "/tmp/home/.cargo"),
            ("RUSTUP_HOME", "/tmp/home/.rustup"),
            ("CARGO_NET_OFFLINE", "true"),
        ] {
            let values: Vec<_> = wrapped
                .env
                .iter()
                .filter(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
                .collect();
            assert_eq!(values, [value], "{key}");
        }
    }

    // Given: a sandbox whose allowed directories are declared after it was built
    // When: the declaration changes between two commands
    // Then: each command mounts the list current at that moment, with the run's access
    #[test]
    fn allowed_directories_follow_the_live_list_between_commands() {
        let allowed = LivePaths::new(vec![PathBuf::from("/srv/first")]);
        let read_only = sandbox(SandboxConfig::from_boundary(
            SandboxBoundary::new(PathBuf::from("/workspace"))
                .with_allowed(allowed.clone(), PathAccess::ReadOnly),
        ));
        let writable = sandbox(SandboxConfig::from_boundary(
            SandboxBoundary::new(PathBuf::from("/workspace"))
                .with_allowed(allowed.clone(), PathAccess::ReadWrite),
        ));
        let mounted = |sandbox: &BwrapSandbox, flag: &str, path: &str| {
            sandbox
                .build_argv(&spec(None))
                .unwrap()
                .windows(3)
                .any(|args| args == [flag, path, path])
        };
        assert!(mounted(&read_only, "--ro-bind-try", "/srv/first"));
        assert!(mounted(&writable, "--bind-try", "/srv/first"));

        allowed.set(vec![PathBuf::from("/srv/second")]);

        for (sandbox, flag) in [(&read_only, "--ro-bind-try"), (&writable, "--bind-try")] {
            assert!(mounted(sandbox, flag, "/srv/second"));
            assert!(
                !sandbox
                    .build_argv(&spec(None))
                    .unwrap()
                    .iter()
                    .any(|arg| arg == "/srv/first")
            );
        }
        let networked = read_only
            .with_network_access()
            .unwrap()
            .wrap(spec(None))
            .unwrap();
        assert!(
            networked
                .args
                .windows(3)
                .any(|args| args == ["--ro-bind-try", "/srv/second", "/srv/second"])
        );
    }

    // Given: a boundary with every region kind, including an allowed parent directory
    // When: building bwrap argv
    // Then: host-path mounts follow `regions()` order, the `/tmp` alias precedes allowed
    // directories, and the scratch, output, caches and project root come after them
    #[test]
    fn argv_mounts_host_paths_in_region_order() {
        let cache = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cache.path().join("registry/src")).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let mut boundary = SandboxBoundary::new(PathBuf::from("/var/project"))
            .with_allowed(
                LivePaths::new(vec![PathBuf::from("/var"), PathBuf::from("/tmp/notes")]),
                PathAccess::ReadOnly,
            )
            .cargo_cache(cache.path())
            .read_only("/var/tmp/out")
            .read_write("/opt/writable")
            .with_scratch(scratch.path());
        boundary.rustup_home = None;
        let regions = boundary
            .regions()
            .into_iter()
            .filter(|region| region.path.exists() || !region.path.starts_with(cache.path()))
            .map(|region| region.path.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let sandbox = BwrapSandbox {
            program: PathBuf::from("bwrap"),
            scratch: scratch.path().to_path_buf(),
            _owned_scratch: None,
            fd_binds_refused: None,
            config: SandboxConfig::from_boundary(boundary),
        };
        let argv = sandbox.build_argv(&spec(None)).unwrap();
        let mounts = planned_mounts(&sandbox, &spec(None));
        let host_paths = mounts
            .iter()
            .filter(|args| args[2] != "/tmp")
            .map(|args| args[1].clone())
            .collect::<Vec<_>>();
        assert_eq!(host_paths, regions);
        let position = |destination: &str| {
            mounts
                .iter()
                .position(|args| args[2] == destination)
                .unwrap_or_else(|| panic!("{destination} is not mounted: {argv:?}"))
        };
        let scratch = scratch.path().to_string_lossy().into_owned();
        assert!(position("/tmp") < position("/tmp/notes"));
        for later in [
            scratch.as_str(),
            "/var/tmp/out",
            "/opt/writable",
            "/var/project",
        ] {
            assert!(position("/var") < position(later), "{later}");
        }
    }

    // Given: a Cargo cache inside a writable allowed HOME subtree, so the plan classifies its
    // source writable / When: the source is swapped for a link to a directory outside, after the
    // descriptors were opened, and then the same plan is opened again / Then: the bind is made from
    // a descriptor of the original source, never by pathname, and after the swap the source is left
    // out instead of following the link.
    #[test]
    fn a_writable_cache_source_is_pinned_and_a_swap_cannot_redirect_it() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let home = root.join("home");
        let shared = home.join("shared");
        let outside = root.join("outside");
        let cargo = shared.join("cargo");
        let source = cargo.join("registry/src");
        for dir in [&source, &outside] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let mut boundary = SandboxBoundary::new(root.join("project"))
            .cargo_cache(&cargo)
            .with_allowed(LivePaths::new(vec![shared.clone()]), PathAccess::ReadWrite);
        boundary.host_home = Some(home.clone());
        boundary.rustup_home = None;
        let sandbox = sandbox(SandboxConfig::from_boundary(boundary));
        let plan = sandbox
            .config
            .boundary
            .mount_plan(Some(&sandbox.scratch), false);
        let destination = "/tmp/home/.cargo/registry/src";

        let (args, fds) = sandbox.argv_for_mounts(&spec(None), &plan.mounts).unwrap();
        let at = args
            .windows(3)
            .position(|a| a[0] == "--bind-fd" && a[2] == destination)
            .expect("the writable cache is bound from a descriptor");
        let pinned = &fds.0[args[at + 1].parse::<usize>().unwrap() - 3];
        assert!(!args.iter().any(|arg| Path::new(arg) == source));

        let moved = root.join("moved");
        std::fs::rename(&source, &moved).unwrap();
        std::os::unix::fs::symlink(&outside, &source).unwrap();

        let stat = rustix::fs::fstat(pinned).unwrap();
        let original = std::fs::metadata(&moved).unwrap();
        assert_eq!(
            (stat.st_dev as u64, stat.st_ino as u64),
            (original.dev(), original.ino())
        );
        let (args, fds) = sandbox.argv_for_mounts(&spec(None), &plan.mounts).unwrap();
        assert!(!args.windows(3).any(|a| a[2] == destination), "{args:?}");
        assert!(fds.0.iter().all(|fd| fd_path(fd) != outside));
        assert!(!args.iter().any(|arg| Path::new(arg).starts_with(&outside)));
    }

    fn fixed(host: &Path, destination: &str, access: PathAccess) -> BoundaryMount {
        BoundaryMount {
            host: host.into(),
            sandbox: destination.into(),
            access,
            optional: true,
            host_region: false,
            home_alias: false,
            cache: false,
            identity: None,
            fixed_root: true,
        }
    }

    fn scratch_mount(scratch: &Path) -> BoundaryMount {
        BoundaryMount {
            fixed_root: false,
            ..fixed(scratch, "/tmp", PathAccess::ReadWrite)
        }
    }

    // Given: a source mounted writable and then read-only at the same destination over the
    // writable scratch / When: the source is renamed and replaced by a link right after it is
    // first opened / Then: it was opened once, and both mounts bind that original directory, each
    // from a slot of its own; nothing follows the link.
    #[test]
    fn a_source_is_pinned_once_so_a_swap_between_its_mounts_redirects_neither() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (source, outside, moved, scratch) = (
            root.join("cargo/registry/src"),
            root.join("outside"),
            root.join("moved"),
            root.join("scratch"),
        );
        for dir in [&source, &outside, &scratch] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let destination = "/tmp/home/.cargo/registry/src";
        let mounts = [
            scratch_mount(&scratch),
            fixed(&source, destination, PathAccess::ReadWrite),
            fixed(&source, destination, PathAccess::ReadOnly),
        ];
        let sandbox = sandbox(SandboxConfig::new(root.join("project")));
        let mut opened = 0;
        let (args, fds) = sandbox
            .argv_with_pins(&spec(None), &mounts, &mut |path| {
                opened += 1;
                let fd = pin_source(path)?;
                std::fs::rename(&source, &moved).unwrap();
                std::os::unix::fs::symlink(&outside, &source).unwrap();
                Ok(fd)
            })
            .unwrap();

        assert_eq!(opened, 1);
        let binds: Vec<_> = args.windows(3).filter(|a| a[2] == destination).collect();
        assert_eq!(
            binds.iter().map(|a| a[0].as_str()).collect::<Vec<_>>(),
            ["--bind-fd", "--ro-bind-fd"]
        );
        assert_ne!(binds[0][1], binds[1][1]);
        let original = std::fs::metadata(&moved).unwrap();
        for bind in binds {
            let stat = rustix::fs::fstat(&*fds.0[bind[1].parse::<usize>().unwrap() - 3]).unwrap();
            assert_eq!(
                (stat.st_dev as u64, stat.st_ino as u64),
                (original.dev(), original.ino())
            );
        }
    }

    // Given: sources that cannot be pinned / When: wrapping / Then: a read-only mount over a
    // writable one fails the wrap, since leaving it out would leave the destination writable;
    // a read-only mount over nothing writable and a writable mount are left out.
    #[test]
    fn an_unpinnable_restriction_fails_the_wrap_and_an_unpinnable_grant_is_left_out() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let scratch = root.join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let gone = root.join("gone");
        let sandbox = sandbox(SandboxConfig::new(root.join("project")));
        let refuse = &mut |_: &Path| Err(std::io::Error::other("replaced"));

        let restriction = [
            scratch_mount(&scratch),
            fixed(&gone, "/tmp/home/.cargo", PathAccess::ReadOnly),
        ];
        let error = sandbox
            .argv_with_pins(&spec(None), &restriction, refuse)
            .unwrap_err();
        assert!(matches!(error, SandboxError::InvalidSpec { .. }), "{error}");
        assert!(error.to_string().contains("/tmp/home/.cargo"), "{error}");

        let grants = [
            fixed(&gone, "/opt/tool", PathAccess::ReadOnly),
            scratch_mount(&scratch),
            fixed(&gone, "/tmp/home/shared", PathAccess::ReadWrite),
        ];
        let (args, fds) = sandbox
            .argv_with_pins(&spec(None), &grants, refuse)
            .unwrap();
        assert!(fds.0.is_empty());
        assert!(
            !args
                .iter()
                .any(|arg| arg == "/opt/tool" || arg == "/tmp/home/shared")
        );
    }

    // Given: a writable source pinned at a destination and a read-only child mounted by pathname
    // inside it / When: the source is renamed away and replaced by an empty directory right after
    // it is pinned / Then: the child is still bound read-only, from the original source's child,
    // so it does not turn writable through the pinned parent.
    #[test]
    fn a_child_inside_a_pinned_source_is_opened_through_that_source() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (source, moved, scratch) = (
            root.join("cargo/registry/src"),
            root.join("moved"),
            root.join("scratch"),
        );
        let locked = source.join("locked");
        for dir in [&locked, &scratch] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let destination = "/tmp/home/.cargo/registry/src";
        let child = BoundaryMount {
            fixed_root: false,
            ..fixed(
                &locked,
                "/tmp/home/.cargo/registry/src/locked",
                PathAccess::ReadOnly,
            )
        };
        let mounts = [
            scratch_mount(&scratch),
            fixed(&source, destination, PathAccess::ReadWrite),
            child,
        ];
        let sandbox = sandbox(SandboxConfig::new(root.join("project")));
        let (args, fds) = sandbox
            .argv_with_pins(&spec(None), &mounts, &mut |path| {
                let fd = pin_source(path)?;
                std::fs::rename(&source, &moved).unwrap();
                std::fs::create_dir(&source).unwrap();
                Ok(fd)
            })
            .unwrap();

        let bind = args
            .windows(3)
            .find(|a| a[2] == "/tmp/home/.cargo/registry/src/locked")
            .expect("the child is still bound");
        assert_eq!(bind[0], "--ro-bind-fd", "{args:?}");
        let stat = rustix::fs::fstat(&*fds.0[bind[1].parse::<usize>().unwrap() - 3]).unwrap();
        let original = std::fs::metadata(moved.join("locked")).unwrap();
        assert_eq!(
            (stat.st_dev as u64, stat.st_ino as u64),
            (original.dev(), original.ino())
        );
    }

    // Given: a read-only custom CARGO_HOME inside an allowed HOME subtree, with one cache present
    // and the others absent / When: wrapping / Then: the absent caches and their projections are
    // omitted together and the wrap succeeds, while the present cache is still bound read-only.
    #[test]
    fn absent_cache_families_are_omitted_instead_of_failing_the_wrap() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let home = root.join("home");
        let shared = home.join("shared");
        let cargo = shared.join("cargo");
        std::fs::create_dir_all(cargo.join("registry/src")).unwrap();
        let mut boundary = SandboxBoundary::new(root.join("project"))
            .cargo_cache(&cargo)
            .with_allowed(LivePaths::new(vec![shared.clone()]), PathAccess::ReadOnly);
        boundary.host_home = Some(home.clone());
        boundary.rustup_home = None;
        let sandbox = sandbox(SandboxConfig::from_boundary(boundary));
        let plan = sandbox
            .config
            .boundary
            .mount_plan(Some(&sandbox.scratch), false);
        assert!(
            plan.mounts
                .iter()
                .any(|m| m.sandbox == Path::new("/tmp/home/.cargo/git/checkouts")),
            "the plan holds the absent cache"
        );

        let (args, _) = sandbox.argv_for_mounts(&spec(None), &plan.mounts).unwrap();
        assert!(
            !args.iter().any(|arg| arg.contains("git/checkouts")),
            "{args:?}"
        );
        assert!(
            args.windows(3)
                .any(|a| a[0] == "--ro-bind-fd" && a[2] == "/tmp/home/.cargo/registry/src"),
            "{args:?}"
        );
    }

    // Given: a bubblewrap whose probe could not bind a descriptor / When: wrapping a plan with
    // and without a pinned source / Then: the first fails as unavailable instead of falling back to
    // a pathname, and the second wraps.
    #[test]
    fn a_bubblewrap_without_descriptor_binds_refuses_only_plans_that_need_them() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("cache");
        std::fs::create_dir_all(&source).unwrap();
        let mut sandbox = sandbox(SandboxConfig::new(root.join("project")));
        sandbox.fd_binds_refused = Some("probe failed".into());

        let error = sandbox
            .argv_with_pins(
                &spec(None),
                &[fixed(&source, "/cache", PathAccess::ReadOnly)],
                &mut pin_source,
            )
            .unwrap_err();
        assert!(matches!(error, SandboxError::Unavailable { .. }), "{error}");
        assert!(error.to_string().contains("--bind-fd"), "{error}");
        let plain = BoundaryMount {
            fixed_root: false,
            ..fixed(&source, "/cache", PathAccess::ReadOnly)
        };
        let (args, _) = sandbox
            .argv_with_pins(&spec(None), &[plain], &mut pin_source)
            .unwrap();
        assert!(
            args.windows(3)
                .any(|a| a[0] == "--ro-bind-try" && a[2] == "/cache")
        );
    }

    #[test]
    fn a_probe_is_registered_in_the_ledger_and_refused_once_its_fence_closes() {
        let ledger = crate::SpawnLedger::new();

        // `true` ignores the probe's arguments, so it stands for a capable bwrap.
        probe_owned(Path::new("true"), Some(&ledger)).unwrap();
        let stats = ledger.child_stats();
        assert_eq!(
            (stats.registered, stats.reaped, stats.unconfirmed),
            (1, 1, 0)
        );
        ledger.close_fence();
        let refused = probe_owned(Path::new("true"), Some(&ledger));

        assert!(refused.is_err(), "no probe starts under a closed fence");
        assert_eq!(ledger.child_stats().registered, 1);
    }
}
