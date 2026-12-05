//! The password prompt the CLI hands the Windows manager ([`Scm::with_password_prompt`]).
//!
//! [`Scm::with_password_prompt`]: crate::backend::scm::manager::Scm::with_password_prompt

use std::collections::HashMap;
use std::io::{self, IsTerminal as _};
use std::os::windows::io::{AsHandle as _, AsRawHandle as _, BorrowedHandle};
use std::sync::{Arc, Mutex};

use inquire::error::{InquireError, InquireResult};
use windows_sys::Win32::System::Console::GetConsoleMode;

use crate::backend::scm::manager::{PasswordPrompt, PasswordRequest};
use crate::error::{Error, PromptAbsence, Result, SharedError, escape};

/// Whether the command has a console to ask on: stdin is a console, which the prompt reads its keys from, and
/// stderr a terminal, where it is drawn.
pub(crate) fn console() -> bool {
    is_console(io::stdin().as_handle()) && io::stderr().is_terminal()
}

/// Whether `handle` is a console. Not `is_terminal`, which also says yes for the pipe a mintty or MSYS terminal
/// hands a program when its pseudo console is off: the prompt reads the console, which gets no keys there.
fn is_console(handle: BorrowedHandle<'_>) -> bool {
    let mut mode = 0;
    // SAFETY: `handle` is open for the call; `mode` is a valid out-pointer.
    unsafe { GetConsoleMode(handle.as_raw_handle(), &mut mode) != 0 }
}

/// Asks on the console, once per account: a later ask for the same account takes the first answer, and after a
/// failed prompt fails the same way without asking again. Accounts are told apart by the SID the request carries,
/// so every spelling of one is one account. `type_in` shows the prompt and reads the line.
pub(crate) struct Terminal<T> {
    type_in: T,
    /// Each account's first ask, by SID.
    asked: Mutex<HashMap<Vec<u8>, Asked>>,
}

/// How an account's first ask went.
#[derive(Clone)]
enum Asked {
    Answer(String),
    /// Ctrl+C or Esc.
    Cancelled,
    /// The prompt found no console to ask on.
    NoConsole,
    /// The prompt failed otherwise, with this cause.
    Failed(SharedError),
}

impl Terminal<fn(&str) -> InquireResult<String>> {
    /// The prompt of a command that asks on the console.
    pub(crate) fn new() -> Self {
        Self::with(type_in)
    }
}

impl<T> Terminal<T> {
    /// As [`Terminal::new`], with `type_in` in place of the console.
    pub(crate) fn with(type_in: T) -> Self {
        Self {
            type_in,
            asked: Mutex::default(),
        }
    }
}

impl<T: Fn(&str) -> InquireResult<String> + Send + Sync> PasswordPrompt for Terminal<T> {
    fn ask(&self, request: &PasswordRequest<'_>) -> Result<String> {
        // Held across the prompt, so that a second ask waits for the first.
        let mut asked = self.asked.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let asked = asked
            .entry(request.sid.to_vec())
            .or_insert_with(|| outcome((self.type_in)(&message(request))))
            .clone();
        let (account, kind) = (request.account.to_owned(), request.kind);
        match asked {
            Asked::Answer(password) => Ok(password),
            Asked::Cancelled => Err(Error::PromptCancelled { account, kind }),
            Asked::NoConsole => Err(Error::PasswordRequired {
                account,
                kind,
                absence: PromptAbsence::NoConsole,
            }),
            Asked::Failed(cause) => Err(Error::Os {
                what: format!("ask for the password of {kind} account `{account}`"),
                path: None,
                source: Box::new(cause),
            }),
        }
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

/// How the prompt's `typed` answer went.
fn outcome(typed: InquireResult<String>) -> Asked {
    match typed {
        Ok(password) => Asked::Answer(password),
        Err(InquireError::OperationInterrupted | InquireError::OperationCanceled) => Asked::Cancelled,
        Err(InquireError::NotTTY) => Asked::NoConsole,
        Err(InquireError::IO(e)) => Asked::Failed(Arc::new(e)),
        Err(other) => Asked::Failed(Arc::new(other)),
    }
}

/// Shows `message` on stderr and reads a line from the console.
fn type_in(message: &str) -> InquireResult<String> {
    prompt(message).prompt()
}

/// The prompt [`type_in`] shows: one `*` per character typed, and an empty line refused, asking again: a stray
/// Enter would register a daemon whose every logon fails. `GOETIA_SERVICE_PASSWORD` set to an empty value gives the
/// empty password, which cmd and Windows PowerShell 5.1 cannot set (the README says what can).
fn prompt(message: &str) -> inquire::Password<'_> {
    inquire::Password::new(message)
        .with_display_mode(inquire::PasswordDisplayMode::Masked)
        .with_validator(inquire::validator::ValueRequiredValidator::new(
            "a password is required",
        ))
        .without_confirmation()
}

#[cfg(test)]
#[path = "password_tests.rs"]
mod password_tests;
