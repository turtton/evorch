//! Learning-job origins on macOS (ADR 0054, "Other `/proc` checks": `runtime/src/learning_jobs.rs`).
//! Step 1 of ADR 0054: nothing calls this yet; [`current_origin`](super::current_origin) still
//! records no start time or boot on macOS, so its jobs stay `Unknown` until the restart work
//! wires this in.
//!
//! The start time is `PROC_PIDTBSDINFO`'s, in microseconds (unchanged across `exec`, as the Linux
//! start ticks are), stored in the same `start_ticks` field; the boot is `kern.bootsessionuuid`;
//! macOS has no PID namespaces, so the namespace is a constant. A Linux origin never matches a
//! darwin one (different boot and namespace), so the two units are never compared.
use super::{LearningOrigin, LearningOriginKind, OriginLiveness, OriginProbe, process_instance};
use core_instance::platform::darwin::process::{boot_session, start_time};

/// The namespace every macOS origin names: one PID space per boot.
pub const DARWIN_PID_NAMESPACE: &str = "darwin";

/// The identity of the current process image on macOS, the counterpart of
/// [`current_origin`](super::current_origin). Without a boot session (the sysctl is refused,
/// as inside a Seatbelt sandbox) the origin has none, and every probe answers `Unknown` for it.
pub fn darwin_origin(kind: LearningOriginKind, config_identity: Option<String>) -> LearningOrigin {
    let pid = std::process::id();
    LearningOrigin {
        kind,
        instance: process_instance().to_owned(),
        pid,
        start_ticks: start_time(pid).ok().flatten(),
        boot_id: boot_session().ok(),
        pid_ns: Some(DARWIN_PID_NAMESPACE.to_owned()),
        config_identity,
    }
}

/// Judges liveness from the kernel's process start times, as [`super::ProcOriginProbe`] does
/// from `/proc`.
pub struct DarwinOriginProbe {
    me: LearningOrigin,
}

impl DarwinOriginProbe {
    pub fn new(me: &LearningOrigin) -> Self {
        Self { me: me.clone() }
    }
}

impl OriginProbe for DarwinOriginProbe {
    fn liveness(&self, origin: &LearningOrigin) -> OriginLiveness {
        use OriginLiveness::{Alive, Dead, Unknown};
        if origin.instance == self.me.instance {
            return Alive;
        }
        let (Some(theirs), Some(ours)) = (&origin.boot_id, &self.me.boot_id) else {
            return Unknown;
        };
        if theirs != ours {
            return Dead;
        }
        if origin.pid_ns.as_deref() != Some(DARWIN_PID_NAMESPACE) || origin.pid_ns != self.me.pid_ns
        {
            return Unknown;
        }
        let Some(started) = origin.start_ticks else {
            return Unknown;
        };
        if origin.pid == self.me.pid && Some(started) == self.me.start_ticks {
            // The same process under an earlier instance: it `exec`ed into this one.
            return Dead;
        }
        match start_time(origin.pid) {
            Ok(Some(now)) if now == started => Alive,
            Ok(Some(_) | None) => Dead,
            Err(_) => Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn me() -> LearningOrigin {
        LearningOrigin {
            boot_id: Some("this-boot".into()),
            ..darwin_origin(LearningOriginKind::Core, Some("cfg".into()))
        }
    }

    fn theirs(pid: u32, start: Option<u64>) -> LearningOrigin {
        LearningOrigin {
            instance: "another image".into(),
            pid,
            start_ticks: start,
            ..me()
        }
    }

    #[test]
    fn the_origin_names_this_process_with_its_kernel_start_time() {
        let origin = darwin_origin(LearningOriginKind::Core, None);
        assert_eq!(origin.pid, std::process::id());
        assert_eq!(origin.start_ticks, start_time(origin.pid).unwrap());
        assert!(origin.start_ticks.is_some());
        assert_eq!(origin.pid_ns.as_deref(), Some(DARWIN_PID_NAMESPACE));
        // The boot is the kernel's session id; only a Seatbelt sandbox refuses the sysctl, and
        // then the origin has none.
        match boot_session() {
            Ok(session) => {
                assert_eq!(session.len(), 36, "{session}");
                assert_eq!(origin.boot_id, Some(session));
            }
            Err(error) => {
                assert_eq!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied,
                    "{error}"
                );
                assert_eq!(origin.boot_id, None);
            }
        }
    }

    #[test]
    fn an_exec_successor_sees_its_predecessor_dead_and_itself_alive() {
        let me = me();
        let probe = DarwinOriginProbe::new(&me);
        assert_eq!(probe.liveness(&me), OriginLiveness::Alive);
        // Same pid and start time under another instance: the predecessor that exec'd.
        assert_eq!(
            probe.liveness(&theirs(me.pid, me.start_ticks)),
            OriginLiveness::Dead
        );
    }

    #[test]
    fn another_boot_session_is_dead_and_a_missing_one_unknown() {
        let me = me();
        let probe = DarwinOriginProbe::new(&me);
        let other_boot = LearningOrigin {
            boot_id: Some("older".into()),
            ..theirs(me.pid, me.start_ticks)
        };
        assert_eq!(probe.liveness(&other_boot), OriginLiveness::Dead);
        let no_boot = LearningOrigin {
            boot_id: None,
            ..theirs(me.pid, me.start_ticks)
        };
        assert_eq!(probe.liveness(&no_boot), OriginLiveness::Unknown);
        let linux = LearningOrigin {
            pid_ns: Some("pid:[4026531836]".into()),
            ..theirs(me.pid, me.start_ticks)
        };
        assert_eq!(probe.liveness(&linux), OriginLiveness::Unknown);
    }

    #[test]
    fn a_live_other_process_is_alive_until_it_is_reaped() {
        let probe = DarwinOriginProbe::new(&me());
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let started = start_time(pid).unwrap().expect("the child is running");
        assert_eq!(
            probe.liveness(&theirs(pid, Some(started))),
            OriginLiveness::Alive
        );
        assert_eq!(
            probe.liveness(&theirs(pid, Some(started + 1))),
            OriginLiveness::Dead,
            "the pid was reused"
        );
        let other_boot = LearningOrigin {
            boot_id: Some("older".into()),
            ..theirs(pid, Some(started))
        };
        assert_eq!(
            probe.liveness(&other_boot),
            OriginLiveness::Dead,
            "a live pid of another boot is not that origin"
        );
        drop(child.stdin.take());
        child.wait().unwrap();
        assert_eq!(
            probe.liveness(&theirs(pid, Some(started))),
            OriginLiveness::Dead
        );
        assert_eq!(probe.liveness(&theirs(pid, None)), OriginLiveness::Unknown);
    }
}
