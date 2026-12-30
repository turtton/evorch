//! The desktop's wording of the wait for a successor core.
use std::time::Duration;
use workbench_client::restart::reconnect::Stage;

pub fn reconnect(stage: Stage, remaining: Duration) -> String {
    let (what, total) = match stage {
        Stage::RestartingToReady => (
            "Restarting: connecting only (no new core is started). Waiting for the successor core",
            120,
        ),
        Stage::ReadyToReconnect => ("The successor core is ready. Rebuilding this window", 30),
    };
    format!("{what} ({}s of {total}s left)", remaining.as_secs())
}

pub fn expired(stage: Stage) -> &'static str {
    match stage {
        Stage::RestartingToReady => {
            "Could not connect to the successor core within 120 seconds. The core was not stopped and no other core was started"
        }
        Stage::ReadyToReconnect => {
            "The successor core is ready, but this window could not be rebuilt within 30 seconds. Nothing was resent"
        }
    }
}
