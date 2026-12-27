//! What is at an id when two stores can hold it: the SCM (a service) and Task Scheduler (a task). Pure.
//!
//! A service wins, unless it is dead ([`Record::Dead`]). An id goetia marked in both stores reads as the service, and a
//! foreign service is foreign whatever Task Scheduler holds, so each `uninstall` removes one store's artifact and
//! running it again finishes (a retype interrupted between its two halves). A dead service is already deleted, so it
//! gives way to a task: read as the service, an `uninstall` would succeed and leave the task. Task Scheduler is only
//! asked about an id at which the SCM holds nothing or a dead service, so an unusable one never reaches the verbs of a
//! service that stands.

use super::read::TaskSnapshot;
use crate::backend::ReadOutcome;
use crate::backend::scm::manager::marked::Record;
use crate::backend::scm::manager::{ScmSnapshot, WindowsSnapshot};
use crate::error::Result;

/// What a read is for. It decides one row of [`which`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::backend::scm) enum Purpose {
    /// Every read but the one a service's install makes: a task store that cannot be read leaves an
    /// id neither absent nor ours.
    Verb,
    /// The read a service's install makes. A machine whose Task Scheduler is unusable still
    /// installs a new service, so a failed task read says nothing about whether the SCM's id is
    /// free.
    ServiceInstall,
}

/// What is at the id the SCM holds `record` at, asking the task store (`task`) only if that is
/// nothing or a dead service. `classify` says whose a service is, given whether it is marked for deletion.
///
/// | SCM                | Task Scheduler       | result                                      |
/// |--------------------|----------------------|---------------------------------------------|
/// | marked, or foreign | not asked            | what the SCM says                           |
/// | dead               | marked or foreign    | what Task Scheduler says                    |
/// | dead               | absent               | what the SCM says                           |
/// | dead               | read failed          | the failure                                 |
/// | absent             | marked or foreign    | what Task Scheduler says                    |
/// | absent             | absent               | absent                                      |
/// | absent             | read failed          | the failure, or absent for a service install |
pub(in crate::backend::scm) fn which<S>(
    record: Record<S>,
    classify: impl FnOnce(S, bool) -> Result<ReadOutcome<ScmSnapshot>>,
    task: impl FnOnce() -> Result<ReadOutcome<TaskSnapshot>>,
    purpose: Purpose,
) -> Result<ReadOutcome<WindowsSnapshot>> {
    match record {
        Record::Absent => match task() {
            Ok(read) => Ok(read.map(WindowsSnapshot::Task)),
            Err(_) if purpose == Purpose::ServiceInstall => Ok(ReadOutcome::Absent),
            Err(e) => Err(e),
        },
        Record::Dead(service) => match task()? {
            ReadOutcome::Absent => Ok(classify(service, true)?
                .map(|snapshot| WindowsSnapshot::Service(ScmSnapshot { dead: true, ..snapshot }))),
            read => Ok(read.map(WindowsSnapshot::Task)),
        },
        Record::Standing { service, marked } => Ok(classify(service, marked)?.map(WindowsSnapshot::Service)),
    }
}

#[cfg(test)]
#[path = "classify_tests.rs"]
mod classify_tests;
