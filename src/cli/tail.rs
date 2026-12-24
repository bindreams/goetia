//! The block under a start that did not start: what the daemon's logs gained during it.

use std::io::Write as _;
use std::path::Path;

use crate::error::{EscapedStream, escape};
use crate::manager::{Excerpt, Line, LogPlace, LogTail, NoLog};

/// Prints `log` to `err`, a place after another: a header and its lines, indented, or one line where there are none
/// to show. The lines are the daemon's text, so nothing of the block is styled.
pub(crate) fn print_log_tail(err: &mut EscapedStream<'_>, log: &LogTail) {
    for excerpt in &log.0 {
        let _ = err.write_all(block(excerpt).as_bytes());
    }
}

/// `excerpt`'s part of the block. The names in it are escaped here: `err` keeps the layout of what it is given, and a
/// line feed in a path is no layout.
fn block(excerpt: &Excerpt) -> String {
    match excerpt {
        Excerpt::File {
            path,
            lines,
            emptied: true,
        } => {
            let file = file(path);
            if lines.is_empty() {
                format!("{file} was emptied or removed during the start\n")
            } else {
                format!(
                    "last lines of {file}, which was emptied or replaced during the start:\n{}",
                    indented(lines)
                )
            }
        }
        Excerpt::File {
            path,
            lines,
            emptied: false,
        } => gained(&file(path), lines),
        Excerpt::Journal { unit, lines } => gained(&journal(unit), lines),
        Excerpt::NoLog(NoLog::NativeService { id }) => format!("goetia keeps no log of `{}`\n", escape(id)),
        Excerpt::NoLog(NoLog::BeforeProgram) => {
            "launchd keeps no output of a launch whose program did not run\n".to_string()
        }
        Excerpt::Unread { place, error } => {
            let place = match place {
                LogPlace::File(path) => file(path),
                LogPlace::Journal { unit } => journal(unit),
            };
            format!("{place} could not be read: {}\n", error.report())
        }
    }
}

fn gained(place: &str, lines: &[Line]) -> String {
    if lines.is_empty() {
        format!("{place} gained no lines during the start\n")
    } else {
        format!("last lines of {place} since the start:\n{}", indented(lines))
    }
}

fn file(path: &Path) -> String {
    escape(&path.display().to_string())
}

fn journal(unit: &str) -> String {
    format!("the journal for {}", escape(unit))
}

fn indented(lines: &[Line]) -> String {
    lines.iter().map(indented_line).collect()
}

fn indented_line(line: &Line) -> String {
    let text = String::from_utf8_lossy(&line.bytes);
    match line.cut {
        Some(left_out) => format!("    {text}... ({left_out} more bytes)\n"),
        None => format!("    {text}\n"),
    }
}

#[cfg(test)]
#[path = "tail_tests.rs"]
mod tail_tests;
