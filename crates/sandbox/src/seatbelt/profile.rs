//! The pure compiler from a [`BoundarySnapshot`] to a Seatbelt profile (ADR 0052).
//!
//! For each host region, in mount order, the profile allows `file-read*` and then
//! allows (read-write) or denies (read-only) `file-write*` below the region's root.
//! Seatbelt applies the last rule that matches an operation, so a later region
//! wins over an earlier one it overlaps, as a later bind mount does on Linux.
//! Paths reach the profile only as `-D NAME=value` parameters named by
//! `(param "NAME")`; the SBPL source itself holds no path text.

use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::SandboxError;
use crate::boundary::{BoundarySnapshot, PathAccess};

mod agent_sdk;
pub use agent_sdk::AgentSdkBoundary;

const HEADER: &str = "(version 1)\n(deny default)\n";

/// A compiled profile: SBPL source plus the parameters it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatbeltProfile {
    source: String,
    params: Vec<(String, PathBuf)>,
}

impl SeatbeltProfile {
    /// Compiles the regions of `snapshot`.
    ///
    /// A region overridden by a later region at or above its root emits nothing,
    /// and each path gets one parameter, so equal snapshots give equal profiles.
    /// Every ancestor of a region root may have its metadata read (`getcwd`,
    /// `realpath`), but not be listed or read. A snapshot missing a required
    /// root is refused, so nothing launches without the project root or scratch.
    pub fn compile(snapshot: &BoundarySnapshot) -> Result<Self, SandboxError> {
        snapshot.require_complete()?;
        let regions = snapshot.regions();
        for region in regions {
            if !region.root.is_absolute() {
                return Err(SandboxError::InvalidSpec {
                    detail: format!(
                        "sandbox region root is not absolute: {}",
                        region.root.display()
                    ),
                });
            }
        }
        let effective: Vec<_> = regions
            .iter()
            .enumerate()
            .filter(|(index, region)| {
                !regions[index + 1..]
                    .iter()
                    .any(|later| region.root.starts_with(&later.root))
            })
            .map(|(_, region)| region)
            .collect();
        let roots: BTreeSet<&Path> = effective.iter().map(|r| r.root.as_path()).collect();
        let ancestors: BTreeSet<&Path> = effective
            .iter()
            .filter(|region| region.access.is_some())
            .flat_map(|region| region.root.ancestors().skip(1))
            .filter(|ancestor| !roots.contains(ancestor))
            .collect();

        let mut params = Params::default();
        let mut source = String::from(HEADER);
        for ancestor in ancestors {
            let name = params.name(ancestor);
            source.push_str(&format!(
                "(allow file-read-metadata (literal (param \"{name}\")))\n"
            ));
        }
        for region in effective {
            let name = params.name(&region.root);
            let (read, write) = match region.access {
                Some(PathAccess::ReadWrite) => ("allow", "allow"),
                Some(PathAccess::ReadOnly) => ("allow", "deny"),
                None => ("deny", "deny"),
            };
            source.push_str(&format!(
                "({read} file-read* (subpath (param \"{name}\")))\n\
                 ({write} file-write* (subpath (param \"{name}\")))\n"
            ));
        }
        Ok(Self {
            source,
            params: params.list,
        })
    }

    /// The profile a launch uses: the regions of [`Self::compile`] with the
    /// execution, process and device rules every launched process needs.
    pub fn compile_launch(snapshot: &BoundarySnapshot) -> Result<Self, SandboxError> {
        Self::compile_launch_protecting(snapshot, &[], false)
    }

    /// [`Self::compile_launch`], with writes denied to each of the absolute
    /// `protected` paths themselves (not to what is below them), after every
    /// region, so no region gives them back. The private HOME's links and their
    /// parents are protected this way. With `network`, the profile also has the
    /// network variant's rules.
    pub fn compile_launch_protecting(
        snapshot: &BoundarySnapshot,
        protected: &[PathBuf],
        network: bool,
    ) -> Result<Self, SandboxError> {
        let regions = Self::compile(snapshot)?;
        let mut params = Params {
            names: regions
                .params
                .iter()
                .map(|(name, path)| (path.clone(), name.clone()))
                .collect(),
            list: regions.params,
        };
        let mut body = regions.source[HEADER.len()..].to_owned();
        for path in protected {
            if !path.is_absolute() {
                return Err(SandboxError::InvalidSpec {
                    detail: format!(
                        "a protected sandbox path is not absolute: {}",
                        path.display()
                    ),
                });
            }
            let name = params.name(path);
            body.push_str(&format!(
                "(deny file-write* (literal (param \"{name}\")))\n"
            ));
        }
        Ok(Self {
            source: format!(
                "{HEADER}{}{body}{}{}",
                super::base::BEFORE_REGIONS,
                super::base::AFTER_REGIONS,
                if network { super::base::NETWORK } else { "" }
            ),
            params: params.list,
        })
    }

    /// The profile of the run_js worker (ADR 0052, step 10): it may execute and
    /// read only `executable`, read the `libraries` it links, and read and
    /// write its private `temporary` directory; everything else is the fixed
    /// part of the worker's profile. Every path must be absolute.
    pub fn compile_minimal(
        executable: &Path,
        libraries: &[PathBuf],
        temporary: &Path,
    ) -> Result<Self, SandboxError> {
        let mut params = Params::default();
        let mut source = String::from(HEADER);
        for path in std::iter::once(executable)
            .chain(libraries.iter().map(PathBuf::as_path))
            .chain(std::iter::once(temporary))
        {
            if !path.is_absolute() {
                return Err(SandboxError::InvalidSpec {
                    detail: format!("a run_js sandbox path is not absolute: {}", path.display()),
                });
            }
        }
        let worker = params.name(executable);
        source.push_str(&format!(
            "(allow process-exec (literal (param \"{worker}\")))\n\
             (allow file-read* (literal (param \"{worker}\")))\n"
        ));
        for library in libraries {
            let name = params.name(library);
            source.push_str(&format!(
                "(allow file-read* (literal (param \"{name}\")))\n"
            ));
        }
        let temporary = params.name(temporary);
        source.push_str(&format!(
            "(allow file-read* file-write* (subpath (param \"{temporary}\")))\n"
        ));
        source.push_str(super::base::MINIMAL);
        Ok(Self {
            source,
            params: params.list,
        })
    }

    /// The SBPL source. It names paths only through `(param "NAME")`.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The parameters in the order they are first named.
    pub fn params(&self) -> &[(String, PathBuf)] {
        &self.params
    }

    /// The `sandbox-exec` arguments before the command: `-p SOURCE`, then `-D NAME=value` for each parameter.
    pub fn sandbox_exec_args(&self) -> Vec<OsString> {
        let mut args = vec![OsString::from("-p"), OsString::from(&self.source)];
        for (name, path) in &self.params {
            let mut define = OsString::from(format!("{name}="));
            define.push(path.as_os_str());
            args.extend([OsString::from("-D"), define]);
        }
        args
    }
}

#[derive(Default)]
struct Params {
    list: Vec<(String, PathBuf)>,
    names: HashMap<PathBuf, String>,
}

impl Params {
    fn name(&mut self, path: &Path) -> String {
        if let Some(name) = self.names.get(path) {
            return name.clone();
        }
        let name = format!("P{}", self.list.len());
        self.list.push((name.clone(), path.to_owned()));
        self.names.insert(path.to_owned(), name.clone());
        name
    }
}

/// The bytes `execve` copies for `argv` and `envp`: each string with its NUL,
/// plus one pointer per entry and each list's terminating null pointer.
fn exec_size<'a>(
    argv: impl IntoIterator<Item = &'a OsStr>,
    env: impl IntoIterator<Item = (&'a OsStr, &'a OsStr)>,
) -> usize {
    let pointer = std::mem::size_of::<usize>();
    let args: usize = argv
        .into_iter()
        .map(|arg| arg.as_bytes().len() + 1 + pointer)
        .sum();
    let vars: usize = env
        .into_iter()
        .map(|(key, value)| key.as_bytes().len() + 1 + value.as_bytes().len() + 1 + pointer)
        .sum();
    args + vars + 2 * pointer
}

impl SeatbeltProfile {
    /// Refuses a launch of `program` with this profile, `command` and `env` that
    /// `execve` would reject for exceeding `arg_max`. Nothing is truncated: the
    /// error names the sizes so the boundary or the command can be reduced.
    /// `launcher` is the argv that runs `program` through the owner's launcher
    /// (empty for a direct launch); its `execve` carries the whole command too.
    pub fn check_exec_size(
        &self,
        launcher: &[OsString],
        program: &OsStr,
        command: &[OsString],
        env: &[(OsString, OsString)],
        arg_max: usize,
    ) -> Result<(), SandboxError> {
        let profile = self.sandbox_exec_args();
        let size = exec_size(
            launcher
                .iter()
                .map(OsString::as_os_str)
                .chain(std::iter::once(program))
                .chain(profile.iter().map(OsString::as_os_str))
                .chain(command.iter().map(OsString::as_os_str)),
            env.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())),
        );
        if size <= arg_max {
            return Ok(());
        }
        let profile_size = exec_size(profile.iter().map(OsString::as_os_str), []);
        Err(SandboxError::InvalidSpec {
            detail: format!(
                "the sandbox profile ({profile_size} bytes for {} paths), the command and the environment \
                 need {size} bytes, more than the system limit of {arg_max} (ARG_MAX); \
                 reduce the allowed directories or the command",
                self.params.len()
            ),
        })
    }
}

/// This system's `ARG_MAX`, or `None` when it cannot be read.
pub fn system_arg_max() -> Option<usize> {
    let value = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
    usize::try_from(value).ok().filter(|&value| value > 0)
}

#[cfg(test)]
mod tests;
