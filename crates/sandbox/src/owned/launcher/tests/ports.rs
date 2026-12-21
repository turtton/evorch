//! The Mach ports a target inherits through the launcher (ADR 0052, profile
//! item 6): only the bootstrap port, so every service goes through the
//! profile's `mach-lookup` rule.

use super::*;

type MachPort = u32;

const KERN_SUCCESS: i32 = 0;
const MACH_PORT_RIGHT_RECEIVE: u32 = 1;
const MACH_MSG_TYPE_MAKE_SEND: u32 = 20;
const EXC_MASK_BAD_ACCESS: u32 = 1 << 1;
const EXCEPTION_DEFAULT: i32 = 1;
#[cfg(target_arch = "aarch64")]
const THREAD_STATE_NONE: i32 = 5;
#[cfg(target_arch = "x86_64")]
const THREAD_STATE_NONE: i32 = 13;

/// The environment variable that turns [`mach_port_probe`] into the probe.
const PROBE: &str = "EVORCH_LAUNCHER_PORT_PROBE";

unsafe extern "C" {
    static mach_task_self_: MachPort;
    fn mach_port_allocate(task: MachPort, right: u32, name: *mut MachPort) -> i32;
    fn mach_port_insert_right(task: MachPort, name: MachPort, right: MachPort, kind: u32) -> i32;
    fn task_set_exception_ports(
        task: MachPort,
        mask: u32,
        port: MachPort,
        behavior: i32,
        flavor: i32,
    ) -> i32;
    fn task_get_exception_ports(
        task: MachPort,
        mask: u32,
        masks: *mut u32,
        count: *mut u32,
        ports: *mut MachPort,
        behaviors: *mut i32,
        flavors: *mut i32,
    ) -> i32;
    fn mach_ports_register(task: MachPort, ports: *const MachPort, count: u32) -> i32;
    fn mach_ports_lookup(task: MachPort, ports: *mut *mut MachPort, count: *mut u32) -> i32;
}

fn task() -> MachPort {
    // SAFETY: the task's own port name, set up by the runtime before main.
    unsafe { mach_task_self_ }
}

/// How many exception ports (for bad accesses) and registered ports this
/// task holds, as `exception=<n> registered=<n>`.
fn held_ports() -> String {
    let mut masks = [0u32; 32];
    let mut ports = [0 as MachPort; 32];
    let mut behaviors = [0i32; 32];
    let mut flavors = [0i32; 32];
    let mut count = 32u32;
    // SAFETY: every array holds `count` entries, as the call requires.
    let result = unsafe {
        task_get_exception_ports(
            task(),
            EXC_MASK_BAD_ACCESS,
            masks.as_mut_ptr(),
            &mut count,
            ports.as_mut_ptr(),
            behaviors.as_mut_ptr(),
            flavors.as_mut_ptr(),
        )
    };
    assert_eq!(result, KERN_SUCCESS);
    let exception = ports[..count as usize]
        .iter()
        .filter(|&&port| port != 0)
        .count();
    let mut registered: *mut MachPort = std::ptr::null_mut();
    let mut registered_count = 0u32;
    // SAFETY: the kernel returns an array of `registered_count` port names.
    let result = unsafe { mach_ports_lookup(task(), &mut registered, &mut registered_count) };
    assert_eq!(result, KERN_SUCCESS);
    // SAFETY: the array returned above, with its returned length.
    let names = unsafe { std::slice::from_raw_parts(registered, registered_count as usize) };
    let registered = names.iter().filter(|&&port| port != 0).count();
    format!("exception={exception} registered={registered}")
}

/// The probe that a child runs when [`PROBE`] is set: it prints
/// [`held_ports`]. Run by the test below, never on its own.
#[test]
#[ignore = "a probe that `ports_of_the_owner_do_not_reach_the_target` starts"]
fn mach_port_probe() {
    if std::env::var_os(PROBE).is_some() {
        println!("{}", held_ports());
    }
}

fn probe_output(output: &[u8]) -> String {
    String::from_utf8_lossy(output)
        .lines()
        .find(|line| line.starts_with("exception="))
        .unwrap_or_default()
        .to_owned()
}

fn probe_command() -> OwnedCommand {
    let mut command = OwnedCommand::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "owned::launcher::tests::ports::mach_port_probe",
            "--ignored",
            "--nocapture",
        ])
        .env(PROBE, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

// Given: an owner holding an exception port and a registered port, both inherited by its children /
// When: a child started directly (the positive control) and a target started through the launcher
// each report the ports they hold / Then: the direct child holds both and the target neither.
#[test]
fn ports_of_the_owner_do_not_reach_the_target() {
    let mut port: MachPort = 0;
    // SAFETY: a new receive right in this task, given one send right; the
    // ports are set back to null before the test returns.
    unsafe {
        assert_eq!(
            mach_port_allocate(task(), MACH_PORT_RIGHT_RECEIVE, &mut port),
            KERN_SUCCESS
        );
        assert_eq!(
            mach_port_insert_right(task(), port, port, MACH_MSG_TYPE_MAKE_SEND),
            KERN_SUCCESS
        );
        assert_eq!(
            task_set_exception_ports(
                task(),
                EXC_MASK_BAD_ACCESS,
                port,
                EXCEPTION_DEFAULT,
                THREAD_STATE_NONE
            ),
            KERN_SUCCESS
        );
        assert_eq!(mach_ports_register(task(), &port, 1), KERN_SUCCESS);
    }
    let direct = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "owned::launcher::tests::ports::mach_port_probe",
            "--ignored",
            "--nocapture",
        ])
        .env(PROBE, "1")
        .stderr(Stdio::null())
        .output()
        .unwrap();
    let launched = OwnedSession::spawn(&mut probe_command())
        .unwrap()
        .output(None)
        .unwrap();
    // SAFETY: sets this task's ports back to null, as before the test.
    unsafe {
        task_set_exception_ports(
            task(),
            EXC_MASK_BAD_ACCESS,
            0,
            EXCEPTION_DEFAULT,
            THREAD_STATE_NONE,
        );
        mach_ports_register(task(), std::ptr::null(), 0);
    }
    assert_eq!(probe_output(&direct.stdout), "exception=1 registered=1");
    assert!(launched.status.success(), "{:?}", launched.status);
    assert_eq!(probe_output(&launched.stdout), "exception=0 registered=0");
}
