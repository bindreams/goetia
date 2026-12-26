//! Removing a task: disable it so that nothing starts another run, close its run records to any new shim,
//! stop every run, delete the task and then its run records, and sweep the shim file nothing references
//! any more. None of it needs the account's password.
//!
//! A re-run finishes what a failure left. The steps run in an order whose every prefix is a state the
//! next `uninstall` reads and completes: a task that is registered and disabled, a task that is gone
//! with its records left (`uninstall` of an id that is absent removes them), or nothing.
//!
//! The task is disabled first, so a trigger that comes due after that does not fire; only a run launched
//! just before the disable can reach the marker and be refused by its shim. The marker stands from the
//! step that places it until the re-run (or an install run again with `--force`) finishes: a failure
//! before it leaves the task disabled with `enable` and `disable` working, and the verbs refuse after it
//! with the message of [`UNFINISHED_CHANGE`](crate::backend::scm::runs::UNFINISHED_CHANGE).
//!
//! [`RunInFlight::Leave`] is the same removal without the stop of the runs and without any wait ([`remove_records`]):
//! a run that is still going keeps its pin, so its records and the marker stay, which is the second state above,
//! until an `uninstall` or an `install` of the id after the run has ended.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use super::api::Registered;
use super::verbs::{Processes, StopPin, System, gone, pin_records};
use super::{TaskPath, TaskSnapshot};
use crate::backend::InstalledService;
use crate::backend::scm::folder::{FolderOwnership, program_data};
use crate::backend::scm::kill::HoldOutcome;
use crate::backend::scm::manager::{Scm, SweepLock, Uninstalled, shim_exe, uninstall_command};
use crate::backend::scm::runs::{MarkerCheck, PauseKind, RemoveUnheldOutcome, Runs};
use crate::backend::scm::shim::lock::InstallLock;
use crate::backend::scm::task_xml::TaskXml;
use crate::error::{Error, Hint, RECORD_HOLDERS, Result};
use crate::manager::{Budget, RunInFlight};
use crate::message::{Label, Message, notice};
use crate::spec::Id;

/// Where a failed removal left the task, which is what its message may promise.
#[derive(Clone, Copy)]
enum Left {
    /// Disabling it failed: whether it is still enabled is not known.
    Unknown,
    /// The task is registered and disabled, so nothing starts it again.
    Disabled,
    /// The task is gone; its run records are not.
    Records,
    /// There was no task; run records left for it (by a failed install, an uninstall, or a task deleted
    /// outside goetia) are not all removed: some may be gone.
    LeftoverRecords,
    /// [`Left::LeftoverRecords`], and the sweep of shim files nothing uses, which needs the lock that failed, was
    /// not tried. Only for a manager with a shim provider: one without has no sweep.
    LeftoverRecordsUnswept,
}

/// An `uninstall` of `id` that failed with `cause`, led by what it left and the retry that finishes it
/// ([`uninstall_command`]).
fn uninstall_failed(id: &Id, left: Left, in_flight: RunInFlight, cause: Error) -> Error {
    let command = uninstall_command(id, in_flight);
    let what = match left {
        Left::Unknown => {
            format!("`{id}` was not deleted, and whether it is still enabled is not known")
        }
        Left::Disabled => {
            format!("`{id}` was not deleted. It is disabled, so nothing starts it")
        }
        Left::Records => {
            format!("`{id}` is deleted, but its run records could not be removed")
        }
        Left::LeftoverRecords => {
            format!("`{id}` is not installed, and run records left for it could not be removed")
        }
        Left::LeftoverRecordsUnswept => format!(
            "`{id}` is not installed, and run records left for it could not be removed. The sweep of shim files \
             nothing uses was not tried"
        ),
    };
    Error::Step {
        what,
        hints: vec![Hint::new(format!("Run `{command}` again"))],
        source: Box::new(cause),
    }
}

/// What an uninstall says on stderr when its removal of the run records has to wait, each time the path it
/// waits for changes: the manager has no channel for a notice, so it goes to stderr.
fn waiting_for_records(waits_for: &Path, kind: PauseKind) {
    notice(&wait_note(waits_for, kind));
}

/// The message of [`waiting_for_records`]. A directory that is not empty with nothing known to hold what is in it is
/// said as that, and claims no holder; a held marker names no run, as runs hold only the records.
fn wait_note(waits_for: &Path, kind: PauseKind) -> Message {
    let at = waits_for.display();
    let text = match kind {
        PauseKind::Held => format!("waiting for {at} to be released by {RECORD_HOLDERS}"),
        PauseKind::Emptying => format!("waiting for {at} to empty"),
        PauseKind::Marker => {
            format!("waiting for the removal's marker {at} to be closed by the program that has it open")
        }
    };
    Message::said(Label::Info, text)
}

/// What a `--no-stop` uninstall says on stderr when it leaves run records, for the same kinds of hold as
/// [`waiting_for_records`]: what was left, what holds it, and what removes it.
fn left_records(id: &Id, left: &Path, kind: PauseKind) {
    notice(&left_notice(id, left, kind));
}

/// The message of [`left_records`].
fn left_notice(id: &Id, left: &Path, kind: PauseKind) -> Message {
    let command = format!("`goetia daemon uninstall {id}` removes");
    let at = left.display();
    let (text, hint) = match kind {
        PauseKind::Marker => (
            format!(
                "the run records of `{id}` were removed, but the removal's marker {at} was left: another program has \
                 it open"
            ),
            format!("{command} it once it is closed"),
        ),
        PauseKind::Held => (
            format!("the run records of `{id}` were left: {at} is held by {RECORD_HOLDERS}"),
            format!("{command} them once it is released"),
        ),
        PauseKind::Emptying => (
            format!(
                "the run records of `{id}` were left: {at} was not yet empty, and nothing is known to hold what is in it"
            ),
            format!("{command} them"),
        ),
    };
    Message::said(Label::Warning, text).hint(hint)
}

/// The run records of a task that is removed, or of an id that is not installed. Under [`RunInFlight::Stop`] they
/// are removed, waiting with no bound for whatever holds them ([`Runs::remove_all`]). Under
/// [`RunInFlight::Leave`] nothing is waited for: one taking of `lock` places the marker and makes one pass
/// ([`Runs::remove_unheld`]), and what holds the records is left with the marker, its path and the kind of hold told
/// to `left`.
///
/// `lock` is what the removal takes for each step and lets go of before it waits: the install lock for an id that
/// is not installed, whose wait can last as long as a left run, and nothing for a caller that holds the install
/// lock for its whole call (and so cannot have the marker it placed cleared). Every locked pass of a wait first
/// checks that the marker stands: an install that takes the id back while the removal waits is not undone.
fn remove_records<G>(
    runs: &Runs,
    in_flight: RunInFlight,
    mut lock: impl FnMut() -> Result<G>,
    left: impl FnOnce(&Path, PauseKind),
) -> Result<()> {
    match in_flight {
        RunInFlight::Stop => runs.remove_all(waiting_for_records, lock),
        RunInFlight::Leave => {
            if let RemoveUnheldOutcome::Left(path, kind) = lock().and_then(|_held| runs.remove_unheld())? {
                left(&path, kind);
            }
            Ok(())
        }
    }
}

/// The shim file the stored task runs, when its file name is that of one a provider placed (the one
/// file an uninstall may sweep). `None` for any other host.
fn task_shim_host(registered: &Registered) -> Result<Option<PathBuf>> {
    Ok(TaskXml::executables(&registered.xml)?
        .into_iter()
        .find_map(|exe| shim_exe(PathBuf::from(exe.trim().trim_matches('"')))))
}

impl Scm {
    /// `uninstall` of a task: under the install lock, the task and its records are removed
    /// ([`Self::task_remove`]), and the shim file nothing references is swept as a service's uninstall
    /// sweeps it.
    pub(in crate::backend::scm) fn task_uninstall(&self, snapshot: TaskSnapshot, in_flight: RunInFlight) -> Result<()> {
        // An install of the id that this waits for stands if it changed the daemon's kind, as if it had run after.
        let lock = InstallLock::acquire()?;
        let host = task_shim_host(snapshot.registered());
        self.task_remove(&snapshot, in_flight)?;
        self.after_uninstall(
            snapshot.id(),
            Uninstalled::Deleted {
                process: HoldOutcome::NoProcess,
            },
            host,
            SweepLock::Held(lock),
        )
    }

    /// What `uninstall` of an id that is absent, or at which only a dead service is, does for a task: the run records an
    /// `uninstall` that deleted the task could not remove, and the sweep a service's does.
    ///
    /// Whose `Goetia` and `runs` are is read first, from each folder itself ([`Runs::ownership`]): records under one
    /// that is missing or not goetia's (a link a standard user made, say) are no task's of goetia's, and nothing is
    /// placed, removed or followed through it. The sweep runs all the same. A failure to read whose they are removes
    /// no records and is kept with the sweep's, its own first, as a failure of the records' removal is.
    pub(in crate::backend::scm) fn task_uninstall_absent(&self, id: &Id, in_flight: RunInFlight) -> Result<()> {
        self.uninstall_absent_with(
            id,
            &Runs::of(&program_data()?, id),
            in_flight,
            InstallLock::acquire,
            || self.service_uninstall_absent(),
        )
    }

    /// [`Self::task_uninstall_absent`] over the record directory `runs` of `id`: whose its folders are is read
    /// ([`Runs::ownership`]), and when they are goetia's the records are removed
    /// ([`Self::uninstall_left_records_with`]); else only `sweep` runs.
    pub(super) fn uninstall_absent_with<L>(
        &self,
        id: &Id,
        runs: &Runs,
        in_flight: RunInFlight,
        lock: impl FnMut() -> Result<L>,
        sweep: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        match runs.ownership() {
            Ok(FolderOwnership::Goetias) => self.uninstall_left_records_with(id, runs, in_flight, lock, sweep),
            Ok(FolderOwnership::Missing | FolderOwnership::Foreign) => sweep(),
            Err(read) => Error::both_all(std::iter::once(read).chain(sweep().err())).map_or(Ok(()), Err),
        }
    }

    /// [`Self::uninstall_absent_with`] under folders that are goetia's, and `lock`, which takes the
    /// install lock for each step of the removal and is not held while it waits for a pin ([`remove_records`]),
    /// so that no install or uninstall waits for a run that lives on. A removal that fails says that the id is not
    /// installed and that records left for it could not be removed; some may be gone by then, unless an install took
    /// the id over meanwhile ([`Error::RunRecordsTakenOver`], told as it is).
    ///
    /// The caller read the id before it had the lock, so an install of a task may have finished since. The first
    /// taking looks for a task, under the lock that every install of one holds. If there is one, or Task Scheduler
    /// cannot be read, that is the call's own error, with no marker placed and nothing removed. From then on the
    /// marker says whether an install came ([`Runs::remove_all`]).
    ///
    /// A `lock` that cannot be taken the first time is the call's own error too; one that fails a later time (the
    /// marker is placed by then) is a failure of the removal like any other, and its error says the sweep was not tried
    /// when there is one (a shim provider is configured).
    ///
    /// `sweep` runs whether or not the records were removed, after the lock is released. It is not tried when the lock
    /// or the look failed, as it needs both, nor when the look found a task, as that task's install has swept. If the
    /// removal and the sweep fail, both errors are kept, the records' first. It is no stop and runs under either
    /// choice.
    pub(super) fn uninstall_left_records_with<L>(
        &self,
        id: &Id,
        runs: &Runs,
        in_flight: RunInFlight,
        mut lock: impl FnMut() -> Result<L>,
        sweep: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        // A FIRST taking of the lock that fails, or whose look finds a task or fails, changed nothing and is the call's
        // own error. A later one fails after the marker was placed, and is the removal's failure like any other. After
        // either the sweep is not tried: it would fail the same way, or the install that made the task has swept.
        let (takings, failed_taking) = (Cell::new(0), Cell::new(None));
        let removed = if runs.is_present() {
            let lock = || {
                takings.set(takings.get() + 1);
                lock()
                    .and_then(|held| {
                        if takings.get() == 1 && self.tasks.get(&TaskPath::of(id))?.is_some() {
                            return Err(Error::RunRecordsTakenOver { id: id.to_string() });
                        }
                        Ok(held)
                    })
                    .inspect_err(|_| failed_taking.set(Some(takings.get())))
            };
            remove_records(runs, in_flight, lock, |path, kind| left_records(id, path, kind)).map_err(|e| {
                // Neither says "`id` is not installed": the first changed nothing, and in the second an install has
                // just taken the id, so the retry the wrapper names would remove what that install made.
                match failed_taking.get() {
                    Some(1) => e,
                    _ if matches!(e, Error::RunRecordsTakenOver { .. }) => e,
                    // Without a provider there is no sweep to have skipped.
                    Some(_) if self.shim.is_some() => uninstall_failed(id, Left::LeftoverRecordsUnswept, in_flight, e),
                    Some(_) | None => uninstall_failed(id, Left::LeftoverRecords, in_flight, e),
                }
            })
        } else {
            Ok(())
        };
        if failed_taking.get().is_some() {
            return removed;
        }
        let swept = sweep();
        Error::both_all(removed.err().into_iter().chain(swept.err())).map_or(Ok(()), Err)
    }

    /// The task and its records removed, with nothing swept: the caller holds the install lock. See
    /// [`Self::task_remove_with`].
    pub(in crate::backend::scm) fn task_remove(&self, snapshot: &TaskSnapshot, in_flight: RunInFlight) -> Result<()> {
        let runs = Runs::of(&program_data()?, snapshot.id());
        self.task_remove_with(snapshot, &runs, in_flight, &mut System)
    }

    /// Removes `snapshot`'s task, in an order whose every prefix a re-run finishes:
    ///
    /// 1. The task is disabled (its own flag, `TaskApi::set_enabled`), whether or not it is armed, so
    ///    that nothing starts another run. That is no registration, so it needs no password and works
    ///    for an account whose password changed or that is gone: an uninstall never needs the password.
    /// 2. The removal's marker is placed ([`Runs::close`]): no shim of the task pins the records from
    ///    now on, and a shim that is listed has passed its own check of the marker before this, or is
    ///    stopped by the next step.
    /// 3. The uninstall's own pin is taken past that marker, which would refuse any other
    ///    ([`MarkerCheck::Ignore`]): it keeps the shims' prune from deleting a record before it is read.
    /// 4. Every run that is alive is stopped and its process waited for, with no bound: the exit is the
    ///    event. A run whose shim recorded an incomplete stop, or whose record cannot be read, keeps the
    ///    task, disabled, and the marker: the re-run takes its own pin past it and finishes. The pin is
    ///    let go once the records are read.
    /// 5. The task is deleted, then its run records ([`Runs::remove_all`]), which waits for any holder
    ///    (a shim that pinned before the marker leaves once it reads the task gone).
    ///
    /// Under [`RunInFlight::Leave`] steps 3 and 4 are skipped, and step 5 is one pass that leaves what holds the
    /// records ([`remove_records`]).
    ///
    /// A task that is gone has nothing to disable or stop; a failure after that says it is not installed
    /// and records are what is left. A task with no directory of records has no pin to take; its marker
    /// is placed all the same, unless the `runs` folder is gone too
    /// ([`Closed::NoRecords`](crate::backend::scm::runs::Closed::NoRecords)).
    pub(super) fn task_remove_with<P: Processes>(
        &self,
        snapshot: &TaskSnapshot,
        runs: &Runs,
        in_flight: RunInFlight,
        processes: &mut P,
    ) -> Result<()> {
        let id = snapshot.id();
        let path = TaskPath::of(id);

        // What a failure from here on leaves of the task, as the disable found it.
        let left = match self.tasks.set_enabled(&path, false) {
            Ok(()) => Left::Disabled,
            Err(e) if gone(&e) => Left::LeftoverRecords,
            Err(e) => return Err(uninstall_failed(id, Left::Unknown, in_flight, e)),
        };

        runs.close().map_err(|e| uninstall_failed(id, left, in_flight, e))?;
        if in_flight == RunInFlight::Stop {
            let pin = pin_records("uninstall", id, runs, MarkerCheck::Ignore)
                .map_err(|e| uninstall_failed(id, left, in_flight, e))?;
            self.task_stop_with(
                "uninstall",
                id,
                Budget::Unbounded,
                runs,
                StopPin::Caller(pin),
                processes,
            )
            .map_err(|e| uninstall_failed(id, left, in_flight, e))?;
        }

        match self.tasks.delete(&path) {
            Ok(_) => {}
            // The task is gone, and an empty folder is the scheduler's own: the uninstall is done. The
            // manager has no channel for a warning, so it is said on stderr as its other warnings are.
            Err(e @ Error::TaskFolderKept { .. }) => {
                notice(&Message::new(Label::Warning, |sink| e.write_report(sink)));
            }
            Err(e) => return Err(uninstall_failed(id, left, in_flight, e)),
        }
        remove_records(runs, in_flight, || Ok(()), |path, kind| left_records(id, path, kind))
            .map_err(|e| uninstall_failed(id, Left::Records, in_flight, e))
    }
}

#[cfg(test)]
#[path = "remove_tests.rs"]
mod remove_tests;
