//! The block under a start that did not start: what the daemon's logs gained during it.

use std::io::Write as _;

use crate::error::{EscapedStream, escape};
use crate::manager::{Excerpt, Line, LogPlace, LogTail, NoLog};

/// Prints `log` to `err`, a place after another: a header and its lines, indented, or one line where there are none
/// to show. The lines are the daemon's text, so nothing of the block is styled.
pub(crate) fn print_log_tail(err: &mut EscapedStream<'_>, log: &LogTail) {
    let _ = (err, log);
}

#[cfg(test)]
#[path = "tail_tests.rs"]
mod tail_tests;
