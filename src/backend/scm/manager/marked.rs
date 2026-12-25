//! An `install` over a service that is marked for deletion. SCM keeps the record of a deleted service until the service
//! stops and its last handle closes, and for some milliseconds after that (measured: up to 22), and meanwhile answers
//! every read as for an installed one. Such a service that has stopped is about to go, so an install takes the id for
//! free, and waits for the record to go before it asks for or changes anything ([`gate`]).

use std::io::{self, Write};
use std::thread;
use std::time::Duration;

use windows_service::service::{Service, ServiceState};

use super::{held_service, open_to_classify, registry, service_undetermined};
use crate::error::{Error, RecordHolder, Result};
use crate::manager::Budget;
use crate::manager::budget::Deadline;
use crate::spec::Id;

/// What SCM has at an id, to an install.
#[derive(Debug)]
pub(super) enum Record<S> {
    /// No service.
    Absent,
    /// A stopped service that is marked for deletion, whoever's it was. It is closed: a handle would keep the record.
    Dead,
    /// Any other service, open; `marked` if it is marked for deletion and has not stopped.
    Standing { service: S, marked: bool },
}

impl<S> Record<S> {
    /// The record of `service`, which SCM has open. `state` is read only for a `marked` one.
    fn of(service: S, marked: bool, state: impl FnOnce(&S) -> Result<ServiceState>) -> Result<Self> {
        if marked && state(&service)? == ServiceState::Stopped {
            return Ok(Record::Dead);
        }
        Ok(Record::Standing { service, marked })
    }
}

/// Looks at `id`. The mark and the state are read while the service is open, so that they are of one record.
pub(super) fn look(id: &Id) -> Result<Record<Service>> {
    let Some(service) = open_to_classify(id)? else {
        return Ok(Record::Absent);
    };
    let marked = held_service(id.as_str(), registry::read_marked(id.as_str())?)?;
    Record::of(service, marked, |service| {
        service
            .query_status()
            .map(|status| status.current_state)
            .map_err(|e| service_undetermined(id.as_str(), &format!("query status for `{id}`"), e))
    })
}

/// Whether an install that read no service at `id` may go on to write. `false` when the id has to be read again: there
/// is a service after all, or this waited for a dead one, saying so on stderr. [`Error::MarkedForDeletion`] if the
/// dead one is still there after [`Budget::DEFAULT`]: what keeps it is then another program's handle, which may never
/// close.
pub(super) fn gate(id: &Id) -> Result<bool> {
    let limit = Budget::DEFAULT.start();
    clear_once_gone(
        id.as_str(),
        || look(id),
        || say_waiting(id.as_str(), &mut io::stderr()),
        || pause(limit),
    )
}

/// [`gate`] over `look`, with `waiting` run once, at the first look that finds a dead service, and `again` asked before
/// each further look: `false` gives up.
fn clear_once_gone<S>(
    id: &str,
    mut look: impl FnMut() -> Result<Record<S>>,
    waiting: impl FnOnce(),
    mut again: impl FnMut() -> bool,
) -> Result<bool> {
    match look()? {
        Record::Absent => return Ok(true),
        Record::Standing { .. } => return Ok(false),
        Record::Dead => waiting(),
    }
    while again() {
        if !matches!(look()?, Record::Dead) {
            return Ok(false);
        }
    }
    Err(Error::MarkedForDeletion {
        id: id.to_string(),
        kept_by: RecordHolder::Handle,
    })
}

/// What an install knows of whether it writes, once the gate let it on.
pub(super) enum Writes<W> {
    /// The gate asked, and this is the answer.
    Asked(bool),
    /// The gate had no need to ask: what answers.
    Unasked(W),
}

/// Stub.
#[allow(dead_code)]
fn gate_over<S, W: FnOnce() -> Result<bool>>(
    _id: &str,
    mut look: impl FnMut() -> Result<Record<S>>,
    writes: W,
    _waiting: impl FnOnce(),
    _again: impl FnMut() -> bool,
) -> Result<Writes<W>> {
    look()?;
    Ok(Writes::Unasked(writes))
}

/// Writes the notice to `out`, ignoring a failed write: a closed stderr must not fail a wait that succeeds.
fn say_waiting(id: &str, out: &mut impl Write) {
    let _ = writeln!(out, "waiting for Windows to finish removing the old service `{id}`");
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
