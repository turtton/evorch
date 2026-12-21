//! Origin identity and liveness on systems with Linux procfs.
use super::{LearningOrigin, LearningOriginKind, OriginLiveness, OriginProbe, process_instance};
use std::path::PathBuf;

/// Identity of the current process image. Every call in one image names the same
/// instance, so a live process never judges its own origins dead; an `exec`
/// successor gets a new instance and sees its predecessor's as dead.
pub fn current_origin(kind: LearningOriginKind, config_identity: Option<String>) -> LearningOrigin {
    let pid = std::process::id();
    LearningOrigin {
        kind,
        instance: process_instance().to_owned(),
        pid,
        start_ticks: read_start_ticks(&PathBuf::from("/proc"), &pid.to_string()),
        boot_id: read_trimmed(&PathBuf::from("/proc/sys/kernel/random/boot_id")),
        pid_ns: std::fs::read_link("/proc/self/ns/pid")
            .ok()
            .map(|path| path.display().to_string()),
        config_identity,
    }
}

fn read_trimmed(path: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Field 22 of `/proc/<pid>/stat`. The command name may contain spaces and
/// parentheses, so fields are counted after its last closing parenthesis.
fn start_ticks_of(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

fn read_start_ticks(proc_root: &std::path::Path, pid: &str) -> Option<u64> {
    start_ticks_of(&std::fs::read_to_string(proc_root.join(pid).join("stat")).ok()?)
}

/// Judges liveness from `/proc` against the identity of the current incarnation.
pub struct ProcOriginProbe {
    me: LearningOrigin,
    proc_root: PathBuf,
}

impl ProcOriginProbe {
    pub fn new(me: &LearningOrigin) -> Self {
        Self::with_proc_root(me, PathBuf::from("/proc"))
    }

    /// A `/proc` lookalike, for tests that cannot spawn the processes they describe.
    pub fn with_proc_root(me: &LearningOrigin, proc_root: PathBuf) -> Self {
        Self {
            me: me.clone(),
            proc_root,
        }
    }
}

impl OriginProbe for ProcOriginProbe {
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
        // A pid this namespace cannot see says nothing about the process.
        if origin.pid_ns.is_none() || origin.pid_ns != self.me.pid_ns {
            return Unknown;
        }
        let Some(started) = origin.start_ticks else {
            return Unknown;
        };
        if origin.pid == self.me.pid && Some(started) == self.me.start_ticks {
            // The same process under an earlier instance: it `exec`ed into this one.
            return Dead;
        }
        match std::fs::read_to_string(self.proc_root.join(origin.pid.to_string()).join("stat")) {
            Ok(stat) => match start_ticks_of(&stat) {
                Some(ticks) if ticks == started => Alive,
                Some(_) => Dead,
                None => Unknown,
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Dead,
            Err(_) => Unknown,
        }
    }
}
