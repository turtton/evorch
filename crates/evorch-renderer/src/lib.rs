//! Windows sandboxed renderer entry point. Package the matching CEF
//! bootstrapc.exe and this DLL under the same basename (evorch-renderer).
#![cfg(windows)]

mod backend;
mod renderer;

/// Entry point declared in CEF's cef_sandbox_win.h.
///
/// # Safety
/// Called only by the matching Windows CEF bootstrap with its live sandbox info.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RunConsoleMain(
    _argc: i32,
    _argv: *mut *mut std::ffi::c_char,
    sandbox_info: *mut u8,
    _version_info: *mut std::ffi::c_void,
) -> i32 {
    // SAFETY: the bootstrap owns the pointer until this callback returns.
    unsafe { browser_cef::windows_main(sandbox_info, renderer::run) }
}
