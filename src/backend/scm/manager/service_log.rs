//! What the logs of a service gained during a start that failed. Its shim writes why it did not start the program to
//! the daemon's own log, or to the default log where it cannot.

use std::path::{Path, PathBuf};

use crate::backend::scm::default_log::{self, LogKind};
use crate::backend::scm::file_mark::FileMark;
use crate::backend::scm::folder::logs_folder;
use crate::backend::scm::generate;
use crate::backend::scm::shim::acl::ObjectId;
use crate::blob::Blob;
use crate::error::{Error, Result};
use crate::manager::budget::Deadline;
use crate::manager::{Excerpt, LogPlace, LogTail, NoLog};

/// Where a service's logs ended before a start.
pub(super) enum LogMark {
    /// Of a `protocol: native` service.
    Native { id: String },
    /// Of any other service, one whose metadata does not decode included.
    Shim {
        /// The daemon's own log, where it is not the default one.
        own: Option<FileMark<ObjectId>>,
        default: DefaultLog,
    },
}

/// The default log, before a start.
pub(super) enum DefaultLog {
    Marked(FileMark<ObjectId>),
    /// The machine's `%ProgramData%` could not be located.
    Unlocated {
        /// The log's path, with the variable for the folder.
        path: PathBuf,
        error: Error,
    },
}

impl LogMark {
    /// Reads where the logs of the service `id` end: those its shim writes. `blob` is `None` where its metadata does not
    /// decode: a shim cannot read it either, and writes that to the default log. `program_data` is the machine's
    /// `%ProgramData%`.
    ///
    /// `deadline` bounds the read of the daemon's own log, which can be on a network share that does not answer. The
    /// default log is on the machine's own disk, and is read whatever became of the other: the shim falls back on it.
    pub(super) fn of_service(
        id: &str,
        blob: Option<&Blob>,
        program_data: Result<PathBuf>,
        deadline: Deadline,
    ) -> LogMark {
        if blob.is_some_and(|blob| !generate::hosted(&blob.spec)) {
            return LogMark::Native { id: id.to_string() };
        }
        let logs = blob.and_then(|blob| blob.spec.common().logs.as_deref());
        let default = |program_data: &Path| default_log::path_in(&logs_folder(program_data), id);
        let located = program_data.map(|found| default(&found));
        let own = match default_log::daemon_log(located.as_ref().ok().cloned(), logs) {
            Some((path, LogKind::Own)) => Some(FileMark::measure_within(deadline, path, default_log::open_for_reading)),
            Some((_, LogKind::Default)) | None => None,
        };
        LogMark::Shim {
            own,
            default: match located {
                Ok(path) => DefaultLog::Marked(FileMark::measure(path, default_log::open_for_reading)),
                Err(error) => DefaultLog::Unlocated {
                    path: default(Path::new("%ProgramData%")),
                    error,
                },
            },
        }
    }

    /// What each gained since: the daemon's log, and the default log beside its own where the shim fell back on it.
    /// `deadline` is as for [`LogMark::of_service`].
    pub(super) fn since(self, deadline: Deadline) -> LogTail {
        let (own, default) = match self {
            LogMark::Native { id } => return LogTail(vec![Excerpt::NoLog(NoLog::NativeService { id })]),
            LogMark::Shim { own, default } => (own, default),
        };
        let default = match default {
            DefaultLog::Marked(mark) => mark.since(),
            DefaultLog::Unlocated { path, error } => Excerpt::Unread {
                place: LogPlace::File(path),
                error: Box::new(error),
            },
        };
        let unused =
            own.is_some() && matches!(&default, Excerpt::File { lines, emptied: false, .. } if lines.is_empty());
        LogTail(
            own.map(|own| own.since_within(deadline))
                .into_iter()
                .chain((!unused).then_some(default))
                .collect(),
        )
    }
}

#[cfg(test)]
#[path = "service_log_tests.rs"]
mod service_log_tests;
