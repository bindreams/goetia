//! The password prompt the CLI hands the Windows manager ([`Scm::with_password_prompt`]).
//!
//! [`Scm::with_password_prompt`]: crate::backend::scm::manager::Scm::with_password_prompt

use std::fs::File;
use std::io::{self, IsTerminal as _, Write as _};
use std::os::windows::io::{AsHandle as _, AsRawHandle as _, BorrowedHandle};

use windows_sys::Win32::System::Console::{
    CONSOLE_MODE, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_VIRTUAL_TERMINAL_INPUT,
    GetConsoleMode, ReadConsoleW, SetConsoleMode,
};

use super::interactive::Console;
use super::password_line::{failed, read_password};
use crate::backend::scm::manager::{PasswordPrompt, PasswordRequest};
use crate::error::{PromptError, escape};

/// What the command has to ask on ([`Console::of`]).
pub(crate) fn console() -> Console {
    Console::of(is_console(io::stdin().as_handle()), io::stderr().is_terminal())
}

/// Whether `handle` is a console. Not `is_terminal`, which also says yes for the pipe a mintty or MSYS terminal
/// hands a program when its pseudo console is off: the prompt reads the console, which gets no keys there.
fn is_console(handle: BorrowedHandle<'_>) -> bool {
    mode(handle).is_ok()
}

/// Asks on the console: its keys, and stderr, where the prompt is drawn.
pub(crate) struct Terminal;

impl PasswordPrompt for Terminal {
    fn ask(&self, request: &PasswordRequest<'_>) -> Result<String, PromptError> {
        // Not stdin: a console there may be open for reading only (`<con`), which cannot change the console's mode.
        let input = File::options().read(true).write(true).open("CONIN$").map_err(failed)?;
        let keys = input.as_handle();
        let _raw = RawMode::enter(keys).map_err(failed)?;
        read_password(
            &message(request),
            || read_unit(keys),
            |text| io::stderr().write_all(text.as_bytes()),
        )
    }
}

/// The prompt's line for `request`, naming the account and the daemon, escaped.
fn message(request: &PasswordRequest<'_>) -> String {
    format!(
        "Password of {} account `{}` for `{}`:",
        request.kind,
        escape(request.account),
        escape(request.id.as_str()),
    )
}

// The console =========================================================================================================

/// The console `keys` in a mode that hands every key to its reader at once, unechoed; dropping it puts the mode it had
/// back. Ctrl+C comes as a character then, but Ctrl+Break still ends the process, which leaves the console in this
/// mode.
struct RawMode<'a> {
    keys: BorrowedHandle<'a>,
    was: CONSOLE_MODE,
}

impl<'a> RawMode<'a> {
    /// What the console does with a key itself, all off here. With virtual terminal input on, an arrow key would type
    /// the letters of its escape sequence.
    const COOKED: CONSOLE_MODE =
        ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT | ENABLE_VIRTUAL_TERMINAL_INPUT;

    fn enter(keys: BorrowedHandle<'a>) -> io::Result<Self> {
        let was = mode(keys)?;
        set_mode(keys, was & !Self::COOKED)?;
        Ok(Self { keys, was })
    }
}

impl Drop for RawMode<'_> {
    fn drop(&mut self) {
        if let Err(e) = set_mode(self.keys, self.was) {
            // The ask's outcome stands, and a drop has nobody else to tell.
            let _ = writeln!(
                io::stderr(),
                "warning: the console's input mode could not be put back, so it may not echo what you type: {e}"
            );
        }
    }
}

fn mode(console: BorrowedHandle<'_>) -> io::Result<CONSOLE_MODE> {
    let mut mode = 0;
    // SAFETY: `console` is open for the call; `mode` is a valid out-pointer.
    done(unsafe { GetConsoleMode(console.as_raw_handle(), &mut mode) }).map(|()| mode)
}

fn set_mode(console: BorrowedHandle<'_>, mode: CONSOLE_MODE) -> io::Result<()> {
    // SAFETY: `console` is open for the call.
    done(unsafe { SetConsoleMode(console.as_raw_handle(), mode) })
}

/// The next UTF-16 unit typed on `keys`, waiting for one.
fn read_unit(keys: BorrowedHandle<'_>) -> io::Result<u16> {
    let mut unit = 0u16;
    let mut read = 0;
    // SAFETY: `keys` is open for the call; `unit` has room for the one unit asked for, and `read` is a valid
    // out-pointer. No control structure is given.
    done(unsafe {
        ReadConsoleW(
            keys.as_raw_handle(),
            (&raw mut unit).cast(),
            1,
            &mut read,
            std::ptr::null(),
        )
    })?;
    match read {
        0 => Err(io::Error::other("the console's input gave nothing")),
        _ => Ok(unit),
    }
}

/// The result of a console call, which returns `0` on failure, with the thread's last error.
fn done(ok: i32) -> io::Result<()> {
    match ok {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[path = "password_tests.rs"]
mod password_tests;
