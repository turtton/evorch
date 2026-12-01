/// Isolate environment-based redactor configuration from other libtest threads.
/// Returns true only inside the configured subprocess.
pub(crate) fn with_known_value(module: &str, test: &str, value: &str) -> bool {
    with_known_value_and_env(module, test, value, &[])
}

pub(crate) fn with_known_value_and_env(
    module: &str,
    test: &str,
    value: &str,
    extra: &[(&str, &std::ffi::OsStr)],
) -> bool {
    const CHILD: &str = "EVORCH_TEST_PHYSICAL_WINDOW_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let (_, module) = module.split_once("::").expect("test module");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .env(CHILD, "1")
        .env("OPENAI_API_KEY", value)
        .envs(extra.iter().copied())
        .status()
        .unwrap();
    assert!(status.success(), "configured subprocess failed");
    false
}
