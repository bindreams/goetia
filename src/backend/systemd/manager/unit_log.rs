//! What the journal has of a start that failed, found by the number of the start's job: systemd puts it on the entry
//! that begins the run and on the one that ends the job.

use std::collections::VecDeque;
use std::io;

use super::journal::{Entry, Follower, Journal, Match, RESTART_SCHEDULED, RotationCheck, STARTING, Scope, lacks};
use super::{UnitKind, unit_name};
use crate::backend::bounded::Reservation;
use crate::error::{Error, Result};
use crate::manager::budget::Deadline;
use crate::manager::log_tail::{LINE_BYTES, TAIL_LINES};
use crate::manager::{Budget, Excerpt, Line, LogPlace};

/// The last lines the journal has of the start of `id`'s service that systemd ended as failed, as its job `job`.
///
/// journald stores an entry some time after it was sent, so the end of the job is waited for: to `deadline`, and for no
/// longer than [`Budget::DEFAULT`], since the start is over and only its report is late. `journalctl --sync` is not
/// asked: where units write without a pause it may not return.
pub(super) fn failed_start(journal: &dyn Journal, id: &str, job: u64, deadline: Deadline) -> Excerpt {
    let unit = unit_name(id, UnitKind::Service);
    let latest = Budget::DEFAULT.start();
    let deadline = if deadline.ends_before(latest) { deadline } else { latest };
    let lines = lines_of_job(journal, &unit, &job.to_string(), deadline);
    let place = LogPlace::Journal { unit };
    match lines {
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

fn lines_of_job(journal: &dyn Journal, unit: &str, job: &str, deadline: Deadline) -> Result<Vec<Line>> {
    let mut draws = Reservation::make(0, 2).map_err(|e| Error::os("make a file for `journalctl`'s diagnostics", e))?;
    let of_job = [Match::new("UNIT", unit), Match::new("JOB_ID", job)];
    let ends = journal
        .follow(
            Scope::Manager,
            &of_job,
            None,
            RotationCheck::Throughout,
            deadline,
            &mut draws,
        )
        .and_then(|mut follower| ends_of_job(follower.as_mut()))
        .map_err(before_the_end)?;
    let mut last = LastLines::default();
    let Some(starting) = ends.starting else {
        // Nothing says which of the unit's other lines are of this start.
        last.push(&ends.failed);
        return Ok(last.0.into());
    };
    last.push(&starting);
    // A unit that runs as an account writes to that account's journal.
    let mut entries = journal.read_after(
        Scope::Output,
        &[Match::of_unit(unit)],
        Some(&starting.cursor()?),
        deadline,
        &mut draws,
    )?;
    let run = starting.get("INVOCATION_ID");
    let mut ended = false;
    while let Some(entry) = entries.next()? {
        // A unit's process can write any field but one with a leading `_`.
        if entry.get("_PID") == Some("1") {
            // Under `Restart=` systemd goes on trying, and its later tries would push the reason out.
            if ended && matches!(entry.get("MESSAGE_ID"), Some(RESTART_SCHEDULED | STARTING)) {
                break;
            }
            ended |= entry.get("JOB_ID") == Some(job) && ends_as_failed(&entry);
        } else if entry.get("_SYSTEMD_UNIT") == Some(unit)
            && entry.get("_SYSTEMD_INVOCATION_ID").is_some_and(|of| Some(of) != run)
        {
            // Stored late, of a run before this one. Another service's entry about the unit has that service's id.
            continue;
        }
        last.push(&entry);
    }
    Ok(last.0.into())
}

/// The entries of a failed start job that say where its lines are.
struct Ends {
    /// systemd began the run. `None` where the journal has no such entry of the job.
    starting: Option<Entry>,
    failed: Entry,
}

/// Reads the manager's entries of one job until the one that ends it as failed.
fn ends_of_job(entries: &mut dyn Follower) -> Result<Ends> {
    let mut starting = None;
    while let Some(entry) = entries.next()? {
        if ends_as_failed(&entry) {
            return Ok(Ends {
                starting,
                failed: entry,
            });
        }
        if entry.get("JOB_RESULT").is_some() {
            // A restart under this number has stopped the try before it.
            starting = None;
        } else if entry.get("MESSAGE_ID") == Some(STARTING) {
            starting = Some(entry);
        }
    }
    Err(lacks("the end of the start"))
}

/// Whether `entry` ends a job, or a part of one, as anything but done.
fn ends_as_failed(entry: &Entry) -> bool {
    entry.get("JOB_RESULT").is_some_and(|result| result != "done")
}

/// `error`, of the wait for the end of the job, saying what was waited for if the time ran out.
fn before_the_end(error: Error) -> Error {
    let ran_out = matches!(&error, Error::Os { path: None, source, .. }
        if source.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::TimedOut));
    if !ran_out {
        return error;
    }
    Error::os(
        "read the journal",
        io::Error::new(
            io::ErrorKind::TimedOut,
            "the wait ran out before the journal showed the end of the start",
        ),
    )
}

/// The last [`TAIL_LINES`] lines of the entries pushed.
#[derive(Default)]
struct LastLines(VecDeque<Line>);

impl LastLines {
    fn push(&mut self, entry: &Entry) {
        self.0.extend(lines_of(entry));
        self.0.drain(..self.0.len().saturating_sub(TAIL_LINES));
    }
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
