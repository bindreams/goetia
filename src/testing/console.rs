//! A console for a test that needs one: a child process with a console of its own, and keys put in its input as a
//! keyboard would put them.

use std::fs::File;
use std::io;
use std::os::windows::io::{AsHandle as _, AsRawHandle as _};
use std::os::windows::process::CommandExt as _;
use std::process::Command;

use windows_sys::Win32::System::Console::{
    CAPSLOCK_ON, CONSOLE_MODE, COORD, ENABLE_VIRTUAL_TERMINAL_PROCESSING, INPUT_RECORD, INPUT_RECORD_0, KEY_EVENT,
    KEY_EVENT_RECORD, KEY_EVENT_RECORD_0, LEFT_CTRL_PRESSED, ReadConsoleOutputAttribute, ReadConsoleOutputCharacterW,
    WriteConsoleInputW,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::console_mode::{mode, set_mode};

/// Set in a child of [`on_its_own_console`].
const CHILD: &str = "GOETIA_PASSWORD_TEST_CHILD";

/// What a child whose check passed exits with. A harness that ran no test exits 0.
const PASSED: i32 = 77;

/// Runs `check` in a child of this test binary that runs `test`, the calling test, on a console of its own, which has
/// no window and no keyboard. The child's stdin is no console; its stdout and stderr come back to the assertion.
pub fn on_its_own_console(test: &str, check: impl FnOnce()) {
    if std::env::var_os(CHILD).is_some() {
        check();
        std::process::exit(PASSED);
    }
    let child = Command::new(std::env::current_exe().expect("the test binary"))
        .arg(test)
        .env(CHILD, "1")
        .env_remove("GOETIA_SERVICE_PASSWORD")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .expect("run the child");
    assert_eq!(
        child.status.code(),
        Some(PASSED),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}

/// The input (`CONIN$`) or the screen (`CONOUT$`) of this process's console.
pub fn open(name: &str) -> File {
    File::options()
        .read(true)
        .write(true)
        .open(name)
        .unwrap_or_else(|e| panic!("open {name}: {e}"))
}

/// The key `vk` going down (`times` over, when it is held) or up. The event carries `unit`.
pub fn key(down: bool, times: u16, vk: u16, unit: u16, state: u32) -> INPUT_RECORD {
    INPUT_RECORD {
        EventType: KEY_EVENT as u16,
        Event: INPUT_RECORD_0 {
            KeyEvent: KEY_EVENT_RECORD {
                bKeyDown: down.into(),
                wRepeatCount: times,
                wVirtualKeyCode: vk,
                wVirtualScanCode: 0,
                uChar: KEY_EVENT_RECORD_0 { UnicodeChar: unit },
                dwControlKeyState: state,
            },
        },
    }
}

/// Ctrl+C as it comes with Caps Lock on.
pub fn ctrl_c() -> INPUT_RECORD {
    key(true, 1, u16::from(b'C'), 3, LEFT_CTRL_PRESSED | CAPSLOCK_ON)
}

/// Queues `records` in the console `keys`, as its keyboard would.
pub fn queue(keys: &File, records: &[INPUT_RECORD]) {
    let mut written = 0;
    // SAFETY: `keys` is open; `records` holds the count passed beside it; `written` is a valid out-pointer.
    let ok = unsafe {
        WriteConsoleInputW(
            keys.as_raw_handle(),
            records.as_ptr(),
            records.len() as u32,
            &mut written,
        )
    };
    assert_ne!(ok, 0, "queue keys: {}", io::Error::last_os_error());
    assert_eq!(written as usize, records.len());
}

/// The mode of the console `screen`.
pub fn screen_mode(screen: &File) -> CONSOLE_MODE {
    mode(screen.as_handle()).unwrap_or_else(|e| panic!("read the screen's mode: {e}"))
}

/// Puts the console `screen`'s mode back to what it was, whatever changed it since.
#[must_use = "dropping it puts the mode back"]
pub struct ScreenModeRestore<'a> {
    screen: &'a File,
    before: CONSOLE_MODE,
}

impl Drop for ScreenModeRestore<'_> {
    fn drop(&mut self) {
        if let Err(e) = set_mode(self.screen.as_handle(), self.before) {
            eprintln!("warning: put the screen's mode back: {e}");
        }
    }
}

/// Sets the mode of the console `screen`.
pub fn set_screen_mode(screen: &File, mode: CONSOLE_MODE) -> ScreenModeRestore<'_> {
    let restore = ScreenModeRestore {
        screen,
        before: screen_mode(screen),
    };
    set_mode(screen.as_handle(), mode).unwrap_or_else(|e| panic!("set the screen's mode: {e}"));
    restore
}

/// Turns the console `screen`'s handling of ANSI codes off, as a console window starts with it.
pub fn turn_ansi_off(screen: &File) -> ScreenModeRestore<'_> {
    set_screen_mode(screen, screen_mode(screen) & !ENABLE_VIRTUAL_TERMINAL_PROCESSING)
}

/// The colours of the first cell of the console `screen`, as `FOREGROUND_RED` and its like.
pub fn first_colour(screen: &File) -> u16 {
    let (mut attribute, mut read) = (0, 0);
    // SAFETY: `screen` is open; `attribute` has room for the one cell asked for; `read` is a valid out-pointer.
    let ok = unsafe {
        ReadConsoleOutputAttribute(
            screen.as_raw_handle(),
            &mut attribute,
            1,
            COORD { X: 0, Y: 0 },
            &mut read,
        )
    };
    assert_ne!(ok, 0, "read the screen's colours: {}", io::Error::last_os_error());
    assert_eq!(read, 1);
    attribute
}

/// What the console `screen` shows in its first 8192 cells, row after row with nothing between them, so that a line which
/// wrapped is whole.
pub fn screen_text(screen: &File) -> String {
    let mut cells = vec![0; 8192];
    let mut read = 0;
    // SAFETY: `screen` is open; `cells` holds the count passed beside it; `read` is a valid out-pointer.
    let ok = unsafe {
        ReadConsoleOutputCharacterW(
            screen.as_raw_handle(),
            cells.as_mut_ptr(),
            cells.len() as u32,
            COORD { X: 0, Y: 0 },
            &mut read,
        )
    };
    assert_ne!(ok, 0, "read the screen: {}", io::Error::last_os_error());
    String::from_utf16_lossy(&cells[..read as usize])
}
