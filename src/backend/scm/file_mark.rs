//! What a log file gained during a start that failed: marked before the start is requested, read once it has failed.

use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};

use crate::backend::standby::Standby;
use crate::error::Error;
use crate::manager::budget::{Budget, Deadline};
use crate::manager::log_tail::{LINE_BYTES, TAIL_LINES};
use crate::manager::{Excerpt, Line, LogPlace};

/// A log open to be read.
#[derive(Debug)]
pub(crate) struct LogFile<Id> {
    pub(crate) file: File,
    /// Which file it is, whatever its name: another file at the same path has another.
    pub(crate) id: Id,
}

/// Opens the log at a path to read it; `None` where there is no file.
pub(crate) type OpenLog<Id> = fn(&Path) -> io::Result<Option<LogFile<Id>>>;

/// `read`'s answer, or `TimedOut` once `deadline` has passed. An open takes no time limit, so it runs on a thread, which
/// is left to end by itself when Windows gives up.
fn within<T: Send + 'static>(
    deadline: Deadline,
    read: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let ran_out = || io::Error::new(io::ErrorKind::TimedOut, "the wait ran out before the file was read");
    let Some(remaining) = deadline.remaining() else {
        return read();
    };
    if remaining.is_zero() {
        return Err(ran_out());
    }
    let (answer, answered) = mpsc::channel();
    let reader = Standby::new("goetia log read", move |()| {
        // Nobody listens once the deadline has passed.
        _ = answer.send(read());
    })?;
    // A thread that is gone has dropped `answer`, which the wait sees.
    _ = reader.hand(());
    answered.recv_timeout(remaining).unwrap_or_else(|e| {
        Err(match e {
            RecvTimeoutError::Timeout => ran_out(),
            RecvTimeoutError::Disconnected => {
                io::Error::other("the thread that reads the file ended without an answer")
            }
        })
    })
}

/// Where a log file ended before a start.
pub(crate) struct FileMark<Id> {
    path: PathBuf,
    open: OpenLog<Id>,
    /// `None` where there was no file.
    end: io::Result<Option<End<Id>>>,
}

/// Where one file ended.
struct End<Id> {
    id: Id,
    length: u64,
}

impl<Id: PartialEq + Send + 'static> FileMark<Id> {
    /// Reads where the file at `path` ends. A failure is kept for [`FileMark::since`].
    pub(crate) fn measure(path: PathBuf, open: OpenLog<Id>) -> FileMark<Id> {
        FileMark::measure_within(Budget::Unbounded.start(), path, open)
    }

    /// [`FileMark::measure`], or a mark that says that `deadline` passed first.
    pub(crate) fn measure_within(deadline: Deadline, path: PathBuf, open: OpenLog<Id>) -> FileMark<Id> {
        let measured = path.clone();
        let end = within(deadline, move || {
            open(&measured)?
                .map(|LogFile { file, id }| {
                    let length = file.metadata()?.len();
                    Ok(End { id, length })
                })
                .transpose()
        });
        FileMark { path, open, end }
    }

    /// The last lines the file gained since the mark.
    pub(crate) fn since(self) -> Excerpt {
        self.since_within(Budget::Unbounded.start())
    }

    /// [`FileMark::since`], unread where `deadline` passes first.
    pub(crate) fn since_within(self, deadline: Deadline) -> Excerpt {
        let FileMark { path, open, end } = self;
        let gained = end.and_then(|marked| {
            let path = path.clone();
            within(deadline, move || gained_since(marked, open(&path)?))
        });
        match gained {
            Ok((lines, emptied)) => Excerpt::File { path, lines, emptied },
            Err(e) => Excerpt::Unread {
                place: LogPlace::File(path),
                error: Box::new(Error::RawOs { os: e }),
            },
        }
    }
}

/// The last lines of `log` past `marked`, or of all of it where it is shorter than that or another file, which the flag
/// says. It says so of a file that is gone too.
fn gained_since<Id: PartialEq>(marked: Option<End<Id>>, log: Option<LogFile<Id>>) -> io::Result<(Vec<Line>, bool)> {
    let Some(LogFile { mut file, id }) = log else {
        return Ok((Vec::new(), marked.is_some()));
    };
    // Read once: what is written from here on is not of the start.
    let length = file.metadata()?.len();
    let (from, emptied) = match marked {
        None => (0, false),
        Some(end) if end.id == id && end.length <= length => (end.length, false),
        Some(_) => (0, true),
    };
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
#[path = "file_mark_tests.rs"]
mod file_mark_tests;
