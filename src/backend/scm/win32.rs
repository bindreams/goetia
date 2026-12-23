//! The failures of Win32 calls, made here or by the `windows_service` crate, as the errors the rest of goetia carries.

/// The result of a Win32 call whose return value is `0` on failure, with the thread's last error.
pub(crate) fn win32_status(ok: i32) -> std::io::Result<()> {
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Converts to the `io::Error` callers carry. A `Winapi` failure yields the wrapped OS error, since the
/// variant's own text ("IO error in winapi call") names no reason. Callers that classify by code match
/// on the `windows_service` error first.
pub(crate) fn winapi_io(e: windows_service::Error) -> std::io::Error {
    match e {
        windows_service::Error::Winapi(os) => os,
        other => std::io::Error::other(other),
    }
}

#[cfg(test)]
#[path = "win32_tests.rs"]
mod win32_tests;
