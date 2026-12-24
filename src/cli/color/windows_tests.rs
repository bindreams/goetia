use std::fs::File;
use std::os::windows::io::AsHandle as _;

use windows_sys::Win32::System::Console::{ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING};

use super::*;
use crate::console_mode::mode;
use crate::testing::console::{on_its_own_console, open, screen_mode, set_screen_mode, turn_ansi_off};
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

/// A console handles ANSI codes only while its processed output is on too, which another program may have turned off.
#[skuld::test]
fn a_console_without_processed_output_does_not_take_ansi_codes_until_it_is_on() {
    on_its_own_console(
        "a_console_without_processed_output_does_not_take_ansi_codes_until_it_is_on",
        || {
            let screen = open("CONOUT$");
            let read_only = File::open("CONOUT$").expect("open CONOUT$ for reading");
            let on = screen_mode(&screen) | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            for before in [
                on & !ENABLE_PROCESSED_OUTPUT,
                on & !(ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING),
            ] {
                let _restored = set_screen_mode(&screen, before);
                assert_eq!(screen_mode(&screen), before, "precondition");

                assert!(!take_ansi(&read_only), "{before:#x}: it cannot be turned on");
                assert!(take_ansi(&screen), "{before:#x}");
                assert_eq!(screen_mode(&screen), on, "{before:#x}: nothing else is changed");
            }
        },
    );
}

/// A handle that is open for writing only does not tell the console's mode, so whether the codes are handled is unknown.
#[skuld::test]
fn a_console_that_does_not_tell_its_mode_stays_plain() {
    on_its_own_console("a_console_that_does_not_tell_its_mode_stays_plain", || {
        let write_only = File::options()
            .write(true)
            .open("CONOUT$")
            .expect("open CONOUT$ for writing");
        assert!(!take_ansi(&write_only));
    });
}

/// What is no console hands the codes on to whoever reads it.
#[skuld::test]
fn a_pipe_a_file_and_an_msys_terminal_take_ansi_codes() {
    let (_reader, writer) = std::io::pipe().expect("a pipe");
    assert!(take_ansi(&writer));
    assert!(take_ansi(&tempfile::tempfile().expect("a file")));
    assert!(take_ansi(&Terminal::open().program_end));
}
