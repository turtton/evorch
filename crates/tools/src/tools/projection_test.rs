//! Set a known value in an isolated test process without mutating the runner's environment.

pub(super) fn with_known_value(case: &str, value: &str, failure: &str) -> bool {
    let case = case.split_once("::").expect("test name includes crate").1;
    if std::env::var("EVORCH_WINDOW_TEST").as_deref() == Ok(case) {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", case, "--nocapture"])
        .env_clear()
        .env("EVORCH_WINDOW_TEST", case)
        .env("OPENAI_API_KEY", value)
        .output()
        .expect("start isolated window test");
    assert!(output.status.success(), "{failure}");
    // libtest succeeds with zero tests if the exact name is wrong.
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "isolated test did not run"
    );
    false
}
