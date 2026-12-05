//! The password prompt the CLI hands the Windows manager ([`Scm::with_password_prompt`]).
//!
//! [`Scm::with_password_prompt`]: crate::backend::scm::manager::Scm::with_password_prompt

use std::io::{self, IsTerminal as _};
use std::os::windows::io::{AsHandle as _, AsRawHandle as _, BorrowedHandle};

use inquire::error::{InquireError, InquireResult};
use windows_sys::Win32::System::Console::GetConsoleMode;

use super::interactive::Console;
use crate::backend::scm::manager::{PasswordPrompt, PasswordRequest};
use crate::error::{Error, Result, escape};

/// What the command has to ask on ([`Console::of`]).
pub(crate) fn console() -> Console {
    Console::of(is_console(io::stdin().as_handle()), io::stderr().is_terminal())
}

/// Whether `handle` is a console. Not `is_terminal`, which also says yes for the pipe a mintty or MSYS terminal
/// hands a program when its pseudo console is off: the prompt reads the console, which gets no keys there.
fn is_console(handle: BorrowedHandle<'_>) -> bool {
    let mut mode = 0;
    // SAFETY: `handle` is open for the call; `mode` is a valid out-pointer.
    unsafe { GetConsoleMode(handle.as_raw_handle(), &mut mode) != 0 }
}

/// Asks on the console. `type_in` shows the prompt and reads the line.
pub(crate) struct Terminal<T> {
    type_in: T,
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
        Self { type_in }
    }
}

impl<T: Fn(&str) -> InquireResult<String> + Send + Sync> PasswordPrompt for Terminal<T> {
    fn ask(&self, request: &PasswordRequest<'_>) -> Result<String> {
        let (account, kind) = (request.account.to_owned(), request.kind);
        match (self.type_in)(&message(request)) {
            Ok(password) => Ok(password),
            Err(InquireError::OperationInterrupted) => Err(Error::PromptInterrupted { account, kind }),
            Err(InquireError::OperationCanceled) => Err(Error::PromptCancelled { account, kind }),
            Err(InquireError::IO(e)) => Err(Error::PromptFailed {
                account,
                kind,
                source: Box::new(e),
            }),
            Err(other) => Err(Error::PromptFailed {
                account,
                kind,
                source: Box::new(other),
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

/// Shows `message` on stderr and reads a line from the console.
fn type_in(message: &str) -> InquireResult<String> {
    prompt(message).prompt()
}

/// The prompt [`type_in`] shows: one `*` per character typed, and an empty line refused, asking again: a stray
/// Enter would register a daemon whose every logon fails. `GOETIA_SERVICE_PASSWORD` set to an empty value gives the
/// empty password.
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
