pub(super) use std::os::windows::io::AsHandle as AsStream;

use windows_sys::Win32::System::Console::ENABLE_VIRTUAL_TERMINAL_PROCESSING;

use crate::cli::console_mode::{mode, set_mode};

/// Has a console `stream` handle ANSI codes, on its own handle, and says whether it does; it is left so when goetia
/// exits. The legacy console cannot. What is no console, the pipe of a mintty terminal included, hands the codes on.
pub(super) fn take_ansi(stream: &impl AsStream) -> bool {
    let console = stream.as_handle();
    let Ok(was) = mode(console) else {
        return true;
    };
    // The mode belongs to every program on the console, and Windows can only read it and then write all of it: a
    // change another program makes in between is undone. So nothing is written where nothing has to change.
    was & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0 || set_mode(console, was | ENABLE_VIRTUAL_TERMINAL_PROCESSING).is_ok()
}

#[cfg(test)]
#[path = "windows_tests.rs"]
mod windows_tests;
