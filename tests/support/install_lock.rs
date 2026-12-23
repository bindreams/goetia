//! The install lock, as a test reaches it from outside the library: by its name.

use std::io;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NOT_OWNER, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{READ_CONTROL, SYNCHRONIZE};
use windows_sys::Win32::System::Threading::{INFINITE, OpenMutexW, ReleaseMutex, WaitForSingleObject};

use super::wide_null;

/// The lock's name.
pub const NAME: &str = r"Global\goetia-shim";

/// The lock, opened to read its permissions and to wait on it. It exists while a goetia has it open.
pub fn open() -> io::Result<OwnedHandle> {
    let name = wide_null(NAME).unwrap();
    // SAFETY: `name` is NUL-terminated; the handle is checked, then owned.
    let raw = unsafe { OpenMutexW(SYNCHRONIZE | READ_CONTROL, 0, name.as_ptr()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle `OpenMutexW` just returned and nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

/// Whether the calling thread holds the lock, whoever else waits for it: only a holder can release it. One it
/// holds is taken back.
pub fn held_by_this_thread() -> bool {
    let lock = match open() {
        Ok(lock) => lock,
        Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => return false,
        Err(e) => panic!("open the install lock: {e}"),
    };
    // SAFETY: `lock` is a live handle.
    if unsafe { ReleaseMutex(lock.as_raw_handle()) } == 0 {
        let refused = io::Error::last_os_error();
        assert_eq!(
            refused.raw_os_error(),
            Some(ERROR_NOT_OWNER as i32),
            "release the install lock: {refused}"
        );
        return false;
    }
    // SAFETY: `lock` is a live handle with `SYNCHRONIZE`.
    let retaken = unsafe { WaitForSingleObject(lock.as_raw_handle(), INFINITE) };
    assert_eq!(retaken, WAIT_OBJECT_0, "take the install lock back");
    true
}
