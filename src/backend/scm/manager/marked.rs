//! A service that is marked for deletion: what a read finds of one ([`look`]), and how an `install` waits for it
//! ([`gate`]). SCM keeps the record of a deleted service until the service stops and its last handle closes, and for some
//! milliseconds after that (measured: up to 22), and meanwhile answers every read as for an installed one. Such a service
//! that has stopped is about to go. So a task of its id is read in its place ([`which`](super::task::which)), and an
//! install takes the id for free, and waits for the record to go. The install looks when it begins, before it asks for
//! anything, takes the install lock or makes anything, and again right before it writes a service, since one can be
//! deleted while it waits for the lock or a password. A service that another program deletes after the last look is not
//! waited for: the create then fails with Windows' 1072.

use std::thread;
use std::time::Duration;

use windows_service::service::{Service, ServiceState};

use super::{held_service, open_to_classify, registry, service_undetermined};
use crate::error::{Error, RecordHolder, Result};
use crate::manager::Budget;
use crate::manager::budget::Deadline;
use crate::message::{Label, Message, notice};
use crate::spec::Id;

/// What SCM has at an id.
#[derive(Debug)]
pub(in crate::backend::scm) enum Record<S> {
    /// No service.
    Absent,
    /// A stopped service that is marked for deletion, whoever's it was, open. Whoever waits for the record to go closes it
    /// first: a handle keeps the record.
    Dead(S),
    /// Any other service, open; `marked` if it is marked for deletion and has not stopped.
    Standing { service: S, marked: bool },
}

impl<S> Record<S> {
    /// The record of `service`, which SCM has open.
    fn of(service: S, marked: bool, state: impl FnOnce(&S) -> Result<ServiceState>) -> Result<Self> {
        if marked && state(&service)? == ServiceState::Stopped {
            return Ok(Record::Dead(service));
        }
        Ok(Record::Standing { service, marked })
    }
}

/// Looks at `id`. The mark and the state are read while the service is open, so that they are of one record.
pub(super) fn look(id: &str) -> Result<Record<Service>> {
    let Some(service) = open_to_classify(id)? else {
        return Ok(Record::Absent);
    };
    let marked = held_service(id, registry::read_marked(id)?)?;
    Record::of(service, marked, |service| state_of(id, service))
}

/// Whether the service `name`, whose registry key shows it marked for deletion, is a [`Record::Dead`] one or gone. The
/// mark is not read again: it stands for as long as SCM still opens the service (measured).
pub(in crate::backend::scm) fn is_dead(name: &str) -> Result<bool> {
    let Some(service) = open_to_classify(name)? else {
        return Ok(true);
    };
    Record::of(service, true, |service| state_of(name, service)).map(|record| matches!(record, Record::Dead(_)))
}

fn state_of(id: &str, service: &Service) -> Result<ServiceState> {
    service
        .query_status()
        .map(|status| status.current_state)
        .map_err(|e| service_undetermined(id, &format!("query status for `{id}`"), e))
}

/// What an install knows of whether it writes, once [`gate`] let it go on.
pub(super) enum Writes<W> {
    /// The gate asked, and this is the answer.
    Asked(bool),
    /// The gate had no need to ask: what answers.
    Unasked(W),
}

impl<W: FnOnce() -> Result<bool>> Writes<W> {
    /// The answer, asked for only if the gate did not.
    pub(super) fn answer(self) -> Result<bool> {
        match self {
            Writes::Asked(answer) => Ok(answer),
            Writes::Unasked(writes) => writes(),
        }
    }
}

/// Lets an install of `id` go on once it can. Over a service that is marked for deletion, `writes` says whether the
/// install writes. Its error is returned: that is how goetia's own running service is refused. An install that writes
/// waits, saying so on stderr, until no dead service is found. [`Error::MarkedForDeletion`] if one is still there after
/// [`Budget::DEFAULT`]: what keeps it is then another program's handle, which may never close.
///
/// `writes` is asked of a marked service that still runs as well, as it may stop at any time.
pub(super) fn gate<W: FnOnce() -> Result<bool>>(id: &Id, writes: W) -> Result<Writes<W>> {
    // Started at the first pause, so that a slow `writes` does not use the limit up.
    let mut limit = None;
    gate_over(
        id.as_str(),
        || look(id.as_str()),
        writes,
        || notice(&waiting_notice(id.as_str())),
        || pause(*limit.get_or_insert_with(|| Budget::DEFAULT.start())),
    )
}

/// [`gate`] over `look`, with `waiting` run once, before the first pause, and `again` asked before each further look:
/// `false` gives up.
fn gate_over<S, W: FnOnce() -> Result<bool>>(
    id: &str,
    mut look: impl FnMut() -> Result<Record<S>>,
    writes: W,
    waiting: impl FnOnce(),
    mut again: impl FnMut() -> bool,
) -> Result<Writes<W>> {
    // A `let`, so that the service is closed before `writes` is asked: an open one would keep the record.
    let marked = match look()? {
        Record::Absent => false,
        Record::Dead(_) => true,
        Record::Standing { marked, .. } => marked,
    };
    if !marked {
        return Ok(Writes::Unasked(writes));
    }
    let answer = writes()?;
    if answer && matches!(look()?, Record::Dead(_)) {
        waiting();
        while again() {
            if !matches!(look()?, Record::Dead(_)) {
                return Ok(Writes::Asked(answer));
            }
        }
        return Err(Error::MarkedForDeletion {
            id: id.to_string(),
            kept_by: RecordHolder::Handle,
        });
    }
    Ok(Writes::Asked(answer))
}

fn waiting_notice(id: &str) -> Message {
    Message::said(
        Label::Info,
        format!("waiting for Windows to finish removing the old service `{id}`"),
    )
}

/// The pace of [`gate`]'s looks. Each look decides; the pace only keeps the loop from spinning.
const PACE: Duration = Duration::from_millis(10);

/// Pauses before another look, or `false` if `limit` is over. The last pause ends at `limit`, so a look follows it.
fn pause(limit: Deadline) -> bool {
    if limit.expired() {
        return false;
    }
    thread::sleep(limit.remaining().map_or(PACE, |left| left.min(PACE)));
    true
}

#[cfg(test)]
#[path = "marked_tests.rs"]
mod marked_tests;
