//! What the logs of a service gained during a start that failed. Its shim writes why it did not start the program to
//! the daemon's own log, or to the default log where it cannot.

use std::path::{Path, PathBuf};

use super::ShimKind;
use crate::error::Result;
use crate::manager::LogTail;

/// Where a service's logs ended before a start.
pub(crate) enum LogMark {
    /// No log is read.
    None,
}

impl LogMark {
    /// Reads where the logs of the service `id` end: those its shim writes, for a `shim` or what may be one. `logs`
    /// is the daemon's `logs:`, `None` too where its metadata does not decode: the shim cannot read it either, and
    /// writes that to the default log. `program_data` is the machine's `%ProgramData%`.
    pub(super) fn of_service(
        _id: &str,
        _shim: ShimKind,
        _logs: Option<&Path>,
        _program_data: Result<PathBuf>,
    ) -> LogMark {
        LogMark::None
    }

    /// What each gained since.
    pub(super) fn since(self) -> LogTail {
        LogTail::default()
    }
}

#[cfg(test)]
#[path = "service_log_tests.rs"]
mod service_log_tests;
