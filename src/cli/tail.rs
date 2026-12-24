//! The block under a start that did not start: what the daemon's logs gained during it.

use std::io::Write as _;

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
        Excerpt::Lines {
            place,
            lines,
            emptied: true,
        } if lines.is_empty() => {
            format!("{} was emptied or removed during the start\n", named(place))
        }
        Excerpt::Lines { place, lines, .. } if lines.is_empty() => {
            format!("{} gained no lines during the start\n", named(place))
        }
        Excerpt::Lines { place, lines, emptied } => {
            let when = if *emptied {
                ", which was emptied or replaced during the start"
            } else {
                " since the start"
            };
            let lines: String = lines.iter().map(indented).collect();
            format!("last lines of {}{when}:\n{lines}", named(place))
        }
        Excerpt::NoLog(NoLog::NativeService { id }) => format!("goetia keeps no log of `{}`\n", escape(id)),
        Excerpt::Unread { place, error } => {
            format!("{} could not be read: {}\n", named(place), error.report())
        }
    }
}

fn named(place: &LogPlace) -> String {
    match place {
        LogPlace::File(path) => escape(&path.display().to_string()),
        LogPlace::Journal { unit } => format!("the journal for {}", escape(unit)),
    }
}

fn indented(line: &Line) -> String {
    let text = String::from_utf8_lossy(&line.bytes);
    match line.cut {
        Some(left_out) => format!("    {text}... ({left_out} more bytes)\n"),
        None => format!("    {text}\n"),
    }
}

#[cfg(test)]
#[path = "tail_tests.rs"]
mod tail_tests;
