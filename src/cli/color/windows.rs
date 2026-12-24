pub(super) use std::os::windows::io::AsHandle as AsStream;

use windows_sys::Win32::Foundation::ERROR_INVALID_HANDLE;
use windows_sys::Win32::System::Console::{CONSOLE_MODE, ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING};

use crate::console_mode::{mode, set_mode};

/// A console with either bit off shows ANSI codes as text.
const ANSI: CONSOLE_MODE = ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;

/// Has a console `stream` handle ANSI codes and says whether it does; it is left so when goetia exits. The legacy
/// console cannot, and one whose mode cannot be read is taken not to. What is no console, the pipe of a mintty terminal
/// included, hands the codes on.
pub(super) fn take_ansi(stream: &impl AsStream) -> bool {
    let console = stream.as_handle();
    let was = match mode(console) {
        Ok(was) => was,
        Err(e) => return e.raw_os_error() == Some(ERROR_INVALID_HANDLE as i32),
    };
    // The mode belongs to every program on the console, and Windows can only read it and then write all of it: a
    // change another program makes in between is undone. So nothing is written where nothing has to change.
    was & ANSI == ANSI || set_mode(console, was | ANSI).is_ok()
}

#[cfg(test)]
#[path = "windows_tests.rs"]
mod windows_tests;
