use std::fs::File;
use std::os::windows::io::AsHandle as _;

use windows_sys::Win32::System::Console::ENABLE_VIRTUAL_TERMINAL_PROCESSING;

use super::*;
use crate::console_mode::mode;
use crate::testing::console::{on_its_own_console, open, turn_ansi_off};
use crate::testing::terminal::Terminal;

/// A console window starts without the handling of ANSI codes, and shows them as text until a program turns it on.
#[skuld::test]
fn a_console_takes_ansi_codes_once_it_was_asked() {
    on_its_own_console("a_console_takes_ansi_codes_once_it_was_asked", || {
        let screen = open("CONOUT$");
        let _restored = turn_ansi_off(&screen);
        let before = mode(screen.as_handle()).unwrap();

        assert!(take_ansi(&screen));
        let on = before | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
        assert_ne!(on, before, "precondition: it was off");
        assert_eq!(mode(screen.as_handle()).unwrap(), on, "nothing else is changed");
        assert!(take_ansi(&screen), "asked again");
        assert_eq!(mode(screen.as_handle()).unwrap(), on);
    });
}

/// A handle that is open for reading only cannot change the console's mode: such a console refuses, unless the codes are
/// handled already, when nothing has to be changed.
#[skuld::test]
fn a_console_that_cannot_be_changed_refuses_unless_it_takes_the_codes_already() {
    on_its_own_console(
        "a_console_that_cannot_be_changed_refuses_unless_it_takes_the_codes_already",
        || {
            let screen = open("CONOUT$");
            let read_only = File::open("CONOUT$").expect("open CONOUT$ for reading");
            let _restored = turn_ansi_off(&screen);

            assert!(!take_ansi(&read_only));
            assert!(take_ansi(&screen));
            assert!(take_ansi(&read_only));
        },
    );
}

/// What is no console hands the codes on to whoever reads it.
#[skuld::test]
fn a_pipe_and_an_msys_terminal_take_ansi_codes() {
    let (_reader, writer) = std::io::pipe().expect("a pipe");
    assert!(take_ansi(&writer));
    assert!(take_ansi(&Terminal::open().program_end));
}
