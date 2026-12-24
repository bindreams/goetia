//! The mode of a console's input or of its screen.

use std::io;
use std::os::windows::io::{AsRawHandle as _, BorrowedHandle};

use windows_sys::Win32::System::Console::{CONSOLE_MODE, GetConsoleMode, SetConsoleMode};

use crate::backend::scm::win32::win32_status;

/// The mode of `console`; an error when it is no console.
pub(crate) fn mode(console: BorrowedHandle<'_>) -> io::Result<CONSOLE_MODE> {
    let mut mode = 0;
    // SAFETY: `console` is open for the call; `mode` is a valid out-pointer.
    win32_status(unsafe { GetConsoleMode(console.as_raw_handle(), &mut mode) }).map(|()| mode)
}

pub(crate) fn set_mode(console: BorrowedHandle<'_>, mode: CONSOLE_MODE) -> io::Result<()> {
    // SAFETY: `console` is open for the call.
    win32_status(unsafe { SetConsoleMode(console.as_raw_handle(), mode) })
}
