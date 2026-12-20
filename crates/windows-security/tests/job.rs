#![cfg(windows)]

use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    time::Duration,
};
use windows_security::job::{apply_foreground_policy, assign};
use windows_sys::Win32::{
    Foundation::{CloseHandle, WAIT_OBJECT_0},
    System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
};

#[test]
fn terminating_launcher_stops_helper() {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([
        "--exact",
        "terminating_launcher_stops_helper",
        "--nocapture",
    ]);
    match std::env::var("EVORCH_JOB_TEST").as_deref() {
        Ok("helper") => std::thread::sleep(Duration::from_secs(30)),
        Ok("launcher") => {
            command
                .env("EVORCH_JOB_TEST", "helper")
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            apply_foreground_policy(&mut command);
            let mut helper = command.spawn().unwrap();
            let _job = assign(&helper).unwrap();
            println!("helper={}", helper.id());
            helper.wait().unwrap();
        }
        _ => {
            let mut launcher = command
                .env("EVORCH_JOB_TEST", "launcher")
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let id = BufReader::new(launcher.stdout.take().unwrap())
                .lines()
                .find_map(|line| line.unwrap().split_once("helper=")?.1.parse::<u32>().ok())
                .unwrap();
            // SAFETY: keep the process handle open until after the wait to avoid PID reuse.
            unsafe {
                let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, id);
                assert!(!handle.is_null());
                launcher.kill().unwrap();
                launcher.wait().unwrap();
                let status = WaitForSingleObject(handle, 5000);
                CloseHandle(handle);
                assert_eq!(status, WAIT_OBJECT_0);
            }
        }
    }
}
