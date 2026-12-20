//! Shared CPU budgets are outer Jobs, never the per-launch termination Job.
//! An inherited host Job stays outside these caps and can tighten them further.
use std::{
    io,
    num::NonZeroU32,
    os::windows::io::{AsRawHandle, OwnedHandle},
    ptr::null_mut,
    sync::Arc,
};
use windows_sys::Win32::{
    Foundation::HANDLE,
    System::{
        JobObjects::*,
        Threading::{ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, GetCurrentProcess},
    },
};

const FULL: u64 = 10_000;
const FLAGS: u32 = JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;

// A nested cap is a fraction of the immediate parent's effective CPU rate.
// Round down and account for both the parent's rounding and its saturation.
fn rate(cores: NonZeroU32, processors: u32, parent: u32) -> io::Result<u32> {
    let capacity = u64::from(processors) * u64::from(parent);
    let cycles = (u64::from(cores.get()) * FULL * FULL)
        .checked_div(capacity)
        .unwrap_or(0)
        .min(FULL);
    if cycles == 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(cycles as u32)
}

#[derive(Debug)]
struct Cap {
    job: OwnedHandle,
    rate: u32,
}

impl Cap {
    fn create(rate: u32) -> io::Result<Self> {
        let job = super::unnamed()?;
        let requested = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
            ControlFlags: FLAGS,
            Anonymous: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0 { CpuRate: rate },
        };
        let mut actual = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::default();
        // SAFETY: the private Job outlives both calls. Both structures have
        // the documented size, and the flags select the CpuRate union field.
        unsafe {
            if SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectCpuRateControlInformation,
                (&raw const requested).cast(),
                size_of_val(&requested) as u32,
            ) == 0
                || QueryInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectCpuRateControlInformation,
                    (&raw mut actual).cast(),
                    size_of_val(&actual) as u32,
                    null_mut(),
                ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            if actual.ControlFlags != FLAGS || actual.Anonymous.CpuRate != rate {
                return Err(io::Error::other("unexpected CPU Job rate"));
            }
        }
        Ok(Self { job, rate })
    }
}

/// A Core-wide CPU Job with an optional, narrower project Job.
/// Cloning shares both kernel objects. Neither exposes a stop operation.
#[derive(Debug, Clone)]
pub struct CpuQuota {
    processors: u32,
    global: Arc<Cap>,
    project: Option<Arc<Cap>>,
    inherited: bool,
}

impl CpuQuota {
    pub fn global(cores: NonZeroU32) -> io::Result<Self> {
        // Windows measures the outer rate against the whole system. Use
        // active CPUs, not this process's affinity or tool thread count.
        // SAFETY: no inputs beyond the documented processor group selector.
        let processors = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
        let mut inherited = 0;
        // SAFETY: pseudo handle for this process, null selects any Job.
        if unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut inherited) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Self::new(cores, processors, inherited != 0)
    }

    fn new(cores: NonZeroU32, processors: u32, inherited: bool) -> io::Result<Self> {
        Ok(Self {
            processors,
            global: Arc::new(Cap::create(rate(cores, processors, FULL as u32)?)?),
            project: None,
            inherited,
        })
    }

    /// Existing rate-controlled ancestors can reduce effective bandwidth.
    pub fn inherited(&self) -> bool {
        self.inherited
    }

    /// Create at most one such child per project in a Core.
    pub fn project(&self, cores: NonZeroU32) -> io::Result<Self> {
        if self.project.is_some() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let limit = rate(cores, self.processors, self.global.rate)?;
        let project = (u64::from(limit) < FULL)
            .then(|| Cap::create(limit).map(Arc::new))
            .transpose()?;
        Ok(Self {
            project,
            ..self.clone()
        })
    }

    pub(super) fn handles(&self) -> impl Iterator<Item = HANDLE> {
        std::iter::once(&self.global)
            .chain(&self.project)
            .map(|cap| cap.job.as_raw_handle())
    }
}

#[cfg(test)]
mod membership;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_rates_account_for_inherited_caps_rounding_and_saturation() {
        let cap = |cores, processors, parent| {
            rate(NonZeroU32::new(cores).unwrap(), processors, parent).unwrap()
        };
        assert_eq!(cap(6, 8, 10_000), 7500);
        assert_eq!(cap(2, 8, 7500), 3333);
        assert_eq!(cap(2, 3, 10_000), 6666);
        assert_eq!(cap(1, 3, 6666), 5000);
        assert_eq!(cap(u32::MAX, 8, 10_000), 10_000);
        assert_eq!(cap(2, 8, 10_000), 2500);
        assert_eq!(cap(6, 8, 5000), 10_000);
        assert!(rate(NonZeroU32::MIN, 0, 10_000).is_err());
        assert!(rate(NonZeroU32::MIN, 10001, 10_000).is_err());
    }
}
