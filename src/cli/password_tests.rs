use std::io::IsTerminal as _;
use std::os::windows::io::{AsHandle as _, FromRawHandle as _, OwnedHandle};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use inquire::validator::{ErrorMessage, Validation};
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE};

use super::{Terminal, is_console, message, prompt};
use crate::backend::scm::manager::{PasswordPrompt, PasswordRequest};
use crate::backend::scm::wide::wide_null;
use crate::cli::interactive::Asking;
use crate::error::{Error, PromptAbsence};
use crate::spec::{DaemonKind, Id};

fn id(name: &str) -> Id {
    Id::try_from(name.to_string()).unwrap()
}

fn ask(prompt: &dyn PasswordPrompt, account: &str, daemon: &str) -> crate::Result<String> {
    let id = id(daemon);
    prompt.ask(&PasswordRequest {
        account,
        id: &id,
        kind: DaemonKind::Task,
    })
}

/// The account this test runs as, by its bare name and qualified by its domain: two spellings of one account.
fn me() -> (String, String) {
    let name = std::env::var("USERNAME").expect("USERNAME names the account this test runs as");
    let domain = std::env::var("USERDOMAIN").expect("USERDOMAIN names the domain of the account this test runs as");
    let qualified = format!("{domain}\\{name}");
    (name, qualified)
}

/// An account other than [`me`] that every Windows machine has.
const SYSTEM: &str = "SYSTEM";

/// What the console was asked, and the answers it gives in order.
#[derive(Default)]
struct Typed {
    asked: Mutex<Vec<String>>,
    answers: Mutex<Vec<inquire::error::InquireResult<String>>>,
}

impl Typed {
    fn answering(answers: Vec<inquire::error::InquireResult<String>>) -> Self {
        Self {
            asked: Mutex::default(),
            answers: Mutex::new(answers),
        }
    }

    fn type_in(&self, message: &str) -> inquire::error::InquireResult<String> {
        self.asked.lock().unwrap().push(message.to_owned());
        self.answers.lock().unwrap().remove(0)
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

/// Without a console, or with `--no-interactive`, nothing is asked, and the password is required with why.
#[skuld::test]
fn without_asking_the_password_is_required_saying_why() {
    for absence in [PromptAbsence::Declined, PromptAbsence::NoConsole] {
        let typed = Typed::default();
        let prompt = Terminal::with(Asking::No(absence), |message: &str| typed.type_in(message));

        let err = ask(&prompt, "alice", "nightly").unwrap_err();
        assert!(
            matches!(&err, Error::PasswordRequired { account, kind: DaemonKind::Task, absence: a } if account == "alice" && *a == absence),
            "{err:?}"
        );
        assert_eq!(typed.asked(), Vec::<String>::new());
    }
}

#[skuld::test]
fn on_a_console_the_answer_is_the_password_and_the_prompt_names_the_account_and_the_daemon() {
    let (name, _) = me();
    let typed = Typed::answering(vec![Ok("typed".to_owned())]);
    let prompt = Terminal::with(Asking::Yes, |message: &str| typed.type_in(message));

    assert_eq!(ask(&prompt, &name, "nightly").unwrap(), "typed");
    assert_eq!(
        typed.asked(),
        [format!("Password of task account `{name}` for `nightly`:")]
    );
}

/// Each account is asked for its own password, once: a later ask for it (another daemon, the install's write
/// after its ask before the lock) takes its answer.
#[skuld::test]
fn each_account_is_asked_once_for_its_own_password() {
    let (name, _) = me();
    let typed = Typed::answering(vec![Ok("mine".to_owned()), Ok("system's".to_owned())]);
    let prompt = Terminal::with(Asking::Yes, |message: &str| typed.type_in(message));

    assert_eq!(ask(&prompt, &name, "nightly").unwrap(), "mine");
    assert_eq!(ask(&prompt, SYSTEM, "weekly").unwrap(), "system's");
    assert_eq!(ask(&prompt, &name, "weekly").unwrap(), "mine");
    assert_eq!(ask(&prompt, SYSTEM, "nightly").unwrap(), "system's");
    assert_eq!(typed.asked().len(), 2, "{:?}", typed.asked());
}

/// `alice` and `DOMAIN\alice` are one account: it is asked once.
#[skuld::test]
fn every_spelling_of_an_account_is_one_account() {
    let (name, qualified) = me();
    let typed = Typed::answering(vec![Ok("typed".to_owned())]);
    let prompt = Terminal::with(Asking::Yes, |message: &str| typed.type_in(message));

    assert_eq!(ask(&prompt, &name, "nightly").unwrap(), "typed");
    assert_eq!(ask(&prompt, &qualified, "weekly").unwrap(), "typed");
    assert_eq!(typed.asked().len(), 1, "{:?}", typed.asked());
}

/// An account that does not exist fails as its lookup does, and nothing is asked.
#[skuld::test]
fn an_account_that_does_not_exist_is_not_asked_for() {
    let typed = Typed::default();
    let prompt = Terminal::with(Asking::Yes, |message: &str| typed.type_in(message));

    let err = ask(&prompt, "goetia-no-such-account-7f3a", "nightly").unwrap_err();
    assert!(err.to_string().contains("goetia-no-such-account-7f3a"), "{err}");
    assert_eq!(typed.asked(), Vec::<String>::new());
}

/// Ctrl+C or Esc at the prompt fails the write that asked, and every later one for that account, asking
/// nothing more; another account is still asked.
#[skuld::test]
fn a_cancelled_prompt_fails_its_account_and_is_not_asked_again() {
    let (name, _) = me();
    for cancel in [
        inquire::InquireError::OperationInterrupted,
        inquire::InquireError::OperationCanceled,
    ] {
        let typed = Typed::answering(vec![Err(cancel), Ok("system's".to_owned())]);
        let prompt = Terminal::with(Asking::Yes, |message: &str| typed.type_in(message));

        for daemon in ["nightly", "weekly"] {
            let err = ask(&prompt, &name, daemon).unwrap_err();
            assert!(matches!(err, Error::Os { .. }), "{err:?}");
            assert_eq!(
                err.report().to_string(),
                format!("failed to ask for the password of task account `{name}`: the prompt was cancelled")
            );
        }
        assert_eq!(ask(&prompt, SYSTEM, "nightly").unwrap(), "system's");
        assert_eq!(typed.asked().len(), 2);
    }
}

/// A prompt that cannot reach the console fails with the console's error.
#[skuld::test]
fn a_prompt_without_a_console_fails_with_why() {
    let (name, _) = me();
    let typed = Typed::answering(vec![Err(inquire::InquireError::NotTTY)]);
    let prompt = Terminal::with(Asking::Yes, |message: &str| typed.type_in(message));

    let err = ask(&prompt, &name, "nightly").unwrap_err();
    assert_eq!(
        err.report().to_string(),
        format!("failed to ask for the password of task account `{name}`: The input device is not a TTY")
    );
}

/// The account comes from the manifest or the registered task: what it holds is shown escaped.
#[skuld::test]
fn the_prompt_escapes_the_account() {
    let id = id("nightly");
    let shown = message(&PasswordRequest {
        account: "ali\u{1b}[2Jce",
        id: &id,
        kind: DaemonKind::Task,
    });
    assert!(!shown.contains('\u{1b}'), "{shown:?}");
}

/// An empty line is refused and asked again, saying a password is required; any other is the answer.
#[skuld::test]
fn the_prompt_refuses_an_empty_answer() {
    let prompt = prompt("Password:");
    let judge = |answer: &str| -> Vec<Validation> {
        prompt
            .validators
            .iter()
            .map(|validator| validator.validate(answer).unwrap())
            .collect()
    };
    assert_eq!(
        judge(""),
        [Validation::Invalid(ErrorMessage::Custom(
            "a password is required".to_owned()
        ))]
    );
    assert_eq!(judge("x"), [Validation::Valid]);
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
