//! The password prompt the CLI hands the Windows manager ([`Scm::with_password_prompt`]).
//!
//! [`Scm::with_password_prompt`]: crate::backend::scm::manager::Scm::with_password_prompt

use std::io;
use std::sync::Mutex;

use inquire::error::{InquireError, InquireResult};

use crate::backend::scm::manager::{PasswordPrompt, PasswordRequest};
use crate::error::{Error, Result, escape};

/// Asks on the terminal when the command is interactive, once per command: a later write (an install's
/// retry, `install --enable`, another id) takes the first answer, as it would take the variable's one
/// value, and after a failed prompt fails the same way without asking again. `type_in` shows the prompt
/// and reads the line.
pub(crate) struct Terminal<T> {
    interactive: bool,
    type_in: T,
    /// The first ask's outcome.
    asked: Mutex<Option<Asked>>,
}

enum Asked {
    Answer(String),
    /// The prompt failed: the error's kind and text, to fail every later ask alike.
    Failed(io::ErrorKind, String),
}

impl Terminal<fn(&str) -> InquireResult<String>> {
    /// The prompt of a command that `interactive` says may ask.
    pub(crate) fn new(interactive: bool) -> Self {
        Self::with(interactive, type_in)
    }
}

impl<T> Terminal<T> {
    /// As [`Terminal::new`], with `type_in` in place of the terminal.
    pub(crate) fn with(interactive: bool, type_in: T) -> Self {
        Self {
            interactive,
            type_in,
            asked: Mutex::new(None),
        }
    }
}

impl<T: Fn(&str) -> InquireResult<String> + Send + Sync> PasswordPrompt for Terminal<T> {
    fn ask(&self, request: &PasswordRequest<'_>) -> Result<Option<String>> {
        if !self.interactive {
            return Ok(None);
        }
        // Held across the prompt, so that a second ask waits for the first.
        let mut asked = self.asked.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let asked = asked.get_or_insert_with(|| {
            let message = format!(
                "Password of {} account `{}` for `{}`:",
                request.kind,
                escape(request.account),
                escape(request.id.as_str()),
            );
            match (self.type_in)(&message) {
                Ok(password) => Asked::Answer(password),
                Err(e) => {
                    let e = failure(e);
                    Asked::Failed(e.kind(), e.to_string())
                }
            }
        });
        match asked {
            Asked::Answer(password) => Ok(Some(password.clone())),
            Asked::Failed(kind, text) => Err(Error::os(
                format!("ask for the password of {} account `{}`", request.kind, request.account),
                io::Error::new(*kind, text.clone()),
            )),
        }
    }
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

/// Shows `message` on stderr and reads a line, drawing one `*` per character typed. Enter on an empty line
/// answers the empty password.
fn type_in(message: &str) -> InquireResult<String> {
    inquire::Password::new(message)
        .with_display_mode(inquire::PasswordDisplayMode::Masked)
        .without_confirmation()
        .prompt()
}

#[cfg(test)]
#[path = "password_tests.rs"]
mod password_tests;
