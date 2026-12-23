//! The line a password is typed on: what each key does, apart from the console the keys come from.

use std::io;

use crate::error::PromptError;

/// Shows `message` and returns the password typed after it. `read` gives the console's next UTF-16 unit, neither
/// echoed nor acted on by the console; `write` shows text where the person looks.
///
/// Enter submits; an empty line is refused and asked again. Backspace deletes a character (`Ctrl+Backspace` too).
/// Ctrl+C interrupts; Ctrl+D and Esc cancel. Every other control character is ignored, and so is half a surrogate pair.
/// Each character shows as a `*`. A failure of `read` or `write` fails the ask, except beside an interrupt.
/// However the ask ends, `write` is given the end of the line, so what is written next starts one.
pub(super) fn read_password(
    message: &str,
    mut read: impl FnMut() -> io::Result<u16>,
    mut write: impl FnMut(&str) -> io::Result<()>,
) -> Result<String, PromptError> {
    let mut password = String::new();
    let ended = read_lines(message, &mut read, &mut write, &mut password);
    let closed = show(&mut write, "\r\n");
    // A failed `closed` is dropped beside a failure or an interrupt: that is what the command reports.
    match ended? {
        End::Interrupted => Err(PromptError::Interrupted),
        End::Cancelled => closed.and(Err(PromptError::Cancelled)),
        End::Submitted => closed.map(|()| password),
    }
}

/// The key that ended a line.
enum End {
    Submitted,
    Cancelled,
    Interrupted,
}

/// Shows `message` and types a line into `password`, again while the line submitted is empty.
fn read_lines(
    message: &str,
    read: &mut impl FnMut() -> io::Result<u16>,
    write: &mut impl FnMut(&str) -> io::Result<()>,
    password: &mut String,
) -> Result<End, PromptError> {
    loop {
        show(write, &format!("{message} "))?;
        match read_line(read, write, password)? {
            End::Submitted if password.is_empty() => {
                // A stray Enter would register a daemon whose every logon fails. `GOETIA_SERVICE_PASSWORD` set to an
                // empty value gives the empty password.
                show(write, "\r\na password is required\r\n")?;
            }
            ended => return Ok(ended),
        }
    }
}

/// Types into `password` until a key ends the line.
fn read_line(
    read: &mut impl FnMut() -> io::Result<u16>,
    write: &mut impl FnMut(&str) -> io::Result<()>,
    password: &mut String,
) -> Result<End, PromptError> {
    // The first half of a surrogate pair: the console gives a pair in two reads.
    let mut half = None;
    loop {
        let unit = read().map_err(failed)?;
        let Some(Ok(typed)) = char::decode_utf16(half.into_iter().chain([unit])).last() else {
            half = Some(unit);
            continue;
        };
        half = None;
        match typed {
            '\r' => return Ok(End::Submitted),
            '\u{3}' => return Ok(End::Interrupted),
            '\u{4}' | '\u{1B}' => return Ok(End::Cancelled),
            '\u{8}' | '\u{7F}' => {
                if password.pop().is_some() {
                    // Does not go up a row: the stars above stay.
                    show(write, "\u{8} \u{8}")?;
                }
            }
            control if control.is_control() => {}
            typed => {
                password.push(typed);
                show(write, "*")?;
            }
        }
    }
}

fn show(write: &mut impl FnMut(&str) -> io::Result<()>, text: &str) -> Result<(), PromptError> {
    write(text).map_err(failed)
}

pub(super) fn failed(cause: io::Error) -> PromptError {
    PromptError::Failed(Box::new(cause))
}

#[cfg(test)]
#[path = "password_line_tests.rs"]
mod password_line_tests;
