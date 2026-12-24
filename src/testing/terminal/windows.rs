use std::fs::File;
use std::io;
use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE};

use crate::backend::scm::wide::wide_null;

/// Both ends of a new pipe with the name of an MSYS terminal's.
pub(super) fn open() -> (File, File) {
    static SERIAL: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        r"\\.\pipe\msys-goetia{}x{}-pty0-to-master",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    );
    let wide = wide_null(&name).expect("the name has no NUL");
    // SAFETY: `wide` is NUL-terminated; no security attributes. The handle is checked, then owned.
    let reader = unsafe {
        CreateNamedPipeW(
            wide.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE,
            1,
            0,
            0,
            0,
            std::ptr::null(),
        )
    };
    assert_ne!(
        reader,
        INVALID_HANDLE_VALUE,
        "create {name}: {}",
        io::Error::last_os_error()
    );
    // SAFETY: a valid handle `CreateNamedPipeW` just returned and nothing else owns.
    let reader = File::from(unsafe { OwnedHandle::from_raw_handle(reader) });
    let program_end = File::options()
        .read(true)
        .write(true)
        .open(&name)
        .unwrap_or_else(|e| panic!("open {name}: {e}"));
    (reader, program_end)
}
