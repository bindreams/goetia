//! The password prompt the CLI hands the Windows manager ([`Scm::with_password_prompt`]).
//!
//! [`Scm::with_password_prompt`]: crate::backend::scm::manager::Scm::with_password_prompt

use std::fs::File;
use std::io::{self, IsTerminal as _, Write as _};
use std::os::windows::io::{AsHandle as _, AsRawHandle as _, BorrowedHandle};

use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Globalization::{CP_UTF8, MB_ERR_INVALID_CHARS, MB_USEGLYPHCHARS, MultiByteToWideChar};
use windows_sys::Win32::System::Console::{
    ALTNUMPAD_BIT, CONSOLE_MODE, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
    ENABLE_VIRTUAL_TERMINAL_INPUT, GetConsoleMode, GetConsoleOutputCP, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW,
    SetConsoleMode,
};
use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};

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
        let mut typing = Typing::on(keys);
        read_password(
            &message(request),
            || typing.next_unit(),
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
    /// What the console does with a key itself, all off here. With virtual terminal input on, an arrow key would come
    /// as its escape sequence, whose Esc cancels.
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

/// The Alt key, as `winuser.h` numbers it.
const VK_MENU: u16 = 0x12;

/// The code page of GB18030.
const GB18030: u32 = 54936;

/// What is typed on a console, one UTF-16 unit at a time.
struct Typing<'a> {
    keys: BorrowedHandle<'a>,
    unit: u16,
    /// How many times `unit` is still to be given: a key held down can come as one record.
    left: u16,
}

impl<'a> Typing<'a> {
    fn on(keys: BorrowedHandle<'a>) -> Self {
        Self { keys, unit: 0, left: 0 }
    }

    /// The next unit, waiting for one.
    fn next_unit(&mut self) -> io::Result<u16> {
        while self.left == 0 {
            if let Some((unit, times)) = typed(&next_record(self.keys)?) {
                (self.unit, self.left) = (unit, times);
            }
        }
        self.left -= 1;
        Ok(self.unit)
    }
}

/// The unit `record` types, and how many times. A key types as it goes down, except that a character given by its
/// number (Alt and the keypad) comes as Alt goes up, and is converted if the console marks it as raw. A control character
/// given so types nothing.
fn typed(record: &INPUT_RECORD) -> Option<(u16, u16)> {
    if u32::from(record.EventType) != KEY_EVENT {
        return None;
    }
    // SAFETY: the record's type says that it holds a key event.
    let key = unsafe { record.Event.KeyEvent };
    // SAFETY: the character is a UTF-16 unit, or a raw one where `ALTNUMPAD_BIT` marks Alt's release; any bits are a
    // `u16`.
    let unit = unsafe { key.uChar.UnicodeChar };
    let (unit, times) = match (key.bKeyDown != 0, key.wVirtualKeyCode) {
        (true, _) => (unit, key.wRepeatCount.max(1)),
        (false, VK_MENU) => {
            let unit = if key.dwControlKeyState & ALTNUMPAD_BIT != 0 {
                // The output code page, not the input one: it is what the console's own reader converts with.
                // SAFETY: takes no pointer.
                unit_of_raw(unit, unsafe { GetConsoleOutputCP() })?
            } else {
                unit
            };
            // Alt+013 gives Enter's character and Alt+03 Ctrl+C's: a number typed for a password must not end it.
            if char::from_u32(unit.into()).is_some_and(char::is_control) {
                return None;
            }
            (unit, 1)
        }
        (false, _) => return None,
    };
    // A key that types nothing carries 0. Passed on, it would part the halves of a surrogate pair.
    (unit != 0).then_some((unit, times))
}

/// The UTF-16 unit of `raw`, a character of `code_page`: one byte, or two with the first in the high byte. `None`
/// where the bytes are no character.
fn unit_of_raw(raw: u16, code_page: u32) -> Option<u16> {
    let bytes = raw.to_be_bytes();
    let bytes = &bytes[usize::from(bytes[0] == 0)..];
    // Without the first flag, bytes that are no character become a substitute one. The second gives a control character's
    // glyph, as the console's own reader does; UTF-8 and GB18030 refuse it.
    let flags = match code_page {
        CP_UTF8 | GB18030 => MB_ERR_INVALID_CHARS,
        _ => MB_ERR_INVALID_CHARS | MB_USEGLYPHCHARS,
    };
    let mut unit = 0;
    // SAFETY: `bytes` has the length passed beside it; `unit` has room for the one unit asked for.
    let written = unsafe { MultiByteToWideChar(code_page, flags, bytes.as_ptr(), bytes.len() as i32, &mut unit, 1) };
    (written == 1).then_some(unit)
}

/// The next record of the console `keys`, waiting for one.
///
/// The wait is on the handle, never inside the read: a console without the fix of microsoft/terminal#18816 can leave
/// a read asleep on keys that came as it began to wait. Nothing else reads the console during the ask, so the read
/// finds the record that ended the wait.
fn next_record(keys: BorrowedHandle<'_>) -> io::Result<INPUT_RECORD> {
    // SAFETY: `keys` is open for the call.
    if unsafe { WaitForSingleObject(keys.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error());
    }
    let mut record = INPUT_RECORD::default();
    let mut read = 0;
    // SAFETY: `keys` is open for the call; `record` has room for the one record asked for, and `read` is a valid
    // out-pointer.
    done(unsafe { ReadConsoleInputW(keys.as_raw_handle(), &mut record, 1, &mut read) })?;
    debug_assert_eq!(read, 1, "a read that succeeds gives a record");
    Ok(record)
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
