#[cfg(unix)]
mod backend;
#[cfg(unix)]
mod renderer;
#[cfg(unix)]
mod stdio;

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    renderer::run().into()
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    eprintln!(
        "Windows needs CEF bootstrapc.exe installed as evorch-renderer.exe next to evorch-renderer.dll"
    );
    std::process::ExitCode::from(2)
}
