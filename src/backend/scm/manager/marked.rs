//! An `install` over a service that is marked for deletion. SCM keeps the record of a deleted service until the service
//! stops and its last handle closes, and for some milliseconds after that (measured: up to 17), and meanwhile answers
//! every read as for an installed one. Such a service is about to go, so an install that finds it stopped creates a new
//! one, which SCM refuses with `ERROR_SERVICE_MARKED_FOR_DELETE` until the old record is gone.

use std::thread;
use std::time::Duration;

use windows_service::service::ServiceState;

use super::{is_marked_for_delete, to_error};
use crate::error::{Error, RecordHolder, Result};
use crate::manager::Budget;
use crate::manager::budget::Deadline;

/// Whether the service `id`, which SCM has open, is one an install finds installed: `false` for one that is `marked`
/// for deletion and stopped, which is as good as gone. A marked one in any other state is
/// [`Error::MarkedForDeletion`]: its record stays until it stops. `state` is read only for a marked service.
#[allow(dead_code)]
pub(super) fn stands(id: &str, marked: bool, state: impl FnOnce() -> Result<ServiceState>) -> Result<bool> {
    if !marked {
        return Ok(true);
    }
    match state()? {
        ServiceState::Stopped => Ok(false),
        _ => Err(Error::MarkedForDeletion {
            id: id.to_string(),
            kept_by: RecordHolder::Service,
        }),
    }
}

/// The service `id`, made by `create`. While the record of a deleted service of that id is still there it says on
/// stderr that it waits, and tries again. [`Error::MarkedForDeletion`] once [`Budget::DEFAULT`] is over: what keeps the
/// record is then another program's handle, which may never close.
pub(super) fn create<T>(id: &str, create: impl FnMut() -> windows_service::Result<T>) -> Result<T> {
    let limit = Budget::DEFAULT.start();
    create_once_gone(
        create,
        || eprintln!("waiting for Windows to finish removing `{id}`"),
        || pause(limit),
    )
    .map_err(|e| to_error(&format!("create service `{id}`"), e))?
    .ok_or_else(|| Error::MarkedForDeletion {
        id: id.to_string(),
        kept_by: RecordHolder::Handle,
    })
}

/// The pace of [`create`]'s tries. Each try decides; the pace only keeps the loop from spinning.
const PACE: Duration = Duration::from_millis(10);

/// Pauses before another try, or `false` if `limit` is over. The last pause ends at `limit`, so a try follows it.
fn pause(limit: Deadline) -> bool {
    if limit.expired() {
        return false;
    }
    thread::sleep(limit.remaining().map_or(PACE, |left| left.min(PACE)));
    true
}

/// What `create` answers once SCM no longer refuses it with `ERROR_SERVICE_MARKED_FOR_DELETE`, or `None` when `again`,
/// asked after each such refusal, says to give up. `waiting` runs once, at the first refusal.
fn create_once_gone<T>(
    mut create: impl FnMut() -> windows_service::Result<T>,
    waiting: impl FnOnce(),
    mut again: impl FnMut() -> bool,
) -> windows_service::Result<Option<T>> {
    let mut waiting = Some(waiting);
    loop {
        match create() {
            Err(e) if is_marked_for_delete(&e) => {}
            answer => return answer.map(Some),
        }
        if let Some(waiting) = waiting.take() {
            waiting();
        }
        if !again() {
            return Ok(None);
        }
    }
}

#[derive(Debug)]
#[allow(dead_code)]
pub(super) enum Record<S> {
    Absent,
    Dead,
    Standing { service: S, marked: bool },
}

#[allow(dead_code)]
impl<S> Record<S> {
    fn of(service: S, _marked: bool, _state: impl FnOnce(&S) -> Result<ServiceState>) -> Result<Self> {
        Ok(Record::Standing { service, marked: false })
    }
}

#[allow(dead_code)]
fn clear_once_gone<S>(
    _id: &str,
    mut look: impl FnMut() -> Result<Record<S>>,
    _waiting: impl FnOnce(),
    _again: impl FnMut() -> bool,
) -> Result<bool> {
    look().map(|_| true)
}

#[allow(dead_code)]
fn say_waiting(_id: &str, _out: &mut impl std::io::Write) {}

#[cfg(test)]
#[path = "marked_tests.rs"]
mod marked_tests;
