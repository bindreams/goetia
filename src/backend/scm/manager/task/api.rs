//! The one boundary to Task Scheduler. [`TaskApi`] is the whole of what goetia asks of it, in plain
//! strings and numbers: `Com` answers from the real service, and the test `Fake` from a table. An
//! error is `Error::os`-shaped with the HRESULT kept in its source, or `Error::NotInstalled` where
//! the query completed and found no such task.
//!
//! Every method takes its own COM apartment for its duration, so a verb on the caller's thread and the
//! thread `flow::run` waits on both work.

use std::time::SystemTime;

use windows::Win32::Foundation::{SCHED_E_TASK_DISABLED, SCHED_E_TASK_NOT_RUNNING, SYSTEMTIME};
use windows::Win32::System::TaskScheduler::TASK_STATE;
use windows::Win32::System::Time::TIME_ZONE_INFORMATION;
use windows::Win32::System::Variant::VariantTimeToSystemTime;
use windows::core::HRESULT;

use super::clock::local_to_system_in;
use crate::backend::scm::instance::{InstanceId, Principal, TaskPath};
use crate::backend::scm::runs::{UNFINISHED_CHANGE, finish_change};
use crate::error::{Error, Result, find};

/// One run of a task that Task Scheduler lists. A listing is not proof the run is alive: the entry
/// outlives the process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Instance {
    pub id: InstanceId,
    /// The process of the run. A listed instance always has one: an entry that no longer offers its
    /// pid has ended and is not listed, and a pid of 0 is a failed read.
    pub pid: u32,
}

/// What a registered task says of itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Registered {
    /// The task's XML as Task Scheduler stores it.
    pub xml: String,
    /// The task's `Data` element, byte for byte.
    pub data: String,
    /// The task's own flag, as Task Scheduler says it (`IRegisteredTask.Enabled`), which is what
    /// [`TaskApi::set_enabled`] changes. `None` if the read of it failed: nothing is then known of it.
    pub enabled: Option<bool>,
}

/// Task Scheduler's own record of a task's runs, as it gave it.
///
/// `last_run`, `state` and `last_result` were read twice in a row with the same answers, so they belong together unless
/// one changed and changed back between its two reads. A 0 that is no exit can then still pass for one: two runs in a
/// row, each beginning just after a read of the state, the first over by the next read of it. `last_run` shows the
/// first only if the run before it began in another second: it has whole seconds.
///
/// A queued run that was cancelled leaves, until the next run, just what an exit of 0 leaves: a 0, a state with no run
/// in flight, and the time it was queued as `last_run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskInfo {
    /// `None` if the task never ran.
    pub last_run: Option<SystemTime>,
    /// The task's state when the rest was read. It says what a `last_result` of 0 is worth.
    pub state: TASK_STATE,
    /// `LastTaskResult` as it was given: an exit code, a `SCHED_S_*` status, or a 0 that is no program's exit, which
    /// Task Scheduler gives while a run is queued and for a moment as one ends.
    pub last_result: i32,
    /// `None` if no trigger will fire.
    pub next_run: Option<SystemTime>,
}

/// The run `Run` started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Started {
    pub id: InstanceId,
    /// `None` for a `Run` that started nothing (an action that cannot start still returns a GUID), and for a run
    /// that ended before its pid was read.
    pub pid: Option<u32>,
}

/// How a [`TaskApi::register`] went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Registration {
    Created,
    /// The task existed when it was to be created, or was gone when it was to be updated.
    Raced,
}

pub(crate) trait TaskApi: Send + Sync {
    /// The task's XML and data, or `None` if there is no such task.
    fn get(&self, path: &TaskPath) -> Result<Option<Registered>>;

    /// The names of the tasks in `\Goetia`; a folder that does not exist has none.
    fn names(&self) -> Result<Vec<String>>;

    /// Registers the task `xml` describes as `who`. `update` replaces an existing task, and a create
    /// leaves one alone ([`Registration::Raced`]). `password` is for a [`Principal::User`] only;
    /// `None` keeps the credentials a task being updated has stored; a `password` Task Scheduler finds wrong is
    /// [`Error::TaskPasswordRejected`]. A create makes `\Goetia` first.
    fn register(
        &self,
        path: &TaskPath,
        xml: &str,
        who: &Principal,
        password: Option<&str>,
        update: bool,
    ) -> Result<Registration>;

    /// Sets the task's own `Enabled` flag (`IRegisteredTask.Enabled`, `Settings/Enabled` in its XML), which
    /// a registration is not: it needs no password, so it works for a password-logon task whose password
    /// changed and whose account is gone. A task that is not enabled is started by nothing, a `Run`
    /// included; the triggers' own flags, and a run that is alive, are as they were. A task that is not
    /// there is [`Error::NotInstalled`].
    fn set_enabled(&self, path: &TaskPath, enabled: bool) -> Result<()>;

    /// Deletes the task: whether it existed. Task Scheduler keeps the folder when its last task goes,
    /// so the call then asks to remove `\Goetia`, which Task Scheduler refuses while any task is in
    /// it: after the last task, and after a delete that found none, no folder is left empty. A folder
    /// that cannot be removed after a task was deleted is [`Error::TaskFolderKept`]: the task is gone.
    fn delete(&self, path: &TaskPath) -> Result<bool>;

    /// The runs Task Scheduler lists for the task: not proof of life.
    fn instances(&self, path: &TaskPath) -> Result<Vec<Instance>>;

    fn info(&self, path: &TaskPath) -> Result<TaskInfo>;

    /// Asks for a start of the task (`Run`) and returns once Task Scheduler has accepted it: the run may still be
    /// queued, or be none (`IgnoreNew`). Never `RunEx` with `TASK_RUN_IGNORE_CONSTRAINTS`: it bypasses `IgnoreNew`,
    /// so it would start a second instance beside a run that is alive.
    fn start(&self, path: &TaskPath) -> Result<()>;

    /// [`Self::start`], then a wait, with no cap, while the run that `Run` named is queued, and that run. The outer
    /// error is a start that was not accepted. The inner one is a failed read of an accepted start, whose program may
    /// run. A run that has begun is listed until it ends or is stopped: a stopped one leaves the listing up to a
    /// second before its process ends.
    fn run(&self, path: &TaskPath) -> Result<Result<Started>>;

    /// Asks Task Scheduler to end the run `instance`. A run that has ended is not listed, so it is
    /// found nothing to stop and the call is `Ok`. A run that ends between the listing and the `Stop`
    /// makes Task Scheduler fail the `Stop` with `SCHED_E_TASK_NOT_RUNNING`: that is returned as the
    /// call's own `Error::Os`, with the HRESULT in its source, never as `NotInstalled`, and the
    /// caller maps it (to `Ok`: the run is stopped).
    fn stop(&self, path: &TaskPath, instance: &InstanceId) -> Result<()>;
}

/// Whether `error`, from [`TaskApi::stop`], says the run had ended: the one failure of a `Stop` that a
/// caller takes as a stop. Task Scheduler's own code is found in the error ([`com_code`]).
pub(crate) fn is_not_running(error: &Error) -> bool {
    com_code(error) == Some(SCHED_E_TASK_NOT_RUNNING)
}

/// The code of the Task Scheduler (COM) failure in `error`, if there is one: the first [`find`] finds.
pub(crate) fn com_code(error: &Error) -> Option<HRESULT> {
    find(error, &|e| {
        e.downcast_ref::<windows::core::Error>().map(windows::core::Error::code)
    })
}

/// `error`, from the start of the task `id`, worded for a task whose own flag is false (`Run` refuses
/// one with `SCHED_E_TASK_DISABLED`): goetia leaves a task so when an install or an uninstall of it did not
/// finish; the message is [`UNFINISHED_CHANGE`]. Any other failure is as it was.
pub(crate) fn disabled_run(error: Error, id: &str) -> Error {
    if com_code(&error) != Some(SCHED_E_TASK_DISABLED) {
        return error;
    }
    Error::Step {
        what: format!("`{id}` is disabled: {UNFINISHED_CHANGE}"),
        hints: vec![finish_change(id)],
        source: Box::new(error),
    }
}

/// 1999-11-30 00:00 as an OLE date.
const NO_DATE: f64 = 36494.0;

/// The instant of one of Task Scheduler's date properties, a COM `DATE` in local time.
///
/// M1: a task that never ran reads as 1999-11-30 00:00, which Task Scheduler's engine uses for "no
/// date" (CI's first read of `LastRunTime`); OLE date zero (1899-12-30) is the same absence in
/// the other places COM uses one. Both, and what is not a date at all, are `None`.
pub(crate) fn ole_date(date: f64) -> Option<SystemTime> {
    ole_date_in(None, date)
}

/// [`ole_date`] in `zone`, or in the machine's zone for `None`.
fn ole_date_in(zone: Option<&TIME_ZONE_INFORMATION>, date: f64) -> Option<SystemTime> {
    if !date.is_finite() || date <= 0.0 || date == NO_DATE {
        return None;
    }
    let mut local = SYSTEMTIME::default();
    // SAFETY: `local` is a live SYSTEMTIME the call fills; a date it cannot convert returns zero.
    if unsafe { VariantTimeToSystemTime(date, &mut local) } == 0 {
        return None;
    }
    local_to_system_in(zone, &local)
}

#[cfg(test)]
#[path = "api_tests.rs"]
mod api_tests;
