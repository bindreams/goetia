//! What a daemon's logs gained during a start that failed, which the error of the start carries.

use std::path::PathBuf;

use crate::error::Error;

/// How many lines of each place are kept.
pub(crate) const TAIL_LINES: usize = 10;

/// How many bytes of a line are kept.
pub(crate) const LINE_BYTES: usize = 4096;

/// What each place that keeps a daemon's log gained during a start, in the order to show them.
#[derive(Debug, Default)]
pub struct LogTail(pub Vec<Excerpt>);

/// What one place gained during a start.
#[derive(Debug)]
pub enum Excerpt {
    /// The last lines the file at `path` gained, none if it gained none. `emptied` is whether what it held
    /// before the start is gone: it was found shorter, was another file, or was not there. `lines` are then read from its
    /// beginning.
    File {
        path: PathBuf,
        lines: Vec<Line>,
        emptied: bool,
    },
    /// The last lines systemd's journal gained by and about `unit`, none if it gained none.
    Journal { unit: String, lines: Vec<Line> },
    /// Nothing goetia reads keeps the daemon's log.
    NoLog(NoLog),
    /// `place` could not be read, before the start or after it.
    Unread { place: LogPlace, error: Box<Error> },
}

/// A place that keeps a daemon's log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogPlace {
    File(PathBuf),
    /// The entries of systemd's journal by and about `unit`.
    Journal {
        unit: String,
    },
}

/// Why there is no log to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoLog {
    /// The Windows service `id` is `protocol: native`: goetia is not between it and SCM.
    NativeService { id: String },
    /// launchd did not get as far as the daemon's program, and keeps no output of what it ran instead.
    BeforeProgram,
}

/// A line of a log, without its line end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Its first bytes, at most 4096, without the start of a UTF-8 character that does not fit whole.
    pub bytes: Vec<u8>,
    /// How many bytes follow `bytes`, where the line is longer.
    pub cut: Option<u64>,
}

impl Line {
    /// The line of `length` bytes that starts with `bytes`, which hold all of it or at least what is kept.
    pub(crate) fn new(mut bytes: Vec<u8>, length: u64) -> Line {
        bytes.truncate(LINE_BYTES);
        if (bytes.len() as u64) < length {
            bytes.truncate(whole_characters(&bytes));
        }
        let left_out = length - bytes.len() as u64;
        Line {
            bytes,
            cut: (left_out > 0).then_some(left_out),
        }
    }
}

/// How many of `bytes` are left without the UTF-8 character they end inside, if they do. Bytes that are no UTF-8 count
/// as they are.
fn whole_characters(bytes: &[u8]) -> usize {
    /// The most bytes a cut UTF-8 character can leave: 4 - 1.
    const MOST: usize = 3;
    let end = bytes.len();
    (end.saturating_sub(MOST)..end)
        .find(|start| {
            // No length: the bytes end before the character does.
            std::str::from_utf8(&bytes[*start..]).is_err_and(|e| e.valid_up_to() == 0 && e.error_len().is_none())
        })
        .unwrap_or(end)
}

/// `failed` with the log `read` gives, if it is a start that did not start; any other failure as it is, with nothing
/// read.
pub(crate) fn with_log(failed: Error, read: impl FnOnce() -> LogTail) -> Error {
    if !matches!(failed.cause(), Error::NotStarted { .. }) {
        return failed;
    }
    Error::WithLogTail {
        log: read(),
        failed: Box::new(failed),
    }
}

#[cfg(test)]
#[path = "log_tail_tests.rs"]
mod log_tail_tests;
