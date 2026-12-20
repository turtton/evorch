//! Internal preflight helpers. This does not register or advertise restart.
use super::{CurrentImage, HandoffDescription, HandoffTarget, ProbeLimits};
use std::{
    future::Future,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

/// Resolved local allowlist entry, not a wire/request DTO.
pub struct TargetSelection<'a> {
    pub id: &'a str,
    pub configured_path: Option<&'a Path>,
    pub timeout: Duration,
}

pub struct TargetRequirements<'a> {
    pub handoff: u32,
    pub restart: u32,
    pub snapshot: u32,
    pub storage_schema: u32,
    pub protocol: u32,
    pub platform: &'a str,
}
/// One request's immutable local settings. Reloading the file cannot retarget it.
pub struct RestartTarget {
    id: String,
    timeout: Duration,
    path: PathBuf,
    recheck_current: bool,
    target: HandoffTarget,
}
pub struct CaptureCheckedTarget {
    target: RestartTarget,
    selection_check: Option<Box<dyn Fn() -> io::Result<()> + Send + Sync>>,
}
impl RestartTarget {
    /// The coordinator strictly reloads local config and resolves its allowlist
    /// before calling this. Keeping config outside launcher preserves the client
    /// boundary; a wire adapter must never construct this from an arbitrary path.
    pub async fn preflight(
        selection: TargetSelection<'_>,
        current: &CurrentImage,
        requirements: TargetRequirements<'_>,
        limits: ProbeLimits,
        cancel: impl Future<Output = ()>,
    ) -> io::Result<Self> {
        Self::preflight_within(selection, None, current, requirements, limits, cancel).await
    }
    /// A resolver returned this output directory. The entrypoint and described
    /// ELF must both remain below its canonical directory at all stages.
    pub async fn preflight_resolved(
        selection: TargetSelection<'_>,
        output: &Path,
        current: &CurrentImage,
        requirements: TargetRequirements<'_>,
        limits: ProbeLimits,
        cancel: impl Future<Output = ()>,
    ) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        let output = output.canonicalize()?;
        #[cfg(target_os = "linux")]
        let output = output.as_path();
        #[cfg(target_os = "linux")]
        let invalid = !output.is_dir();
        #[cfg(windows)]
        let invalid = {
            // Check both original names before opening either. The probe
            // owner pins and verifies the output and exact executable.
            windows_security::installation::local_name(output)?;
            let path = selection
                .configured_path
                .ok_or(io::ErrorKind::InvalidInput)?;
            windows_security::installation::local_name(path)?;
            path == output || !path.starts_with(output)
        };
        if invalid || selection.id == "current" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid resolver output directory",
            ));
        }
        Self::preflight_within(
            selection,
            Some(output),
            current,
            requirements,
            limits,
            cancel,
        )
        .await
    }
    async fn preflight_within(
        selection: TargetSelection<'_>,
        output: Option<&Path>,
        current: &CurrentImage,
        requirements: TargetRequirements<'_>,
        limits: ProbeLimits,
        cancel: impl Future<Output = ()>,
    ) -> io::Result<Self> {
        let TargetSelection {
            id,
            configured_path,
            timeout,
        } = selection;
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || timeout.is_zero()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid local target selection",
            ));
        }
        let path = match (id, configured_path) {
            ("current", None) => {
                current.revalidate()?;
                current.path().to_owned()
            }
            ("current", Some(_)) | (_, None) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid local target selection",
                ));
            }
            (_, Some(path)) => {
                #[cfg(windows)]
                current.revalidate()?;
                path.to_owned()
            }
        };
        let source = match output {
            Some(root) => super::Source::Resolved {
                root: root.to_owned(),
                #[cfg(windows)]
                id: id.to_owned(),
            },
            #[cfg(windows)]
            None if id != "current" => super::Source::Configured(id.to_owned()),
            None => super::Source::Direct,
        };
        let target = HandoffTarget::probe_within(&path, source, limits, cancel).await?;
        target.description().require(
            requirements.handoff,
            requirements.restart,
            requirements.snapshot,
            requirements.storage_schema,
            requirements.protocol,
            requirements.platform,
        )?;
        let recheck_current = cfg!(windows) || id == "current";
        if recheck_current {
            current.revalidate()?;
        }
        Ok(Self {
            id: id.to_owned(),
            timeout,
            path,
            recheck_current,
            target,
        })
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
    pub fn description(&self) -> &HandoffDescription {
        self.target.description()
    }
    pub fn requested_path(&self) -> &Path {
        &self.path
    }
    /// Stage 2: the last reversible point, before the spawn fence closes.
    pub async fn before_capture(
        self,
        current: &CurrentImage,
        limits: ProbeLimits,
        cancel: impl Future<Output = ()>,
    ) -> io::Result<CaptureCheckedTarget> {
        if self.recheck_current {
            current.revalidate()?;
        }
        self.target.reprobe_cancellable(limits, cancel).await?;
        Ok(CaptureCheckedTarget {
            target: self,
            selection_check: None,
        })
    }
}
impl CaptureCheckedTarget {
    pub fn with_selection_check(
        mut self,
        check: impl Fn() -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.selection_check = Some(Box::new(check));
        self
    }
    pub fn request(&self) -> &RestartTarget {
        &self.target
    }
    /// Stage 3: no child is spawned. Any error after capture means FailedClosed,
    /// never permission to return to Running or automatically pick another build.
    pub fn before_exec(&self, current: &CurrentImage) -> io::Result<&HandoffTarget> {
        if let Some(check) = &self.selection_check {
            check()?;
        }
        if self.target.recheck_current {
            current.revalidate()?;
        }
        self.target.target.revalidate()?;
        Ok(&self.target.target)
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
