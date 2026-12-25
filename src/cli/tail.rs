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
            let header = if lines.is_empty() {
                format!("{} was emptied or removed during the start", the_log(path))
            } else {
                let file = file(path);
                format!("Last lines of {file}, which was emptied or replaced during the start:")
            };
            (header, lines)
        }
        Excerpt::File {
            path,
            lines,
            emptied: false,
        } => (gained(&file(path), &the_log(path), lines), lines),
        Excerpt::Journal { unit, lines } => (gained(&journal(unit), &the_journal(unit), lines), lines),
        Excerpt::NoLog(NoLog::NativeService { id }) => (format!("Goetia keeps no log of `{}`", escape(id)), &[]),
        Excerpt::NoLog(NoLog::BeforeProgram) => (
            "Launchd keeps no output of a launch whose program did not run".to_string(),
            &[],
        ),
        Excerpt::Unread { place, error } => {
            let place = match place {
                LogPlace::File(path) => the_log(path),
                LogPlace::Journal { unit } => the_journal(unit),
            };
            (format!("{place} could not be read: {}", error.report()), &[])
        }
    }
}

/// The header of `lines`, with `named` for the place in the middle of a sentence and `leading` at the start of one.
fn gained(named: &str, leading: &str, lines: &[Line]) -> String {
    if lines.is_empty() {
        format!("{leading} gained no lines during the start")
    } else {
        format!("Last lines of {named} since the start:")
    }
}

fn file(path: &Path) -> String {
    escape(&path.display().to_string())
}

fn journal(unit: &str) -> String {
    format!("the journal for `{}`", escape(unit))
}

fn the_log(path: &Path) -> String {
    format!("The log {}", file(path))
}

fn the_journal(unit: &str) -> String {
    format!("The journal for `{}`", escape(unit))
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
