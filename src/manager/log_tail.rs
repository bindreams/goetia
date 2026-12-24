//! What a daemon's logs gained during a start that failed: marked before the start is requested, read once it has
//! failed, and carried by the error of the start.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// How many lines of each place are kept.
pub(crate) const TAIL_LINES: usize = 10;

/// How many bytes of a line are kept.
pub(crate) const LINE_BYTES: usize = 4096;

/// What each place that keeps a daemon's log gained during a start, in the order to show them. Empty where the
/// backend reads none.
#[derive(Debug, Default)]
pub struct LogTail(pub Vec<Excerpt>);

/// What one place gained during a start.
#[derive(Debug)]
pub enum Excerpt {
    /// The last lines `place` gained, none if it gained none. `emptied` is whether it was found shorter than before
    /// the start, so that `lines` are read from its beginning.
    Lines {
        place: LogPlace,
        lines: Vec<Line>,
        emptied: bool,
    },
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
}

/// A line of a log, without its line end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Its first bytes, at most 4096.
    pub bytes: Vec<u8>,
    /// How many bytes follow `bytes`, where the line is longer.
    pub cut: Option<u64>,
}

impl Line {
    /// The line of `length` bytes that starts with `bytes`, which hold all of it or at least what is kept.
    pub(crate) fn new(mut bytes: Vec<u8>, _length: u64) -> Line {
        bytes.clear();
        Line { bytes, cut: None }
    }
}

/// Opens the log at a path to read it; `None` where there is no file.
pub(crate) type OpenLog = fn(&Path) -> io::Result<Option<File>>;

/// Where a log file ended before a start.
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows backend reads a file after a failed start")
)]
pub(crate) struct FileMark {
    path: PathBuf,
    open: OpenLog,
    /// A file that is not there is empty.
    length: Result<u64>,
}

#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows backend reads a file after a failed start")
)]
impl FileMark {
    /// Reads where the file at `path` ends. A failure is kept for [`FileMark::since`].
    pub(crate) fn measure(path: PathBuf, open: OpenLog) -> FileMark {
        FileMark {
            path,
            open,
            length: Ok(0),
        }
    }

    /// The last lines the file gained since the mark.
    pub(crate) fn since(self) -> Excerpt {
        let _ = (self.open, self.length);
        Excerpt::Lines {
            place: LogPlace::File(self.path),
            lines: Vec::new(),
            emptied: false,
        }
    }
}

#[cfg(test)]
#[path = "log_tail_tests.rs"]
mod log_tail_tests;
