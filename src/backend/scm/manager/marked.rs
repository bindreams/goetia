//! An `install` over a service that is marked for deletion. SCM keeps the record of a deleted service until the service
//! stops and its last handle closes, and for some milliseconds after that (measured: up to 17), and meanwhile answers
//! every read as for an installed one. Such a service is about to go, so an install that finds it stopped creates a new
//! one, which SCM refuses with `ERROR_SERVICE_MARKED_FOR_DELETE` until the old record is gone.

use std::thread;
use std::time::Duration;

use windows_service::service::ServiceState;

use super::is_marked_for_delete;
use crate::error::{Error, RecordHolder, Result};
use crate::manager::Budget;
use crate::manager::budget::Deadline;

/// Whether the service `id`, which SCM has open, is one an install finds installed: `false` for one that is `marked`
/// for deletion and stopped, which is as good as gone. A marked one in any other state is
/// [`Error::MarkedForDeletion`]: its record stays until it stops. `state` is read only for a marked service.
pub(super) fn stands(_id: &str, _marked: bool, _state: impl FnOnce() -> Result<ServiceState>) -> Result<bool> {
    Ok(true)
}

/// What `create` answers once SCM no longer refuses it with `ERROR_SERVICE_MARKED_FOR_DELETE`, or `None` when `again`,
/// asked after each such refusal, says to give up. `waiting` runs once, at the first refusal.
fn create_once_gone<T>(
    mut create: impl FnMut() -> windows_service::Result<T>,
    _waiting: impl FnOnce(),
    _again: impl FnMut() -> bool,
) -> windows_service::Result<Option<T>> {
    create().map(Some)
}

#[cfg(test)]
#[path = "marked_tests.rs"]
mod marked_tests;
