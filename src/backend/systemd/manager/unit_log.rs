//! What a unit's journal gained during a start: marked before the start is requested, read once it has failed.

use std::collections::VecDeque;

use super::journal::{Cursor, Entry, Journal, Match, RESTART_SCHEDULED, START_FAILED, STARTING, Scope};
use super::{UnitKind, unit_name};
use crate::backend::bounded::Reservation;
use crate::error::{Error, Result};
use crate::manager::budget::Deadline;
use crate::manager::log_tail::{LINE_BYTES, TAIL_LINES};
use crate::manager::{Excerpt, Line, LogPlace};

/// Where a unit's entries in the journal ended before a start of it.
pub(crate) struct UnitLogMark {
    unit: String,
    /// Its newest entry; `None` where it had none, and everything the journal holds of it is of the start.
    end: Result<Option<Cursor>>,
}

impl UnitLogMark {
    /// Reads where the journal's entries of `id`'s service end. Synced first: what was written before the start and
    /// not yet stored would be after the cursor.
    pub(super) fn read(journal: &dyn Journal, id: &str, deadline: Deadline) -> UnitLogMark {
        let unit = unit_name(id, UnitKind::Service);
        let end = journal
            .sync(deadline)
            .and_then(|()| journal.tail(&[Match::of_unit(&unit)], deadline));
        UnitLogMark { unit, end }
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

/// Not built.
#[allow(dead_code)]
pub(super) fn failed_start(_journal: &dyn Journal, id: &str, _job: u64, _deadline: Deadline) -> Excerpt {
    Excerpt::Unread {
        place: LogPlace::Journal {
            unit: unit_name(id, UnitKind::Service),
        },
        error: Box::new(Error::blob("not built")),
    }
}

/// The last lines of the entries of `unit` after `end`, up to where systemd begins to try again after the first start
/// job that failed: with `Restart=` it goes on trying, and its later tries would push the reason out. Every entry is
/// read and the last few lines held: `journalctl -n` with a cursor gives the first ones after it.
fn last_lines(journal: &dyn Journal, unit: &str, end: Option<&Cursor>, deadline: Deadline) -> Result<Vec<Line>> {
    journal.sync(deadline)?;
    let mut draws = Reservation::make(0, 1).map_err(|e| Error::os("make a file for `journalctl`'s diagnostics", e))?;
    // A unit that runs as an account writes to that account's journal.
    let mut entries = journal.read_after(Scope::Output, &[Match::of_unit(unit)], end, deadline, &mut draws)?;
    let mut lines = VecDeque::new();
    let mut failed = false;
    while let Some(entry) = entries.next()? {
        // Only systemd's own: a unit's process can write any `MESSAGE_ID`, and not another `_PID`.
        let id = entry.get("MESSAGE_ID").filter(|_| entry.get("_PID") == Some("1"));
        match id {
            Some(START_FAILED) => failed = true,
            Some(RESTART_SCHEDULED | STARTING) if failed => break,
            _ => {}
        }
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
