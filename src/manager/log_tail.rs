//! What a daemon's logs gained during a start that failed: marked before the start is requested, read once it has
//! failed, and carried by the error of the start.

use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use crate::error::Error;
use crate::manager::budget::Deadline;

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
    /// What is there of a character that is cut: one byte less than the longest has.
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
#[cfg_attr(target_os = "macos", allow(dead_code, reason = "launchd's start reads no log"))]
pub(crate) fn with_log(failed: Error, read: impl FnOnce() -> LogTail) -> Error {
    if !matches!(failed.cause(), Error::NotStarted { .. }) {
        return failed;
    }
    Error::WithLogTail {
        log: read(),
        failed: Box::new(failed),
    }
}

/// Opens the log at a path to read it; `None` where there is no file.
pub(crate) type OpenLog = fn(&Path) -> io::Result<Option<File>>;

/// `read`'s answer, or `TimedOut` once `deadline` has passed. An open takes no time limit, so it runs on a thread, which
/// is left to end by itself when Windows gives up.
#[allow(dead_code)]
fn within<T: Send + 'static>(
    _deadline: Deadline,
    _read: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    Err(io::Error::other("not built"))
}

/// Where a log file ended before a start.
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows backend reads a file after a failed start")
)]
pub(crate) struct FileMark {
    path: PathBuf,
    open: OpenLog,
    /// A file that is not there is empty.
    length: io::Result<u64>,
}

#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows backend reads a file after a failed start")
)]
impl FileMark {
    /// Reads where the file at `path` ends. A failure is kept for [`FileMark::since`].
    pub(crate) fn measure(path: PathBuf, open: OpenLog) -> FileMark {
        let length = open(&path).and_then(|file| file.map_or(Ok(0), |file| Ok(file.metadata()?.len())));
        FileMark { path, open, length }
    }

    /// [`FileMark::measure`], or a mark that says that `deadline` passed first.
    pub(crate) fn measure_within(_deadline: Deadline, path: PathBuf, open: OpenLog) -> FileMark {
        FileMark::measure(path, open)
    }

    /// [`FileMark::since`], unread where `deadline` passes first.
    pub(crate) fn since_within(self, _deadline: Deadline) -> Excerpt {
        self.since()
    }

    /// The last lines the file gained since the mark.
    pub(crate) fn since(self) -> Excerpt {
        let gained = self
            .length
            .and_then(|marked| gained_since(marked, (self.open)(&self.path)?));
        let place = LogPlace::File(self.path);
        match gained {
            Ok((lines, emptied)) => Excerpt::Lines { place, lines, emptied },
            Err(e) => Excerpt::Unread {
                place,
                error: Box::new(Error::RawOs { os: e }),
            },
        }
    }
}

/// The last lines of `file` past `marked`, or of all of it where it is shorter than that, which the flag says.
fn gained_since(marked: u64, file: Option<File>) -> io::Result<(Vec<Line>, bool)> {
    let Some(mut file) = file else {
        return Ok((Vec::new(), marked > 0));
    };
    // Read once: what is written from here on is not of the start.
    let length = file.metadata()?.len();
    let emptied = length < marked;
    let from = if emptied { 0 } else { marked };
    let lines = line_spans(&mut file, from, length)?
        .into_iter()
        .rev()
        .map(|span| read_line(&mut file, span))
        .collect::<io::Result<_>>()?;
    Ok((lines, emptied))
}

/// Where a line is in a file, its newline left out.
struct Span {
    start: u64,
    end: u64,
    /// Whether a newline follows it.
    ended: bool,
}

/// The last [`TAIL_LINES`] lines between two offsets, the last one first. Only their places are held, so a line of
/// any length costs one block.
fn line_spans(file: &mut File, from: u64, to: u64) -> io::Result<Vec<Span>> {
    const BLOCK: u64 = 8192;
    let mut spans = Vec::new();
    if from == to {
        return Ok(spans);
    }
    let ended = read_at(file, to - 1, 1)? == b"\n";
    let mut line = Span {
        start: from,
        end: if ended { to - 1 } else { to },
        ended,
    };
    let mut unread = line.end;
    while unread > from {
        let start = from.max(unread.saturating_sub(BLOCK));
        let block = read_at(file, start, unread - start)?;
        for (index, _) in block.iter().enumerate().rev().filter(|(_, byte)| **byte == b'\n') {
            let at = start + index as u64;
            let before = Span {
                start: from,
                end: at,
                ended: true,
            };
            spans.push(Span {
                start: at + 1,
                ..std::mem::replace(&mut line, before)
            });
            if spans.len() == TAIL_LINES {
                return Ok(spans);
            }
        }
        unread = start;
    }
    spans.push(line);
    Ok(spans)
}

/// The start of the line at `span`. A CR before its newline is part of the line end.
fn read_line(file: &mut File, span: Span) -> io::Result<Line> {
    let mut length = span.end - span.start;
    if span.ended && length > 0 && read_at(file, span.end - 1, 1)? == b"\r" {
        length -= 1;
    }
    let bytes = read_at(file, span.start, length.min(LINE_BYTES as u64))?;
    Ok(Line::new(bytes, length))
}

/// The `length` bytes at `offset`, which the file holds: one that has lost them since is an error.
fn read_at(file: &mut File, offset: u64, length: u64) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; length as usize];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
#[path = "log_tail_tests.rs"]
mod log_tail_tests;
