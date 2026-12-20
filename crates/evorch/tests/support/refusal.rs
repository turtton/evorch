//! Rejected commands must not discover or launch a Core, even when the
//! developer has a running instance on the same machine.
use std::{
    path::Path,
    process::{Command, Output},
};

pub fn run(command: &str, args: &[&str], home: &Path) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_evorch"))
        .arg(command)
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("LOCALAPPDATA", home.join("local"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .output()
        .unwrap();
    for dir in ["local", "config", ".config", "run"] {
        assert!(
            !home.join(dir).exists(),
            "refused command touched {dir}: {output:?}"
        );
    }
    output
}
