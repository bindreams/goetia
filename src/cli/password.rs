//! The password prompt the CLI hands the Windows manager ([`Scm::with_password_prompt`]).
//!
//! [`Scm::with_password_prompt`]: crate::backend::scm::manager::Scm::with_password_prompt

use std::collections::HashMap;
use std::io::{self, IsTerminal as _};
use std::os::windows::io::{AsHandle as _, AsRawHandle as _, BorrowedHandle};
use std::sync::Mutex;

use inquire::error::{InquireError, InquireResult};
use windows_sys::Win32::System::Console::GetConsoleMode;

use super::interactive::Asking;
use crate::backend::scm::manager::{PasswordPrompt, PasswordRequest, sid_for_account_name};
use crate::error::{Error, PromptAbsence, Result, escape};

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

/// Asks on the console as `asking` says, once per account: a later ask for the same account (an install's ask
/// before its lock and its writes, `install --enable`, another daemon of the account) takes the first answer,
/// and after a failed prompt fails the same way without asking again. Accounts are told apart by SID, so every
/// spelling of one is one account. `type_in` shows the prompt and reads the line.
pub(crate) struct Terminal<T> {
    asking: Asking,
    type_in: T,
    /// Each account's first ask, by SID.
    asked: Mutex<HashMap<Vec<u8>, Asked>>,
}

enum Asked {
    Answer(String),
    /// The prompt failed: the error's kind and text, to fail every later ask alike.
    Failed(io::ErrorKind, String),
}

impl Terminal<fn(&str) -> InquireResult<String>> {
    /// The prompt of a command that asks as `asking` says.
    pub(crate) fn new(asking: Asking) -> Self {
        Self::with(asking, type_in)
    }
}

impl<T> Terminal<T> {
    /// As [`Terminal::new`], with `type_in` in place of the console.
    pub(crate) fn with(asking: Asking, type_in: T) -> Self {
        Self {
            asking,
            type_in,
            asked: Mutex::default(),
        }
    }
}

impl<T: Fn(&str) -> InquireResult<String> + Send + Sync> PasswordPrompt for Terminal<T> {
    fn absence(&self) -> Option<PromptAbsence> {
        match self.asking {
            Asking::Yes => None,
            Asking::No(absence) => Some(absence),
        }
    }

    fn ask(&self, request: &PasswordRequest<'_>) -> Result<String> {
        debug_assert!(self.absence().is_none(), "a prompt that cannot ask was asked");
        let (sid, _) = sid_for_account_name(request.account, None)?;
        // Held across the prompt, so that a second ask waits for the first.
        let mut asked = self.asked.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let asked = asked
            .entry(sid)
            .or_insert_with(|| match (self.type_in)(&message(request)) {
                Ok(password) => Asked::Answer(password),
                Err(e) => {
                    let e = failure(e);
                    Asked::Failed(e.kind(), e.to_string())
                }
            });
        match asked {
            Asked::Answer(password) => Ok(password.clone()),
            Asked::Failed(kind, text) => Err(Error::os(
                format!("ask for the password of {} account `{}`", request.kind, request.account),
                io::Error::new(*kind, text.clone()),
            )),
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

/// Why the prompt gave no password, as an I/O error: Ctrl+C and Esc cancel it.
fn failure(e: InquireError) -> io::Error {
    match e {
        InquireError::OperationInterrupted | InquireError::OperationCanceled => {
            io::Error::new(io::ErrorKind::Interrupted, "the prompt was cancelled")
        }
        InquireError::IO(e) => e,
        other => io::Error::other(other.to_string()),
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
