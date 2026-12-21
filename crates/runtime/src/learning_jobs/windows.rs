//! Process identity of a local Windows learning job. Old or foreign
//! records must remain undecided, including Windows rows without a marker.
use super::{LearningOrigin, LearningOriginKind, OriginLiveness, OriginProbe, process_instance};
use core_instance::handoff::receipt::ProcessStart;

const NAMESPACE: &str = "windows-filetime-v1";

/// Record Windows absolute creation time in the existing start field.
/// Leave the Linux boot identifier empty so other readers cannot infer
/// death from a cross-platform boot identifier mismatch.
pub fn current_origin(kind: LearningOriginKind, config_identity: Option<String>) -> LearningOrigin {
    LearningOrigin {
        kind,
        instance: process_instance().to_owned(),
        pid: std::process::id(),
        start_ticks: ProcessStart::current().ok().map(|start| start.start_ticks),
        boot_id: None,
        pid_ns: Some(NAMESPACE.to_owned()),
        config_identity,
    }
}

fn created(origin: &LearningOrigin) -> Option<u64> {
    if origin.pid == 0 || origin.boot_id.is_some() || origin.pid_ns.as_deref() != Some(NAMESPACE) {
        return None;
    }
    origin
        .start_ticks
        .filter(|time| (1..=i64::MAX as u64).contains(time))
}

/// The native origin probe for a local queue. A PID alone proves nothing.
pub struct ProcOriginProbe {
    me: LearningOrigin,
}

impl ProcOriginProbe {
    pub fn new(me: &LearningOrigin) -> Self {
        Self { me: me.clone() }
    }
}

impl OriginProbe for ProcOriginProbe {
    fn liveness(&self, origin: &LearningOrigin) -> OriginLiveness {
        use OriginLiveness::{Alive, Dead, Unknown};
        if origin.instance == self.me.instance {
            return Alive;
        }
        let (Some(_), Some(expected)) = (created(&self.me), created(origin)) else {
            return Unknown;
        };
        match ProcessStart::live_start_ticks(origin.pid) {
            Ok(Some(start)) if start == expected => Alive,
            Ok(_) => Dead,
            Err(_) => Unknown,
        }
    }
}
