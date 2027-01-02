//! bubblewrap による Linux コマンド隔離を提供します。

mod home;
use home::prepare_home_aliases;

#[cfg(test)]
mod home_tests;
#[cfg(test)]
mod race_tests;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    boundary::{BoundaryMount, MountPlan},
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
}

impl BwrapSandbox {
    pub fn detect(config: SandboxConfig) -> Result<Self, SandboxError> {
        Self::detect_with_program(&automatic_program()?, config)
    }

    pub fn detect_with_program(
        program: &Path,
        config: SandboxConfig,
    ) -> Result<Self, SandboxError> {
        probe_with_fd_binds(program, None)?;
        Self::from_probed_program(program, config)
    }

    pub fn detect_owned(
        config: SandboxConfig,
        ledger: &crate::SpawnLedger,
    ) -> Result<Self, SandboxError> {
        let program = automatic_program()?;
        probe_with_fd_binds(&program, Some(ledger))?;
        Self::from_probed_program(&program, config)
    }

    fn from_probed_program(program: &Path, config: SandboxConfig) -> Result<Self, SandboxError> {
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
                // Resolved once, here: a writable source passes through no link.
                let path = owned.path().canonicalize().map_err(unavailable)?;
                (path, Some(Arc::new(owned)))
            }
        };
        Ok(Self {
            program: program.to_path_buf(),
            config,
            scratch,
            _owned_scratch: owned,
        })
    }

    /// Inspect arguments; `wrap` additionally prepares and validates HOME aliases.
    /// Every source appears as `--bind-fd`/`--ro-bind-fd` with the slot its
    /// descriptor would take; the descriptors themselves are not kept.
    pub fn build_argv(&self, spec: &CommandSpec) -> Result<Vec<String>, SandboxError> {
        let (plan, isolate) = self.plan();
        Ok(self.argv_for_mounts(spec, &plan.mounts, isolate)?.0)
    }

    /// The mount plan of one launch and whether it hides host processes, from
    /// one read of the project flag: a read-only project would otherwise stay
    /// writable through `/proc/<pid>/root` of a host process.
    fn plan(&self) -> (MountPlan, bool) {
        let boundary = &self.config.boundary;
        let project_ro = boundary.plan_project_read_only();
        let isolate = self.config.isolate_processes || project_ro;
        (
            boundary.mount_plan_with(Some(&self.scratch), isolate, project_ro),
            isolate,
        )
    }

    fn argv_for_mounts(
        &self,
        spec: &CommandSpec,
        mounts: &[BoundaryMount],
        isolate: bool,
    ) -> Result<(Vec<String>, InheritedFds), SandboxError> {
        self.argv_with_pins(spec, mounts, isolate, &mut |_| {})
    }

    /// The arguments, and the descriptors they name as 3, 4, ... in order.
    ///
    /// Every source is decided once, in a [`SourceTree`], and bound only from
    /// its descriptor: bubblewrap never gets a pathname, which it would resolve
    /// again.
    ///
    /// Links: a declaration is resolved by whoever declares it, on the host,
    /// when it is declared. From then on only a link outside every writable
    /// tree is followed, since nothing inside the sandbox can change one:
    /// - A fixed source (the real path the plan found), every writable source
    ///   and every cache source pass through no link at all. A cache lives
    ///   below a tool home that was resolved when it was declared, usually in
    ///   the writable HOME, so a link at or below it may be the command's.
    /// - Any other read-only source may follow a link (`/bin` is `usr/bin` on
    ///   many systems), once, unless the link lies at or below the source of a
    ///   writable mount of this plan.
    ///
    /// A source that cannot be pinned, including one behind a refused link,
    /// fails the wrap, except where leaving it out only withholds access:
    /// - An automatic cache source that is absent, behind a refused link, or
    ///   below a tool home that no longer has the identity this process kept
    ///   for it, is left out, with every mount of its family, unless that mount
    ///   is itself a restriction. A restriction under it is not exempt: it is
    ///   pinned on its own and fails the wrap when it cannot be.
    /// - An absent optional source that is not a restriction is left out.
    ///
    /// A restriction is a read-only mount inside a writable one bound before it,
    /// other than the scratch, which the command may write anyway. A writable
    /// mount that was left out makes nothing writable, so nothing under it is a
    /// restriction because of it. Leaving a restriction out would leave its
    /// destination writable, so it is never left out. `opened` sees each path of the tree right after it is opened.
    fn argv_with_pins(
        &self,
        spec: &CommandSpec,
        mounts: &[BoundaryMount],
        isolate: bool,
        opened: &mut dyn FnMut(&Path),
    ) -> Result<(Vec<String>, InheritedFds), SandboxError> {
        use crate::boundary::PathAccess;
        let mut args = vec!["--die-with-parent".to_owned()];
        let mut fds = Vec::new();
        let writable: Vec<_> = mounts
            .iter()
            .filter(|mount| mount.access == PathAccess::ReadWrite)
            .map(|mount| mount.host.clone())
            .collect();
        let mut tree = SourceTree::new(opened);
        if isolate {
            args.push("--unshare-pid".to_owned());
        }
        let boundary = &self.config.boundary;
        let mut emitted = Vec::<&BoundaryMount>::new();
        for mount in mounts {
            // An excluded region (the macOS Homebrew `var/`; Linux builds none)
            // is covered by an empty tmpfs, so nothing of the host shows there
            // and a later mount still binds on top of it.
            if mount.excluded {
                args.extend([
                    "--tmpfs".to_owned(),
                    mount.sandbox.to_string_lossy().into_owned(),
                ]);
                continue;
            }
            let restricts = mount.access == PathAccess::ReadOnly
                && emitted.iter().any(|earlier| {
                    earlier.access == PathAccess::ReadWrite
                        && earlier.host != self.scratch
                        && mount.sandbox.starts_with(&earlier.sandbox)
                });
            let links = (!mount.fixed_root && !mount.cache && mount.access == PathAccess::ReadOnly)
                .then_some(writable.as_slice());
            let anchored =
                mount
                    .anchor
                    .as_ref()
                    .is_none_or(|anchor| match tree.pin(&anchor.path, None) {
                        Ok(home) => file_identity(&home) == Some((anchor.device, anchor.inode)),
                        Err(error) => error.kind == std::io::ErrorKind::NotFound,
                    });
            let pinned = if anchored {
                tree.pin(&mount.host, links)
            } else {
                Err(PinError::link(format!(
                    "{} is no longer the tool home this process resolved",
                    mount
                        .anchor
                        .as_ref()
                        .map_or(&mount.host, |a| &a.path)
                        .display()
                )))
            };
            let fd = match pinned {
                Ok(fd) => fd,
                Err(PinError { kind, link, .. })
                    if !restricts
                        && ((kind == std::io::ErrorKind::NotFound
                            && (mount.cache || mount.optional))
                            || (link && mount.cache)) =>
                {
                    continue;
                }
                Err(PinError { message, .. }) => {
                    return Err(SandboxError::InvalidSpec {
                        detail: format!(
                            "cannot pin {} to bind it at {}: {message}",
                            mount.host.display(),
                            mount.sandbox.display()
                        ),
                    });
                }
            };
            let slot = 3 + fds.len();
            fds.push(fd);
            args.extend([
                mount.fd_flag().to_owned(),
                slot.to_string(),
                mount.sandbox.to_string_lossy().into_owned(),
            ]);
            emitted.push(mount);
        }
        #[cfg(target_os = "linux")]
        if fds.len() > process_guard::wire::FD_LIMIT {
            return Err(SandboxError::InvalidSpec {
                detail: format!(
                    "the sandbox binds {} sources, but a launch passes at most {} descriptors",
                    fds.len(),
                    process_guard::wire::FD_LIMIT
                ),
            });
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

/// Why a path could not be pinned. Kept as the kind and text of the first
/// failure, so every later use of that path reports the same decision.
#[derive(Debug, Clone)]
struct PinError {
    kind: std::io::ErrorKind,
    message: String,
    /// The path passes through a link it may not follow.
    link: bool,
}

impl PinError {
    fn new(kind: std::io::ErrorKind, message: &str) -> Self {
        Self {
            kind,
            message: message.to_owned(),
            link: false,
        }
    }

    fn link(message: String) -> Self {
        Self {
            link: true,
            ..Self::new(std::io::ErrorKind::Other, &message)
        }
    }
}

impl From<rustix::io::Errno> for PinError {
    fn from(error: rustix::io::Errno) -> Self {
        let error = std::io::Error::from(error);
        Self {
            kind: error.kind(),
            message: error.to_string(),
            link: false,
        }
    }
}

/// What a path of the tree turned out to be when it was first opened.
#[derive(Clone)]
enum Node {
    Fd(Arc<std::os::fd::OwnedFd>),
    /// A link, kept as its target, which is never read again.
    Link(PathBuf),
}

/// The paths one wrap binds, each opened once: from `/`, one component at a
/// time, through the descriptor of the component before it, never through a
/// link. A path is looked up by name only on its first use; every later use,
/// as a source or as the way to a deeper path, takes that first result. So the
/// wrap binds one tree whatever is renamed, removed or restored while it is
/// built, and a child is always the child of the very parent bound beside it.
struct SourceTree<'a> {
    paths: std::collections::HashMap<PathBuf, Result<Node, PinError>>,
    opened: &'a mut dyn FnMut(&Path),
}

impl<'a> SourceTree<'a> {
    fn new(opened: &'a mut dyn FnMut(&Path)) -> Self {
        Self {
            paths: std::collections::HashMap::new(),
            opened,
        }
    }

    /// The descriptor of the absolute `path`, or why it has none. With
    /// `follow_outside`, a link on the way that is not at or below one of those
    /// roots is followed to its target once it is in the tree; any other link
    /// fails the path.
    fn pin(
        &mut self,
        path: &Path,
        follow_outside: Option<&[PathBuf]>,
    ) -> Result<Arc<std::os::fd::OwnedFd>, PinError> {
        let follow = follow_outside.is_some();
        use std::path::Component;
        let plain = || {
            PinError::new(
                std::io::ErrorKind::InvalidInput,
                "bind source is not a plain absolute path",
            )
        };
        let mut pending: Vec<_> = path
            .components()
            .rev()
            .map(|c| c.as_os_str().to_owned())
            .collect();
        if pending.pop().as_deref() != Some(std::ffi::OsStr::new("/")) {
            return Err(plain());
        }
        let mut current = PathBuf::from("/");
        let mut node = self.node(&current, None)?;
        let mut links = 0;
        while let Some(name) = pending.pop() {
            match Path::new(&name).components().next() {
                Some(Component::Normal(_)) => {
                    let Node::Fd(parent) = node.clone() else {
                        unreachable!("a link is replaced by its target before it is entered");
                    };
                    current.push(&name);
                    node = self.node(&current, Some((&parent, &name)))?;
                }
                // Only a link's target goes up; the way back is already in the tree.
                Some(Component::ParentDir) if follow => {
                    current.pop();
                    node = self.node(&current, None)?;
                    continue;
                }
                Some(Component::CurDir) if follow => continue,
                _ => return Err(plain()),
            }
            if let Node::Link(target) = &node {
                links += 1;
                let inside = follow_outside
                    .unwrap_or_default()
                    .iter()
                    .find(|root| current.starts_with(root));
                if let Some(root) = inside {
                    return Err(PinError::link(format!(
                        "{} is a link inside the writable {}, which is never followed",
                        current.display(),
                        root.display()
                    )));
                }
                if !follow || links > 40 {
                    return Err(PinError::link(format!(
                        "{} is a link, which this source may not pass",
                        current.display()
                    )));
                }
                current.pop();
                if target.is_absolute() {
                    current = PathBuf::from("/");
                }
                pending.extend(
                    target
                        .components()
                        .filter(|c| !matches!(c, Component::RootDir))
                        .rev()
                        .map(|c| c.as_os_str().to_owned()),
                );
                node = self.node(&current, None)?;
            }
        }
        match node {
            Node::Fd(fd) => Ok(fd),
            Node::Link(_) => unreachable!("a final link was followed or refused"),
        }
    }

    /// The node of `path`, opened as `name` in `parent` on its first use. A path
    /// reached again without a parent (`/`, or the place a link left) is
    /// already in the tree, except `/` on the first call.
    fn node(
        &mut self,
        path: &Path,
        child: Option<(&std::os::fd::OwnedFd, &std::ffi::OsStr)>,
    ) -> Result<Node, PinError> {
        if let Some(known) = self.paths.get(path) {
            return known.clone();
        }
        let node = match child {
            Some((parent, name)) => open_child(parent, name),
            None if path == Path::new("/") => open_root()
                .map(|root| Node::Fd(Arc::new(root)))
                .map_err(|error| PinError::new(error.kind(), &error.to_string())),
            None => Err(PinError::new(
                std::io::ErrorKind::Other,
                "a parent left the tree while it was built",
            )),
        };
        self.paths.insert(path.to_owned(), node.clone());
        (self.opened)(path);
        node
    }
}

/// The device and inode `fd` names.
#[allow(clippy::unnecessary_cast)] // `st_dev` is not `u64` on every platform.
fn file_identity(fd: &std::os::fd::OwnedFd) -> Option<(u64, u64)> {
    let stat = rustix::fs::fstat(fd).ok()?;
    Some((stat.st_dev as u64, stat.st_ino as u64))
}

/// How the tree opens each component: without following a link, and on Linux
/// without any access to the file itself (`O_PATH`), which binding does not need.
fn pin_flags() -> rustix::fs::OFlags {
    use rustix::fs::OFlags;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    return OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    return OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
}

fn open_root() -> std::io::Result<std::os::fd::OwnedFd> {
    Ok(rustix::fs::open(
        "/",
        pin_flags(),
        rustix::fs::Mode::empty(),
    )?)
}

/// Opens `name` in the directory `parent`, and decides from that one open
/// what it is. A parent that is not a directory fails the open itself.
fn open_child(parent: &std::os::fd::OwnedFd, name: &std::ffi::OsStr) -> Result<Node, PinError> {
    match rustix::fs::openat(parent, name, pin_flags(), rustix::fs::Mode::empty()) {
        Ok(child) => classify(child),
        // Other systems refuse to open a link and run no bubblewrap; only their
        // tests read the link by name.
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        Err(rustix::io::Errno::LOOP) => {
            link_target(rustix::fs::readlinkat(parent, name, Vec::new())?)
        }
        Err(error) => Err(error.into()),
    }
}

/// What the opened `child` is. Linux opens a link itself (`O_PATH|O_NOFOLLOW`),
/// and its target is read through that descriptor (`readlinkat(fd, "")`), so a
/// link swapped in under the same name afterwards is never read.
fn classify(child: std::os::fd::OwnedFd) -> Result<Node, PinError> {
    if rustix::fs::FileType::from_raw_mode(rustix::fs::fstat(&child)?.st_mode)
        == rustix::fs::FileType::Symlink
    {
        return link_target(rustix::fs::readlinkat(&child, "", Vec::new())?);
    }
    Ok(Node::Fd(Arc::new(child)))
}

fn link_target(target: std::ffi::CString) -> Result<Node, PinError> {
    use std::os::unix::ffi::OsStringExt;
    Ok(Node::Link(PathBuf::from(std::ffi::OsString::from_vec(
        target.into_bytes(),
    ))))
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
        let (plan, isolate) = self.plan();
        prepare_home_aliases(&plan, &self.scratch)?;
        let (args, fds) = self.argv_for_mounts(&spec, &plan.mounts, isolate)?;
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
        if isolate {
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
        } else if isolate {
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

/// Probes `program` with a descriptor bind (`--ro-bind-fd`): every mount of a
/// wrap is bound from a descriptor, so a bubblewrap that cannot do that is
/// unavailable. Only Linux passes descriptors to a launch, so elsewhere the
/// plain probe runs.
fn probe_with_fd_binds(
    program: &Path,
    ledger: Option<&crate::SpawnLedger>,
) -> Result<(), SandboxError> {
    if !cfg!(target_os = "linux") {
        return probe_owned(program, ledger);
    }
    probe_fd_binds(program, ledger).map_err(|error| SandboxError::Unavailable {
        detail: format!(
            "{} cannot bind a descriptor (--bind-fd/--ro-bind-fd), which every sandboxed \
             command needs; use a newer bubblewrap, such as the one the flake pins ({error})",
            program.display()
        ),
    })
}

/// The plain probe's features plus `/` bound from a descriptor opened like a pinned source.
fn probe_fd_binds(program: &Path, ledger: Option<&crate::SpawnLedger>) -> Result<(), String> {
    let root = open_root().map_err(|error| error.to_string())?;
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
            scratch: owned.path().canonicalize().unwrap(),
            _owned_scratch: Some(owned),
        }
    }

    /// A temporary directory by its real path, which is how a descriptor names it.
    pub(super) fn real_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        (dir, path)
    }

    /// `relative` below `root`, created as a directory.
    pub(super) fn made(root: &Path, relative: &str) -> PathBuf {
        let path = root.join(relative);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    pub(super) fn text(path: &Path) -> String {
        path.to_string_lossy().into_owned()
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

    /// Every mount of `args` as (flag, source, destination): the flag without
    /// its `-fd`, and the path its descriptor names now.
    pub(super) fn mounts(args: &[String], fds: &InheritedFds) -> Vec<[String; 3]> {
        let mut found = Vec::new();
        let mut index = 0;
        while index + 2 < args.len() {
            let window = &args[index..index + 3];
            let Some(flag) = window[0].strip_suffix("-fd") else {
                index += 1;
                continue;
            };
            let slot: usize = window[1].parse().unwrap();
            found.push([
                flag.to_owned(),
                text(&fd_path(&fds.0[slot - 3])),
                window[2].clone(),
            ]);
            index += 3;
        }
        found
    }

    /// The mounts `sandbox` would pass for `spec`, with pinned sources resolved.
    pub(super) fn planned_mounts(sandbox: &BwrapSandbox, spec: &CommandSpec) -> Vec<[String; 3]> {
        let (plan, isolate) = sandbox.plan();
        let (args, fds) = sandbox
            .argv_for_mounts(spec, &plan.mounts, isolate)
            .unwrap();
        mounts(&args, &fds)
    }

    fn has(mounts: &[[String; 3]], flag: &str, source: &Path, destination: &Path) -> bool {
        mounts
            .iter()
            .any(|m| m[0] == flag && m[1] == text(source) && m[2] == text(destination))
    }

    pub(super) fn spec(cwd: Option<PathBuf>) -> CommandSpec {
        CommandSpec {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), "true".to_owned()],
            cwd,
            extra_env: Vec::new(),
        }
    }

    // Given: 既定構成 / When: 引数を構築 / Then: 読取 bind・作業領域・一時 HOME・ネットワーク拒否が含まれ、
    // どの mount も記述子から bind される
    #[test]
    fn default_argv_contains_isolation() {
        let (_dir, workspace) = real_dir();
        let sandbox = sandbox(SandboxConfig::new(workspace.clone()));
        let scratch = sandbox.scratch.canonicalize().unwrap();
        let argv = sandbox.build_argv(&spec(None)).unwrap();
        let mounted = planned_mounts(&sandbox, &spec(None));
        assert!(has(&mounted, "--bind", &workspace, &workspace));
        assert!(has(&mounted, "--bind", &scratch, Path::new("/tmp")));
        assert!(
            mounted.iter().any(|m| m[0] == "--bind"
                && m[1] == text(&scratch)
                && m[2] == text(&sandbox.scratch))
        );
        assert!(
            !argv
                .windows(2)
                .any(|pair| pair[0] == "--tmpfs" && pair[1] == "/tmp")
        );
        assert!(!argv.iter().any(|arg| matches!(
            arg.as_str(),
            "--bind" | "--ro-bind" | "--bind-try" | "--ro-bind-try"
        )));
        assert!(argv.contains(&"--unshare-net".to_owned()));
        for path in platform_system_regions() {
            let Ok(real) = path.canonicalize() else {
                continue;
            };
            assert!(
                has(&mounted, "--ro-bind", &real, &path),
                "{}",
                path.display()
            );
        }
    }

    // Given: a project flag / When: a command is wrapped with it off and on
    // Then: off changes nothing; on mounts the project read-only and hides host processes, both
    // decided by one read of the flag
    #[test]
    fn a_read_only_project_hides_host_processes() {
        let (_dir, root) = real_dir();
        let workspace = made(&root, "workspace");
        let mut config = SandboxConfig::new(workspace.clone());
        let plain = sandbox(config.clone());
        let flag = crate::boundary::LiveFlag::new(false);
        config.boundary = config.boundary.with_read_only_project(flag.clone());
        let flagged = BwrapSandbox {
            config,
            ..plain.clone()
        };
        let path = |wrapped: &WrappedCommand| {
            wrapped
                .env
                .iter()
                .find(|(key, _)| key == "PATH")
                .map(|(_, value)| value.clone())
        };
        assert_eq!(
            flagged.build_argv(&spec(None)).unwrap(),
            plain.build_argv(&spec(None)).unwrap()
        );
        assert_eq!(
            path(&flagged.wrap(spec(None)).unwrap()),
            path(&plain.wrap(spec(None)).unwrap())
        );
        assert!(has(
            &planned_mounts(&flagged, &spec(None)),
            "--bind",
            &workspace,
            &workspace
        ));

        flag.set(true);
        let wrapped = flagged.wrap(spec(None)).unwrap();
        assert!(wrapped.args.iter().any(|arg| arg == "--unshare-pid"));
        assert!(path(&wrapped).unwrap().contains(":/usr/bin:/bin"));
        assert!(has(
            &mounts(&wrapped.args, &wrapped.fds),
            "--ro-bind",
            &workspace,
            &workspace
        ));

        let (plan, isolate) = flagged.plan();
        flag.set(false);
        let (args, fds) = flagged
            .argv_for_mounts(&spec(None), &plan.mounts, isolate)
            .unwrap();
        assert!(args.iter().any(|arg| arg == "--unshare-pid"));
        assert!(has(
            &mounts(&args, &fds),
            "--ro-bind",
            &workspace,
            &workspace
        ));
    }

    // Given: ネットワーク許可構成 / When: 引数を構築 / Then: ネットワーク分離を指定しない
    #[test]
    fn allow_network_omits_unshare() {
        let (_dir, workspace) = real_dir();
        let argv = sandbox(SandboxConfig::new(workspace).allow_network(true))
            .build_argv(&spec(None))
            .unwrap();
        assert!(!argv.contains(&"--unshare-net".to_owned()));
    }

    #[test]
    fn private_processes_are_opt_in_and_preserved_with_network_access() {
        let (_dir, root) = real_dir();
        let rustup = made(&root, "rustup");
        let toolchains = made(&rustup, "toolchains");
        std::fs::write(rustup.join("settings.toml"), "private settings").unwrap();
        let mut config = SandboxConfig::new(made(&root, "workspace"));
        config.boundary.rustup_home = Some(rustup.clone());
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
        assert!(!has(
            &planned_mounts(&default, &command),
            "--ro-bind",
            &toolchains,
            &toolchains
        ));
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
            let mounted = mounts(&boundary.args, &boundary.fds);
            assert!(has(&mounted, "--ro-bind", &toolchains, &toolchains));
            for forbidden in [rustup.clone(), rustup.join("settings.toml")] {
                assert!(!mounted.iter().any(|m| m[2] == text(&forbidden)));
            }
            assert!(path(&boundary).starts_with(
                "/preferred/bin:/run/current-system/sw/bin:/tmp/home/.cargo/bin:/usr/bin:/bin"
            ));
        }
    }

    #[test]
    fn network_only_variant_preserves_every_other_boundary() {
        let (_dir, root) = real_dir();
        let workspace = made(&root, "workspace");
        let sandbox = sandbox(
            SandboxConfig::new(workspace.clone())
                .ro_bind(made(&root, "readonly"))
                .rw_bind(made(&root, "writable")),
        );
        let command = spec(Some(workspace.join("sub")));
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
                .iter()
                .filter(|arg| *arg != "--unshare-net")
                .cloned()
                .collect::<Vec<_>>()
        );
        assert_eq!(
            mounts(&network.args, &network.fds),
            mounts(&original.args, &original.fds)
        );
        assert_eq!(network.program, original.program);
        assert_eq!(network.env, original.env);
    }

    // Given: 個別作業ディレクトリ / When: 引数を構築 / Then: 指定ディレクトリへ移動する
    #[test]
    fn spec_cwd_overrides_workspace() {
        let (_dir, workspace) = real_dir();
        let argv = sandbox(SandboxConfig::new(workspace.clone()))
            .build_argv(&spec(Some(workspace.join("sub"))))
            .unwrap();
        assert!(
            argv.windows(2)
                .any(|args| args[0] == "--chdir" && args[1] == text(&workspace.join("sub")))
        );
    }

    // Given: 追加の読み取り bind / When: 引数を構築 / Then: 追加パスが読み取り専用で含まれる
    #[test]
    fn extra_ro_bind_is_included() {
        let (_dir, root) = real_dir();
        let data = made(&root, "data");
        let sandbox = sandbox(SandboxConfig::new(made(&root, "workspace")).ro_bind(&data));
        assert!(has(
            &planned_mounts(&sandbox, &spec(None)),
            "--ro-bind",
            &data,
            &data
        ));
    }

    // Given: 追加の読み書き bind / When: 引数を構築 / Then: 追加パスが読み書きで含まれ、無ければ包めない
    #[test]
    fn rw_bind_appends_bind_flag() {
        let (_dir, root) = real_dir();
        let objects = made(&root, "repo/.git/objects");
        let config = SandboxConfig::new(made(&root, "workspace")).rw_bind(&objects);
        let sandbox = sandbox(config);
        assert!(has(
            &planned_mounts(&sandbox, &spec(None)),
            "--bind",
            &objects,
            &objects
        ));
        std::fs::remove_dir(&objects).unwrap();
        assert!(matches!(
            sandbox.build_argv(&spec(None)),
            Err(SandboxError::InvalidSpec { .. })
        ));
    }

    // Given: 読取親 bind と読み書き子 bind / When: 引数を構築 / Then: 子 bind が親 bind を後から上書きする
    #[test]
    fn rw_binds_ordered_after_ro_binds() {
        let (_dir, root) = real_dir();
        let git = made(&root, "repo/.git");
        let objects = made(&root, "repo/.git/objects");
        let mounted = planned_mounts(
            &sandbox(
                SandboxConfig::new(made(&root, "workspace"))
                    .ro_bind(&git)
                    .rw_bind(&objects),
            ),
            &spec(None),
        );
        let position = |flag: &str, path: &Path| {
            mounted
                .iter()
                .position(|m| m[0] == flag && m[1] == text(path) && m[2] == text(path))
                .unwrap()
        };
        assert!(position("--ro-bind", &git) < position("--bind", &objects));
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
        let (_dir, root) = real_dir();
        let script = root.join("fake-bwrap");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").expect("疑似 bwrap を作成できるはずです");
        // fs::write はハンドルを閉じてから返るため、後続の実行で ETXTBSY にならない。
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("疑似 bwrap に実行権限を設定できるはずです");
        let sandbox = BwrapSandbox::detect_with_program(
            &script,
            SandboxConfig::new(made(&root, "workspace")),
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
    // Then: every region that exists is mounted, from its real path, and every mount is a region
    #[test]
    fn bwrap_mounts_exactly_the_boundary_regions() {
        let (_dir, root) = real_dir();
        let cache = made(&root, "cargo");
        made(&cache, "registry/src");
        made(&cache, "bin");
        let scratch = made(&root, "scratch");
        let mut boundary = SandboxBoundary::new(made(&root, "workspace"))
            .cargo_cache(&cache)
            .read_only(made(&root, "readonly"))
            .read_write(made(&root, "writable"))
            .with_scratch(&scratch);
        boundary.rustup_home = None;
        let config = SandboxConfig::from_boundary(boundary);
        let regions: Vec<_> = config
            .boundary()
            .regions()
            .into_iter()
            .filter_map(|region| Some((region.path.canonicalize().ok()?, region.access?)))
            .collect();
        let sandbox = BwrapSandbox {
            program: PathBuf::from("bwrap"),
            scratch: scratch.clone(),
            _owned_scratch: None,
            config,
        };
        let mounts = planned_mounts(&sandbox, &spec(None));
        for (path, access) in &regions {
            let mounted = mounts.iter().any(|[flag, source, _]| {
                *source == text(path)
                    && match access {
                        crate::PathAccess::ReadWrite => flag == "--bind",
                        crate::PathAccess::ReadOnly => flag == "--ro-bind",
                    }
            });
            assert!(mounted, "{} is not mounted: {mounts:?}", path.display());
        }
        for [_, source, _] in &mounts {
            assert!(
                regions.iter().any(|(path, _)| text(path) == *source),
                "{source} is mounted but not in the boundary"
            );
        }
    }

    // Given: a read-only region whose parent also contains the project root /
    // When: building bwrap argv / Then: the shared parent is not mounted, so the
    // shell sees only the boundary regions that file tools also check
    #[test]
    fn read_only_sibling_does_not_mount_the_shared_parent() {
        let (_dir, root) = real_dir();
        let repos = made(&root, "repos");
        let other = made(&repos, "other");
        let config = SandboxConfig::new(made(&repos, "project")).ro_bind(&other);
        let regions = config.boundary().regions();
        let mounted = planned_mounts(&sandbox(config), &spec(None));

        assert!(
            !mounted.iter().any(|m| m[1] == text(&repos)),
            "parent of a read-only region was mounted: {mounted:?}"
        );
        assert!(has(&mounted, "--ro-bind", &other, &other));
        for [_, source, _] in mounted.iter().filter(|m| m[0] == "--ro-bind") {
            assert!(
                regions
                    .iter()
                    .any(|region| region.path.canonicalize().ok() == Some(PathBuf::from(source))),
                "{source} is mounted but not in the boundary"
            );
        }
    }

    // Given: a configured scratch directory / When: wrapping / Then: it is bound at its host
    // path and at /tmp, TMPDIR names the host path, and HOME and caches stay under /tmp/home
    #[test]
    fn configured_scratch_is_shared_by_host_path_and_tmp() {
        let (_dir, root) = real_dir();
        let path = root.join("scratch/thread");
        let cache = made(&root, "cargo");
        made(&cache, "registry/src");
        let mut config = SandboxConfig::new(made(&root, "workspace"))
            .cargo_cache(&cache)
            .scratch_dir(&path);
        config.boundary.rustup_home = None;
        let sandbox = BwrapSandbox {
            program: PathBuf::from("bwrap"),
            scratch: path.clone(),
            _owned_scratch: None,
            config,
        };
        let wrapped = sandbox.wrap(spec(None)).unwrap();
        assert_eq!(
            path.join("home/.cargo").is_dir(),
            !cfg!(target_os = "macos")
        );
        let host = text(&path);
        let mounted = mounts(&wrapped.args, &wrapped.fds);
        let position = |flag: &str, source: &str, destination: &str| {
            mounted
                .iter()
                .position(|m| m[0] == flag && m[1] == source && m[2] == destination)
                .unwrap()
        };
        let tmp = position("--bind", &host, "/tmp");
        let same = position("--bind", &host, &host);
        let cache_mount = position(
            "--ro-bind",
            &text(&cache.join("registry/src")),
            "/tmp/home/.cargo/registry/src",
        );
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
        let (_dir, workspace) = real_dir();
        let wrapped = sandbox(SandboxConfig::new(workspace))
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
        let (_dir, workspace) = real_dir();
        let mut command = spec(None);
        command.extra_env = vec![("EVORCH_OUTPUT_DIR".into(), "/workspace/out".into())];
        let wrapped = sandbox(SandboxConfig::new(workspace))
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
        let (_dir, workspace) = real_dir();
        let mut command = spec(None);
        command.extra_env = ["HOME", "TMPDIR", "CARGO_HOME", "RUSTUP_HOME"]
            .into_iter()
            .map(|key| (key.to_owned(), "/host".to_owned()))
            .chain([("CARGO_NET_OFFLINE".to_owned(), "true".to_owned())])
            .collect();
        let sandbox = sandbox(SandboxConfig::new(workspace));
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
        let (_dir, root) = real_dir();
        let workspace = made(&root, "workspace");
        let (first, second) = (made(&root, "first"), made(&root, "second"));
        let allowed = LivePaths::new(vec![first.clone()]);
        let read_only = sandbox(SandboxConfig::from_boundary(
            SandboxBoundary::new(workspace.clone())
                .with_allowed(allowed.clone(), PathAccess::ReadOnly),
        ));
        let writable = sandbox(SandboxConfig::from_boundary(
            SandboxBoundary::new(workspace).with_allowed(allowed.clone(), PathAccess::ReadWrite),
        ));
        let mounted = |sandbox: &BwrapSandbox, flag: &str, path: &Path| {
            has(&planned_mounts(sandbox, &spec(None)), flag, path, path)
        };
        assert!(mounted(&read_only, "--ro-bind", &first));
        assert!(mounted(&writable, "--bind", &first));

        allowed.set(vec![second.clone()]);

        for (sandbox, flag) in [(&read_only, "--ro-bind"), (&writable, "--bind")] {
            assert!(mounted(sandbox, flag, &second));
            assert!(
                !planned_mounts(sandbox, &spec(None))
                    .iter()
                    .any(|m| m[1] == text(&first))
            );
        }
        let networked = read_only
            .with_network_access()
            .unwrap()
            .wrap(spec(None))
            .unwrap();
        assert!(has(
            &mounts(&networked.args, &networked.fds),
            "--ro-bind",
            &second,
            &second
        ));
    }

    // Given: a boundary with every region kind, including an allowed parent directory
    // When: building bwrap argv
    // Then: host-path mounts follow `regions()` order, the `/tmp` alias precedes allowed
    // directories, and the scratch, output, caches and project root come after them
    #[test]
    fn argv_mounts_host_paths_in_region_order() {
        let (_dir, root) = real_dir();
        let cache = made(&root, "cargo");
        made(&cache, "registry/src");
        let scratch = made(&root, "scratch");
        let var = made(&root, "var");
        let notes = made(&root, "tmp/notes");
        let out = made(&root, "var/tmp/out");
        let writable = made(&root, "opt/writable");
        let project = made(&root, "var/project");
        let mut boundary = SandboxBoundary::new(project.clone())
            .with_allowed(
                LivePaths::new(vec![var.clone(), notes.clone()]),
                PathAccess::ReadOnly,
            )
            .cargo_cache(&cache)
            .read_only(&out)
            .read_write(&writable)
            .with_scratch(&scratch);
        boundary.rustup_home = None;
        let regions = boundary
            .regions()
            .into_iter()
            .filter(|region| region.access.is_some())
            .filter_map(|region| region.path.canonicalize().ok())
            .map(|path| text(&path))
            .collect::<Vec<_>>();
        let sandbox = BwrapSandbox {
            program: PathBuf::from("bwrap"),
            scratch: scratch.clone(),
            _owned_scratch: None,
            config: SandboxConfig::from_boundary(boundary),
        };
        let mounts = planned_mounts(&sandbox, &spec(None));
        let host_paths = mounts
            .iter()
            .filter(|args| args[2] != "/tmp")
            .map(|args| args[1].clone())
            .collect::<Vec<_>>();
        assert_eq!(host_paths, regions);
        let position = |destination: &Path| {
            mounts
                .iter()
                .position(|args| args[2] == text(destination))
                .unwrap_or_else(|| panic!("{} is not mounted: {mounts:?}", destination.display()))
        };
        assert!(position(Path::new("/tmp")) < position(&notes));
        for later in [&scratch, &out, &writable, &project] {
            assert!(position(&var) < position(later), "{}", later.display());
        }
    }

    /// The device and inode `fd` names.
    pub(super) fn identity(fd: &std::os::fd::OwnedFd) -> (u64, u64) {
        let stat = rustix::fs::fstat(fd).unwrap();
        (stat.st_dev as u64, stat.st_ino as u64)
    }

    /// The device and inode of `path` now.
    pub(super) fn identity_of(path: &Path) -> (u64, u64) {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(path).unwrap();
        (metadata.dev(), metadata.ino())
    }

    /// The descriptor bound at `destination` by `flag` (without `-fd`).
    pub(super) fn bound<'a>(
        args: &[String],
        fds: &'a InheritedFds,
        flag: &str,
        destination: &Path,
    ) -> &'a std::os::fd::OwnedFd {
        let flag = format!("{flag}-fd");
        let at = args
            .windows(3)
            .position(|a| a[0] == flag && a[2] == text(destination))
            .unwrap_or_else(|| panic!("no {flag} at {}: {args:?}", destination.display()));
        &fds.0[args[at + 1].parse::<usize>().unwrap() - 3]
    }

    pub(super) fn fixed(host: &Path, destination: &Path, access: PathAccess) -> BoundaryMount {
        BoundaryMount {
            host: host.into(),
            sandbox: destination.into(),
            access,
            optional: true,
            host_region: false,
            home_alias: false,
            cache: false,
            identity: None,
            anchor: None,
            fixed_root: true,
            excluded: false,
        }
    }

    pub(super) fn declared(host: &Path, destination: &Path, access: PathAccess) -> BoundaryMount {
        BoundaryMount {
            fixed_root: false,
            ..fixed(host, destination, access)
        }
    }

    pub(super) fn cache(host: &Path, destination: &Path, access: PathAccess) -> BoundaryMount {
        BoundaryMount {
            cache: true,
            ..fixed(host, destination, access)
        }
    }

    /// `mount` anchored to a tool home whose kept identity no longer matches.
    fn moved_home(mount: BoundaryMount) -> BoundaryMount {
        BoundaryMount {
            anchor: Some(crate::boundary::ToolHomeAnchor {
                path: mount.host.clone(),
                device: 0,
                inode: 0,
            }),
            ..mount
        }
    }

    pub(super) fn scratch_mount(sandbox: &BwrapSandbox) -> BoundaryMount {
        declared(&sandbox.scratch, Path::new("/tmp"), PathAccess::ReadWrite)
    }

    // Given: a Cargo cache inside a writable allowed HOME subtree, so the plan classifies its
    // source writable / When: the source is swapped for a link to a directory outside, after the
    // descriptors were opened, and then the same plan is wrapped again / Then: the bind is made
    // from a descriptor of the original source, and the later wrap leaves the replaced cache out
    // instead of following the link.
    #[test]
    fn a_writable_cache_source_is_pinned_and_a_swap_cannot_redirect_it() {
        let (_dir, root) = real_dir();
        let home = root.join("home");
        let shared = home.join("shared");
        let outside = made(&root, "outside");
        let cargo = shared.join("cargo");
        let source = made(&cargo, "registry/src");
        let mut boundary = SandboxBoundary::new(made(&root, "project"))
            .cargo_cache(&cargo)
            .with_allowed(LivePaths::new(vec![shared.clone()]), PathAccess::ReadWrite);
        boundary.host_home = Some(home.clone());
        boundary.rustup_home = None;
        let sandbox = sandbox(SandboxConfig::from_boundary(boundary));
        let plan = sandbox
            .config
            .boundary
            .mount_plan(Some(&sandbox.scratch), false);
        let destination = Path::new("/tmp/home/.cargo/registry/src");

        let (args, fds) = sandbox
            .argv_for_mounts(&spec(None), &plan.mounts, false)
            .unwrap();
        let pinned = bound(&args, &fds, "--bind", destination);
        assert!(!args.iter().any(|arg| Path::new(arg) == source));

        let moved = root.join("moved");
        std::fs::rename(&source, &moved).unwrap();
        std::os::unix::fs::symlink(&outside, &source).unwrap();

        assert_eq!(identity(pinned), identity_of(&moved));
        let (args, fds) = sandbox
            .argv_for_mounts(&spec(None), &plan.mounts, false)
            .unwrap();
        let mounted = mounts(&args, &fds);
        assert!(
            !mounted.iter().any(|m| m[2] == text(destination)),
            "{mounted:?}"
        );
        assert!(
            !mounted
                .iter()
                .any(|m| Path::new(&m[1]).starts_with(&outside))
        );
    }

    // Given: a source mounted writable and then read-only at the same destination over the
    // writable scratch / When: the source is renamed and replaced by a link right after it is
    // first opened / Then: it was opened once, and both mounts bind that original directory, each
    // from a slot of its own; nothing follows the link.
    #[test]
    fn a_source_is_pinned_once_so_a_swap_between_its_mounts_redirects_neither() {
        let (_dir, root) = real_dir();
        let source = made(&root, "cargo/registry/src");
        let outside = made(&root, "outside");
        let moved = root.join("moved");
        let destination = Path::new("/tmp/home/.cargo/registry/src");
        let sandbox = sandbox(SandboxConfig::new(made(&root, "project")));
        let mounts = [
            scratch_mount(&sandbox),
            fixed(&source, destination, PathAccess::ReadWrite),
            fixed(&source, destination, PathAccess::ReadOnly),
        ];
        let mut opened = 0;
        let (args, fds) = sandbox
            .argv_with_pins(&spec(None), &mounts, false, &mut |path| {
                if path == source {
                    opened += 1;
                    std::fs::rename(&source, &moved).unwrap();
                    std::os::unix::fs::symlink(&outside, &source).unwrap();
                }
            })
            .unwrap();

        assert_eq!(opened, 1);
        let binds: Vec<_> = args
            .windows(3)
            .filter(|a| a[2] == text(destination))
            .collect();
        assert_eq!(
            binds.iter().map(|a| a[0].as_str()).collect::<Vec<_>>(),
            ["--bind-fd", "--ro-bind-fd"]
        );
        assert_ne!(binds[0][1], binds[1][1]);
        for bind in binds {
            let fd = &fds.0[bind[1].parse::<usize>().unwrap() - 3];
            assert_eq!(identity(fd), identity_of(&moved));
        }
    }

    // Given: sources that cannot be pinned / When: wrapping each plan / Then: a restriction (a
    // read-only mount inside a writable one bound before it, other than the scratch) fails the
    // wrap, whether it is absent, behind a link or a cache below a moved tool home, and so does any
    // source that is not absent but cannot be pinned; only caches and optional grants that are not
    // restrictions are left out, and nothing under a writable mount that was left out restricts.
    #[test]
    fn only_absent_caches_and_absent_grants_are_left_out() {
        let (_dir, root) = real_dir();
        let open = made(&root, "open");
        let gone = root.join("gone");
        let linked = root.join("linked");
        std::os::unix::fs::symlink(&open, &linked).unwrap();
        let sandbox = sandbox(SandboxConfig::new(made(&root, "project")));
        let (w, inside) = (Path::new("/w"), Path::new("/w/locked"));
        let wrap = |mounts: &[BoundaryMount]| {
            sandbox.argv_with_pins(&spec(None), mounts, false, &mut |_| {})
        };
        let refused = |mounts: &[BoundaryMount], what: &Path| {
            let error = wrap(mounts).unwrap_err();
            assert!(matches!(error, SandboxError::InvalidSpec { .. }), "{error}");
            assert!(
                error.to_string().contains(&*what.to_string_lossy()),
                "{error}"
            );
        };
        let writable = fixed(&open, w, PathAccess::ReadWrite);

        for restriction in [
            declared(&gone, inside, PathAccess::ReadOnly),
            fixed(&linked, inside, PathAccess::ReadOnly),
        ] {
            refused(&[writable.clone(), restriction], inside);
        }
        for cache in [
            cache(&linked, inside, PathAccess::ReadOnly),
            cache(&gone, inside, PathAccess::ReadOnly),
            moved_home(cache(&open, inside, PathAccess::ReadOnly)),
        ] {
            refused(&[writable.clone(), cache], inside);
        }
        refused(
            &[BoundaryMount {
                optional: false,
                ..declared(&gone, Path::new("/required"), PathAccess::ReadWrite)
            }],
            Path::new("/required"),
        );

        let (args, fds) = wrap(&[
            scratch_mount(&sandbox),
            declared(&gone, Path::new("/tmp/home/data"), PathAccess::ReadOnly),
            declared(&gone, Path::new("/grant"), PathAccess::ReadWrite),
            declared(&gone, Path::new("/grant/locked"), PathAccess::ReadOnly),
            cache(&gone, Path::new("/c"), PathAccess::ReadWrite),
            cache(&gone, Path::new("/c/ro"), PathAccess::ReadOnly),
            moved_home(cache(&open, Path::new("/moved"), PathAccess::ReadOnly)),
            writable.clone(),
        ])
        .unwrap();
        let destinations: Vec<_> = mounts(&args, &fds)
            .into_iter()
            .map(|m| m[2].clone())
            .collect();
        assert_eq!(destinations, ["/tmp", "/w"]);
    }

    // Given: a writable source pinned at a destination and a read-only child declared by path
    // inside it / When: the source is renamed away and replaced by an empty directory right after
    // it is pinned / Then: the child is still bound read-only, from the original source's child,
    // so it does not turn writable through the pinned parent.
    #[test]
    fn a_child_inside_a_pinned_source_is_opened_through_that_source() {
        let (_dir, root) = real_dir();
        let source = made(&root, "cargo/registry/src");
        let locked = made(&source, "locked");
        let moved = root.join("moved");
        let destination = Path::new("/tmp/home/.cargo/registry/src");
        let sandbox = sandbox(SandboxConfig::new(made(&root, "project")));
        let mounts = [
            scratch_mount(&sandbox),
            fixed(&source, destination, PathAccess::ReadWrite),
            declared(&locked, &destination.join("locked"), PathAccess::ReadOnly),
        ];
        let (args, fds) = sandbox
            .argv_with_pins(&spec(None), &mounts, false, &mut |path| {
                if path == source {
                    std::fs::rename(&source, &moved).unwrap();
                    std::fs::create_dir(&source).unwrap();
                }
            })
            .unwrap();

        let child = bound(&args, &fds, "--ro-bind", &destination.join("locked"));
        assert_eq!(identity(child), identity_of(&moved.join("locked")));
    }

    // Given: declared sources reached through links, one relative with `..` and one absolute /
    // When: wrapping them, and the same paths as fixed sources / Then: a declared source follows
    // each link once inside the tree, and a fixed source refuses the link.
    #[test]
    fn declared_sources_follow_links_in_the_tree_and_fixed_sources_refuse_them() {
        let (_dir, root) = real_dir();
        let target = made(&root, "usr/bin");
        let relative = root.join("bin");
        std::os::unix::fs::symlink("usr/../usr/bin", &relative).unwrap();
        let absolute = root.join("absolute");
        std::os::unix::fs::symlink(&target, &absolute).unwrap();
        let sandbox = sandbox(SandboxConfig::new(made(&root, "project")));
        for link in [&relative, &absolute] {
            let (args, fds) = sandbox
                .argv_with_pins(
                    &spec(None),
                    &[declared(link, Path::new("/bin"), PathAccess::ReadOnly)],
                    false,
                    &mut |_| {},
                )
                .unwrap();
            let fd = bound(&args, &fds, "--ro-bind", Path::new("/bin"));
            assert_eq!(identity(fd), identity_of(&target));
            assert!(
                sandbox
                    .argv_with_pins(
                        &spec(None),
                        &[fixed(link, Path::new("/bin"), PathAccess::ReadOnly)],
                        false,
                        &mut |_| {},
                    )
                    .is_err()
            );
        }
    }

    // Given: a Cargo home reached through a linked HOME, inside a writable allowed HOME subtree,
    // whose caches are absent / When: wrapping / Then: the absent caches are left out instead of
    // failing on the link, since their existing ancestor was resolved when the plan was made.
    #[test]
    fn absent_caches_below_a_linked_tool_home_are_left_out() {
        let (_dir, root) = real_dir();
        let home = made(&root, "home");
        let shared = made(&home, "shared");
        let linked = root.join("linked-home");
        std::os::unix::fs::symlink(&home, &linked).unwrap();
        let mut boundary = SandboxBoundary::new(made(&root, "project"))
            .cargo_cache(linked.join("shared/cargo"))
            .with_allowed(LivePaths::new(vec![shared]), PathAccess::ReadWrite);
        boundary.host_home = Some(home);
        boundary.rustup_home = None;
        let mounted = planned_mounts(
            &sandbox(SandboxConfig::from_boundary(boundary)),
            &spec(None),
        );
        assert!(
            !mounted.iter().any(|m| m[2].contains(".cargo")),
            "{mounted:?}"
        );
    }

    // Given: more mounts than one launch can pass descriptors for / When: wrapping / Then: the
    // wrap fails with that limit instead of failing in the launch.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_plan_beyond_the_descriptor_limit_fails_the_wrap() {
        let (_dir, root) = real_dir();
        let sandbox = sandbox(SandboxConfig::new(made(&root, "project")));
        let mounts: Vec<_> = (0..=process_guard::wire::FD_LIMIT)
            .map(|index| {
                fixed(
                    &root,
                    &Path::new("/many").join(index.to_string()),
                    PathAccess::ReadOnly,
                )
            })
            .collect();
        let error = sandbox
            .argv_with_pins(&spec(None), &mounts, false, &mut |_| {})
            .unwrap_err();
        assert!(error.to_string().contains("at most"), "{error}");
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
