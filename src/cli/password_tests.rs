use std::fs::File;
use std::io::{IsTerminal as _, PipeReader, PipeWriter, Read as _};
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle as _, OwnedHandle};
use std::os::windows::process::CommandExt as _;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::SidTypeUser;
use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows_sys::Win32::System::Console::{
    CAPSLOCK_ON, ENABLE_WINDOW_INPUT, FlushConsoleInputBuffer, GetStdHandle, INPUT_RECORD, INPUT_RECORD_0, KEY_EVENT,
    KEY_EVENT_RECORD, KEY_EVENT_RECORD_0, LEFT_CTRL_PRESSED, MOUSE_EVENT, STD_ERROR_HANDLE, STD_HANDLE,
    STD_INPUT_HANDLE, SetConsoleCP, SetConsoleOutputCP, SetStdHandle, WriteConsoleInputW,
};
use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use super::*;
use crate::backend::scm::manager::{account_name_of_sid, sid_for_account_name};
use crate::backend::scm::wide::wide_null;
use crate::cli::interactive::Asking;
use crate::elevation::test_support::process_user_sid;
use crate::spec::{DaemonFields, DaemonKind, DaemonSpec, Id, ServiceFields, ServiceSpec, User};
use crate::testing::groups::{Group, scm_group};
use crate::testing::{FakeProvider, base_fields, command};

/// The account and the daemon come from the manifest or the registered task: the line names both and the daemon's
/// kind, escaped.
#[skuld::test]
fn the_prompt_names_the_account_and_the_daemon_escaped() {
    let id = Id::try_from("nightly".to_owned()).unwrap();
    for (kind, account, shown) in [
        (
            DaemonKind::Task,
            "alice",
            "Password of task account `alice` for `nightly`:",
        ),
        (
            DaemonKind::Service,
            "ali\u{1b}[2Jce",
            r"Password of service account `ali\u{1b}[2Jce` for `nightly`:",
        ),
    ] {
        let request = PasswordRequest {
            account,
            sid: &process_user_sid(),
            id: &id,
            kind,
        };
        assert_eq!(message(&request), shown);
    }
}

// On a real console ===================================================================================================

/// Set in a child of [`on_its_own_console`].
const CHILD: &str = "GOETIA_PASSWORD_TEST_CHILD";

/// What a child whose check passed exits with. A harness that ran no test exits 0.
const PASSED: i32 = 77;

/// Runs `check` in a child of this test binary that runs `test`, the calling test, on a console of its own, which has
/// no window and no keyboard. The child's stdin is no console; its stdout and stderr come back to the assertion.
fn on_its_own_console(test: &str, check: impl FnOnce()) {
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
fn open(name: &str) -> File {
    File::options()
        .read(true)
        .write(true)
        .open(name)
        .unwrap_or_else(|e| panic!("open {name}: {e}"))
}

/// A standard handle of this process set to another, until the drop puts it back.
struct Redirected {
    which: STD_HANDLE,
    was: HANDLE,
}

impl Redirected {
    fn new(which: STD_HANDLE, to: HANDLE) -> Self {
        // SAFETY: takes no pointer.
        let was = unsafe { GetStdHandle(which) };
        // SAFETY: as above; `to` is open while the guard lives ([`redirected`]).
        assert_ne!(unsafe { SetStdHandle(which, to) }, 0, "{}", io::Error::last_os_error());
        Self { which, was }
    }
}

impl Drop for Redirected {
    fn drop(&mut self) {
        // SAFETY: takes no pointer; `was` was this process's handle, which nothing closed.
        unsafe { SetStdHandle(self.which, self.was) };
    }
}

/// What `act` returns with this process's stdin and stderr set to these. Nothing asserts in `act`: a panic there would
/// go to `stderr`.
fn redirected<R>(stdin: &impl AsRawHandle, stderr: &impl AsRawHandle, act: impl FnOnce() -> R) -> R {
    let _stdin = Redirected::new(STD_INPUT_HANDLE, stdin.as_raw_handle());
    let _stderr = Redirected::new(STD_ERROR_HANDLE, stderr.as_raw_handle());
    act()
}

fn pipe() -> (PipeReader, PipeWriter) {
    io::pipe().expect("a pipe")
}

// The virtual keys the tests press, as `winuser.h` numbers them.
const VK_BACK: u16 = 0x08;
const VK_RETURN: u16 = 0x0D;
const VK_ESCAPE: u16 = 0x1B;
const VK_LEFT: u16 = 0x25;

/// The key `vk` going down (`times` over, when it is held) or up. The event carries `unit`.
fn key(down: bool, times: u16, vk: u16, unit: u16, state: u32) -> INPUT_RECORD {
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

fn press(vk: u16, unit: u16) -> INPUT_RECORD {
    key(true, 1, vk, unit, 0)
}

fn release(vk: u16, unit: u16) -> INPUT_RECORD {
    key(false, 1, vk, unit, 0)
}

/// Ctrl+C as it comes with Caps Lock on.
fn ctrl_c() -> INPUT_RECORD {
    key(true, 1, u16::from(b'C'), 3, LEFT_CTRL_PRESSED | CAPSLOCK_ON)
}

/// A press with a repeat count of 0 is still a press.
#[skuld::test]
fn a_press_repeated_no_times_types_once() {
    let press = key(true, 0, 0, u16::from(b'a'), 0);
    assert_eq!(typed(&press).unwrap(), Some((u16::from(b'a'), 1)));
}

/// Queues `records` in the console `keys`, as its keyboard would.
fn queue(keys: &File, records: &[INPUT_RECORD]) {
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

/// Asks [`Terminal`], with `stdin` as its standard input, on the console `keys` with `events` queued, and nothing else:
/// the answer, and what it showed. The console's mode is as it was, before the first assertion can fail.
fn asked_on(keys: &File, stdin: &File, events: &[INPUT_RECORD]) -> (Result<String, PromptError>, String) {
    // SAFETY: `keys` is open.
    assert_ne!(unsafe { FlushConsoleInputBuffer(keys.as_raw_handle()) }, 0);
    queue(keys, events);
    let before = mode(keys.as_handle()).unwrap();
    let (mut shown, screen) = pipe();

    let answer = redirected(stdin, &screen, || {
        Terminal.ask(&PasswordRequest {
            account: "alice",
            sid: &process_user_sid(),
            id: &Id::try_from("nightly".to_owned()).unwrap(),
            kind: DaemonKind::Task,
        })
    });

    drop(screen);
    assert_eq!(mode(keys.as_handle()).unwrap(), before, "the mode is put back");
    let mut text = String::new();
    shown.read_to_string(&mut text).expect("the prompt's text");
    (answer, text)
}

/// The command asks when its stdin is a console and its stderr a terminal, and says which of the two is missing.
#[skuld::test]
fn a_command_has_a_console_when_its_stdin_and_stderr_are_one() {
    on_its_own_console("a_command_has_a_console_when_its_stdin_and_stderr_are_one", || {
        let (keys, screen) = (open("CONIN$"), open("CONOUT$"));
        let (reader, writer) = pipe();

        assert!(is_console(keys.as_handle()));
        assert!(!is_console(reader.as_handle()));
        assert_eq!(redirected(&keys, &screen, console), Console::Present);
        assert_eq!(redirected(&keys, &writer, console), Console::StderrRedirected);
        assert_eq!(redirected(&reader, &screen, console), Console::Absent);
        assert_eq!(
            redirected(&reader, &writer, console),
            Console::AbsentAndStderrRedirected
        );
    });
}

/// On a real console, keys queued in it as a keyboard queues them: Enter gives what was typed, Ctrl+C interrupts, Esc
/// cancels, and the console's mode is changed only for the ask.
#[skuld::test]
fn the_prompt_reads_a_real_console_and_puts_its_mode_back() {
    on_its_own_console("the_prompt_reads_a_real_console_and_puts_its_mode_back", || {
        let keys = open("CONIN$");
        let cooked = RawMode::COOKED | ENABLE_WINDOW_INPUT;
        set_mode(keys.as_handle(), cooked).unwrap();
        let before = mode(keys.as_handle()).unwrap();
        assert_eq!(before & cooked, cooked, "precondition: every bit is on");
        let raw = RawMode::enter(keys.as_handle()).unwrap();
        assert_eq!(mode(keys.as_handle()).unwrap(), before & !RawMode::COOKED);
        drop(raw);
        assert_eq!(mode(keys.as_handle()).unwrap(), before);

        // Off, as a shell has it: with it on, the console turns an arrow into its escape sequence as it is queued.
        set_mode(keys.as_handle(), before & !ENABLE_VIRTUAL_TERMINAL_INPUT).unwrap();
        let mut events = vec![
            press(0, u16::from(b'p')),
            release(0, u16::from(b'p')),
            press(0, 0x44F),
            // Not a key, whatever its other bytes say.
            INPUT_RECORD {
                EventType: MOUSE_EVENT as u16,
                ..press(0, u16::from(b'm'))
            },
        ];
        // Alt and a number on the keypad: the unit comes with the release of Alt, and its press carries none.
        for unit in "\u{1F511}\u{E4}".encode_utf16() {
            events.extend([press(VK_MENU, 0), release(VK_MENU, unit)]);
        }
        events.extend([
            press(VK_LEFT, 0),
            press(0, u16::from(b'x')),
            press(VK_BACK, 8),
            // A key held down.
            key(true, 2, 0, u16::from(b'k'), 0),
            press(VK_RETURN, 13),
            // Not read. It ends the ask of a reader that missed Enter, which would wait for good.
            ctrl_c(),
        ]);
        let (answer, shown) = asked_on(&keys, &keys, &events);
        assert_eq!(answer.expect("an answer"), "p\u{44F}\u{1F511}\u{E4}kk");
        assert_eq!(
            shown,
            "Password of task account `alice` for `nightly`: *****\u{8} \u{8}**\r\n"
        );

        let (answer, _) = asked_on(&keys, &keys, &[press(0, u16::from(b'a')), ctrl_c()]);
        assert!(matches!(answer, Err(PromptError::Interrupted)), "{answer:?}");

        // The Ctrl+C is not read. It ends the ask of a reader that missed Esc.
        let (answer, _) = asked_on(&keys, &keys, &[press(VK_ESCAPE, 0x1B), ctrl_c()]);
        assert!(matches!(answer, Err(PromptError::Cancelled)), "{answer:?}");
    });
}

/// A character the console marks as raw is one of its output code page, not of its input one, and is converted as the
/// console's own reader converts it. Only the release of Alt is.
#[skuld::test]
fn a_raw_character_is_converted_from_the_output_code_page() {
    on_its_own_console("a_raw_character_is_converted_from_the_output_code_page", || {
        let keys = open("CONIN$");
        // The code pages are not put back: the console is this process's own, and ends with it.
        let output_page = |page| {
            // SAFETY: takes no pointer.
            assert_ne!(unsafe { SetConsoleOutputCP(page) }, 0, "{}", io::Error::last_os_error());
        };
        output_page(437);
        // SAFETY: takes no pointer.
        assert_ne!(unsafe { SetConsoleCP(1252) }, 0, "{}", io::Error::last_os_error());
        // 0xE1 is U+00DF in code page 437, and U+00E1 in 1252 and as a UTF-16 unit.
        let marked = |down, vk| key(down, 1, vk, 0xE1, ALTNUMPAD_BIT);
        let events = [
            marked(true, 0),
            press(VK_MENU, 0),
            marked(false, VK_MENU),
            press(VK_MENU, 0),
            release(VK_MENU, 0xE1),
            press(VK_RETURN, 13),
            // Not read. It ends the ask of a reader that missed Enter, which would wait for good.
            ctrl_c(),
        ];
        let (answer, _) = asked_on(&keys, &keys, &events);
        assert_eq!(answer.expect("an answer"), "\u{E1}\u{DF}\u{E1}");

        // 0xE1 alone is no character of UTF-8: nothing is typed, and no star shows.
        output_page(65001);
        let events = [
            marked(false, VK_MENU),
            // Alt+013 and Alt+03, marked and not: neither Enter nor Ctrl+C.
            key(false, 1, VK_MENU, 13, ALTNUMPAD_BIT),
            release(VK_MENU, 13),
            key(false, 1, VK_MENU, 3, ALTNUMPAD_BIT),
            release(VK_MENU, 3),
            press(0, u16::from(b'a')),
            press(VK_RETURN, 13),
            ctrl_c(),
        ];
        let (answer, shown) = asked_on(&keys, &keys, &events);
        assert_eq!(answer.expect("an answer"), "a");
        assert_eq!(shown, "Password of task account `alice` for `nightly`: *\r\n");
    });
}

/// A raw character of two bytes has the first in its high byte. A pair that is no character of the code page types
/// nothing, not a substitute, and so do two characters.
#[skuld::test]
fn a_raw_character_of_two_bytes_is_converted_as_a_pair() {
    assert_eq!(unit_of_raw(0x82A0, 932).unwrap(), Some(0x3042));
    assert_eq!(unit_of_raw(0x8120, 932).unwrap(), None);
    assert_eq!(unit_of_raw(0x4142, 437).unwrap(), None);
}

/// UTF-8 and GB18030 refuse a flag that the other code pages take.
#[skuld::test]
fn a_raw_character_is_converted_from_utf_8_and_gb18030() {
    assert_eq!(unit_of_raw(0x41, 65001).unwrap(), Some(0x41));
    assert_eq!(unit_of_raw(0xE1, 65001).unwrap(), None);
    assert_eq!(unit_of_raw(0xB0A1, 54936).unwrap(), Some(0x554A));
}

/// UTF-7 takes no flag, so a wrong character could not be told from a right one: the ask fails, naming the code page,
/// rather than leave a typed character out of the password.
#[skuld::test]
fn a_raw_character_of_a_code_page_that_takes_no_flag_is_an_error() {
    let e = unit_of_raw(0x41, 65000).unwrap_err();
    assert!(e.to_string().contains("code page, 65000: "), "{e}");
}

/// `<con` gives a program a console for its standard input, open for reading only, which cannot change the console's
/// mode. The prompt reads the console all the same, and puts its mode back.
#[skuld::test]
fn the_prompt_reads_with_a_read_only_stdin() {
    on_its_own_console("the_prompt_reads_with_a_read_only_stdin", || {
        let keys = open("CONIN$");
        let read_only = File::open("CONIN$").expect("open CONIN$ for reading");
        assert!(is_console(read_only.as_handle()), "precondition: a console");
        let as_it_is = mode(read_only.as_handle()).unwrap();
        assert!(
            set_mode(read_only.as_handle(), as_it_is).is_err(),
            "precondition: its mode cannot be changed"
        );

        let events = [
            press(0, u16::from(b'a')),
            press(VK_RETURN, 13),
            // Not read. It ends the ask of a reader that missed Enter, which would wait for good.
            ctrl_c(),
        ];
        let (answer, _) = asked_on(&keys, &read_only, &events);
        assert_eq!(answer.expect("an answer"), "a");
    });
}

/// The manager of a command that may ask asks on the console: Ctrl+C there stops the install of a real user's service
/// before anything is written.
#[skuld::test]
fn the_manager_of_a_command_that_may_ask_asks_on_the_console(#[fixture(scm_group)] _group: &Group) {
    on_its_own_console("the_manager_of_a_command_that_may_ask_asks_on_the_console", || {
        let account = account_name_of_sid(&process_user_sid()).expect("the account this test runs as has a name");
        // Any other account is asked for no password, and its install would write.
        let (_, account_type) = sid_for_account_name(&account, None).expect("the account's name resolves");
        assert_eq!(
            account_type, SidTypeUser,
            "precondition: this test runs as a user, not `{account}`"
        );
        let id = format!("goetia-test-console-{}", std::process::id());
        let program = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        let base = base_fields(&id, vec![program.clone()]);
        let spec = ServiceSpec::new(ServiceFields {
            common: DaemonFields {
                user: User::Name(account),
                ..base.common
            },
            ..base
        })
        .map(DaemonSpec::from)
        .unwrap();
        let (provider, _) = FakeProvider::new(command(&program), command(&program));
        let manager = crate::cli::manager(provider, Asking::Yes).unwrap();
        let keys = open("CONIN$");
        let (mut shown, screen) = pipe();
        queue(&keys, &[ctrl_c()]);

        let stopped = redirected(&keys, &screen, || manager.install(&spec, false));

        drop(screen);
        let mut text = String::new();
        shown.read_to_string(&mut text).expect("the prompt's text");
        let stopped = stopped.expect_err("an interrupted install");
        assert!(stopped.interrupted(), "{stopped:?}");
        assert!(text.contains(&format!("for `{id}`:")), "asked on stderr: {text}");
        let absent = manager.status(&spec.common().id).expect_err("nothing was installed");
        assert!(
            matches!(absent.cause(), crate::Error::NotInstalled { .. }),
            "{absent:?}"
        );
    });
}

/// mintty and MSYS terminals with their pseudo console off hand a program a pipe named `\msys-...-pty...`, which
/// `is_terminal` calls a terminal. The prompt reads the console, which gets no keys there: such a pipe is no
/// console.
#[skuld::test]
fn an_msys_pty_pipe_is_no_console() {
    static SERIAL: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        r"\\.\pipe\msys-goetia{}x{}-pty0-from-master",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    );
    let wide = wide_null(&name).unwrap();
    // SAFETY: `wide` is NUL-terminated; no security attributes. The handle is checked, then owned.
    let server = unsafe {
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
        server,
        INVALID_HANDLE_VALUE,
        "create {name}: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: a valid handle `CreateNamedPipeW` just returned and nothing else owns.
    let _server = unsafe { OwnedHandle::from_raw_handle(server) };
    let client = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&name)
        .unwrap_or_else(|e| panic!("open {name}: {e}"));

    assert!(client.is_terminal(), "std calls an MSYS pty pipe a terminal");
    assert!(!is_console(client.as_handle()));
}
