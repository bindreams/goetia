use std::sync::Mutex;

use super::Terminal;
use crate::backend::scm::manager::{PasswordPrompt, PasswordRequest};
use crate::error::Error;
use crate::spec::{DaemonKind, Id};

fn id(name: &str) -> Id {
    Id::try_from(name.to_string()).unwrap()
}

fn ask(prompt: &dyn PasswordPrompt, account: &str, daemon: &str) -> crate::Result<Option<String>> {
    let id = id(daemon);
    prompt.ask(&PasswordRequest {
        account,
        id: &id,
        kind: DaemonKind::Task,
    })
}

/// What the terminal was asked, and the answers it gives in order.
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

#[skuld::test]
fn without_a_terminal_nothing_is_asked() {
    let typed = Typed::default();
    let prompt = Terminal::with(false, |message: &str| typed.type_in(message));

    assert_eq!(ask(&prompt, "alice", "nightly").unwrap(), None);
    assert_eq!(typed.asked(), Vec::<String>::new());
}

#[skuld::test]
fn on_a_terminal_the_answer_is_the_password_and_the_prompt_names_the_account_and_the_daemon() {
    let typed = Typed::answering(vec![Ok("typed".to_owned())]);
    let prompt = Terminal::with(true, |message: &str| typed.type_in(message));

    assert_eq!(ask(&prompt, "alice", "nightly").unwrap().as_deref(), Some("typed"));
    assert_eq!(typed.asked(), ["Password of task account `alice` for `nightly`:"]);
}

/// One command asks once: a second write (an install's retry, `install --enable`, a second id) takes the
/// first answer, as it would take the variable's one value.
#[skuld::test]
fn a_command_asks_once() {
    let typed = Typed::answering(vec![Ok("typed".to_owned())]);
    let prompt = Terminal::with(true, |message: &str| typed.type_in(message));

    assert_eq!(ask(&prompt, "alice", "nightly").unwrap().as_deref(), Some("typed"));
    assert_eq!(ask(&prompt, "alice", "weekly").unwrap().as_deref(), Some("typed"));
    assert_eq!(typed.asked().len(), 1);
}

/// Ctrl+C or Esc at the prompt fails the write that asked, and every later one of the command, asking
/// nothing more.
#[skuld::test]
fn a_cancelled_prompt_fails_and_is_not_asked_again() {
    for cancel in [
        inquire::InquireError::OperationInterrupted,
        inquire::InquireError::OperationCanceled,
    ] {
        let typed = Typed::answering(vec![Err(cancel)]);
        let prompt = Terminal::with(true, |message: &str| typed.type_in(message));

        for daemon in ["nightly", "weekly"] {
            let err = ask(&prompt, "alice", daemon).unwrap_err();
            assert!(matches!(err, Error::Os { .. }), "{err:?}");
            assert_eq!(
                err.report().to_string(),
                "failed to ask for the password of task account `alice`: the prompt was cancelled"
            );
        }
        assert_eq!(typed.asked().len(), 1);
    }
}

/// A prompt that cannot reach a terminal (`--interactive` with none) fails with the terminal's error.
#[skuld::test]
fn a_prompt_without_a_terminal_fails_with_why() {
    let typed = Typed::answering(vec![Err(inquire::InquireError::NotTTY)]);
    let prompt = Terminal::with(true, |message: &str| typed.type_in(message));

    let err = ask(&prompt, "alice", "nightly").unwrap_err();
    assert_eq!(
        err.report().to_string(),
        "failed to ask for the password of task account `alice`: The input device is not a TTY"
    );
}

/// The account comes from the manifest or the registered task: what it holds is shown escaped.
#[skuld::test]
fn the_prompt_escapes_the_account() {
    let typed = Typed::answering(vec![Ok("typed".to_owned())]);
    let prompt = Terminal::with(true, |message: &str| typed.type_in(message));

    ask(&prompt, "ali\u{1b}[2Jce", "nightly").unwrap();
    let asked = typed.asked();
    assert!(!asked[0].contains('\u{1b}'), "{asked:?}");
}
