//! The block under a start that did not start: what the daemon's logs gained during it.

use std::path::Path;

use crate::error::escape;
use crate::manager::{Excerpt, Line, LogPlace, LogTail, NoLog};
use crate::message::Message;

/// Puts `log` under `message`, a place after another: a header and its lines, indented under it, or one line where
/// there are none to show.
pub(crate) fn push_log_tail(message: &mut Message, log: &LogTail) {
    for excerpt in &log.0 {
        let (header, lines) = block(excerpt);
        message.push_line(1, &header);
        for line in lines {
            message.push_line(2, &shown(line));
        }
    }
}

/// `excerpt`'s header, and the lines under it. The names in the header are escaped here: the message keeps the layout
/// of what it is given, and a line feed in a path is no layout.
fn block(excerpt: &Excerpt) -> (String, &[Line]) {
    match excerpt {
        Excerpt::File {
            path,
            lines,
            emptied: true,
        } => {
            let file = file(path);
            let header = if lines.is_empty() {
                format!("{file} was emptied or removed during the start")
            } else {
                format!("last lines of {file}, which was emptied or replaced during the start:")
            };
            (header, lines)
        }
        Excerpt::File {
            path,
            lines,
            emptied: false,
        } => (gained(&file(path), lines), lines),
        Excerpt::Journal { unit, lines } => (gained(&journal(unit), lines), lines),
        Excerpt::NoLog(NoLog::NativeService { id }) => (format!("goetia keeps no log of `{}`", escape(id)), &[]),
        Excerpt::NoLog(NoLog::BeforeProgram) => (
            "launchd keeps no output of a launch whose program did not run".to_string(),
            &[],
        ),
        Excerpt::Unread { place, error } => {
            let place = match place {
                LogPlace::File(path) => file(path),
                LogPlace::Journal { unit } => journal(unit),
            };
            (format!("{place} could not be read: {}", error.report()), &[])
        }
    }
}

fn gained(place: &str, lines: &[Line]) -> String {
    if lines.is_empty() {
        format!("{place} gained no lines during the start")
    } else {
        format!("last lines of {place} since the start:")
    }
}

fn file(path: &Path) -> String {
    escape(&path.display().to_string())
}

fn journal(unit: &str) -> String {
    format!("the journal for {}", escape(unit))
}

fn shown(line: &Line) -> String {
    let text = String::from_utf8_lossy(&line.bytes);
    match line.cut {
        Some(left_out) => format!("{text}... ({left_out} more bytes)"),
        None => text.into_owned(),
    }
}

#[cfg(test)]
#[path = "tail_tests.rs"]
mod tail_tests;
