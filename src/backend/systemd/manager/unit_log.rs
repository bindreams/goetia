//! What a unit's journal gained during a start: marked before the start is requested, read once it has failed.

use std::collections::VecDeque;

use super::journal::{Cursor, Entry, Journal, Match, Scope};
use super::{UnitKind, unit_name};
use crate::backend::bounded::Reservation;
use crate::error::{Error, Result};
use crate::manager::budget::Deadline;
use crate::manager::log_tail::{LINE_BYTES, TAIL_LINES};
use crate::manager::{Excerpt, Line, LogPlace};

/// Where the journal ended before a start of a unit.
pub(crate) struct UnitLogMark {
    unit: String,
    /// `None` for a journal that had no entry.
    end: Result<Option<Cursor>>,
}

impl UnitLogMark {
    /// Reads where the journal ends, for a start of `id`'s service. Synced first: what was written before the start and
    /// not yet stored would be after the cursor.
    pub(super) fn read(journal: &dyn Journal, id: &str, deadline: Deadline) -> UnitLogMark {
        UnitLogMark {
            unit: unit_name(id, UnitKind::Service),
            end: journal.sync(deadline).and_then(|()| journal.tail(&[], deadline)),
        }
    }

    /// The last lines the journal gained of the unit since.
    pub(super) fn since(self, journal: &dyn Journal, deadline: Deadline) -> Excerpt {
        let gained = self
            .end
            .and_then(|end| last_lines(journal, &self.unit, end.as_ref(), deadline));
        let place = LogPlace::Journal { unit: self.unit };
        match gained {
            Ok(lines) => Excerpt::Lines {
                place,
                lines,
                emptied: false,
            },
            Err(e) => Excerpt::Unread {
                place,
                error: Box::new(e),
            },
        }
    }
}

/// The last lines of the entries of `unit` after `end`. Every one is read and the last few held: `journalctl -n` with a
/// cursor gives the first ones after it.
fn last_lines(journal: &dyn Journal, unit: &str, end: Option<&Cursor>, deadline: Deadline) -> Result<Vec<Line>> {
    journal.sync(deadline)?;
    let mut draws = Reservation::make(0, 1).map_err(|e| Error::os("make a file for `journalctl`'s diagnostics", e))?;
    // A unit that runs as an account writes to that account's journal.
    let mut entries = journal.read_after(Scope::Output, &[Match::of_unit(unit)], end, deadline, &mut draws)?;
    let mut lines = VecDeque::new();
    while let Some(entry) = entries.next()? {
        for line in lines_of(&entry) {
            if lines.len() == TAIL_LINES {
                lines.pop_front();
            }
            lines.push_back(line);
        }
    }
    Ok(lines.into())
}

/// An entry as `journalctl` shows it without its time and host: who wrote it, then the message, which can be several
/// lines. An entry with no message is none.
fn lines_of(entry: &Entry) -> impl Iterator<Item = Line> {
    let text = entry.bytes("MESSAGE").map(|message| {
        let field = |names: [&str; 2]| names.into_iter().find_map(|name| entry.bytes(name));
        let mut text = field(["SYSLOG_IDENTIFIER", "_COMM"]).unwrap_or(b"unknown").to_vec();
        if let Some(pid) = field(["_PID", "SYSLOG_PID"]) {
            text.extend([b"[", pid, b"]"].concat());
        }
        text.extend(b": ");
        text.extend(message);
        text
    });
    let lines: Vec<Line> = text
        .iter()
        .flat_map(|text| text.split(|byte| *byte == b'\n'))
        .map(|line| Line::new(line[..line.len().min(LINE_BYTES)].to_vec(), line.len() as u64))
        .collect();
    lines.into_iter()
}

#[cfg(test)]
#[path = "unit_log_tests.rs"]
mod unit_log_tests;
