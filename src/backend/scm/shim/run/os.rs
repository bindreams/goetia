//! The one boundary between the shim and the operating system: the supervisor and the log call
//! [`Os`], [`Spawned`] and [`Channels`] instead of `cosca`, `std::thread` and the file system.
//! [`Real`] implements them; tests use `fake::Fake`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use cosca::Containment;
use cosca::containment::TreeDrain;
use cosca::stop::{SendOutcome, StopError};
use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;

pub(crate) use crate::backend::scm::default_log::LogKind;
use crate::backend::scm::default_log::{self, AppendOutcome};
use crate::backend::unreaped::release_unreaped;
use crate::error::{advised, os_error_in};

mod eventlog;

/// What the supervisor asks the OS for.
pub(crate) trait Os: Send + Sync {
    /// Spawn the daemon `cmd` describes. A refusal that says the program may have started
    /// ([`cosca::error::Error::MayHaveStarted`]) may leave it running: read [`fate`](cosca::error::Error::fate).
    fn spawn(&self, cmd: cosca::Command) -> Result<Box<dyn Spawned>, cosca::error::Error>;

    /// Run `f` on a new thread named `name`; the OS may refuse.
    fn thread(&self, name: &str, f: Box<dyn FnOnce() + Send>) -> io::Result<JoinHandle<()>>;

    /// Open the file at `path` for appending, as `kind` says. It is the daemon's log: the daemon's output is
    /// redirected into it. The default log is the handle the shim holds on it, so the daemon's output
    /// and the shim's own lines share one file until that file is deleted.
    fn open_log(&self, path: &Path, kind: LogKind) -> io::Result<File>;
}

/// A spawned daemon. Dropping it kills its tree, as `cosca::Child` does; a kill the OS refuses is
/// looked at once and never waited on.
pub(crate) trait Spawned: Send + Sync {
    /// How the daemon's tree is contained.
    fn containment(&self) -> Containment;

    /// Block until the daemon exits. May be called again once it has, with the same status.
    fn wait(&self) -> Result<ExitStatus, cosca::error::Error>;

    /// The exit status if the daemon has exited, read from the process itself at this moment: the
    /// waiter's report can lag the exit, this cannot.
    fn try_wait(&self) -> Result<Option<ExitStatus>, cosca::error::Error>;

    /// Kill the daemon alone, not its descendants.
    fn kill(&self) -> Result<(), cosca::error::Error>;

    /// Send the kill to the daemon's whole tree. `Ok` means every member was reached, not that any has
    /// exited.
    fn send_kill_tree(&self) -> Result<(), cosca::error::Error>;

    /// Ask the daemon's whole tree to exit, with the stop the command was built with
    /// (`Command::graceful_stop`), and return once the ask is made: it waits for nothing the daemon
    /// does. `timeout` bounds the wait for cosca's proxy, with the limits of
    /// `cosca::Child::terminate_tree_timeout`; `None` is no bound.
    fn terminate_tree(&self, timeout: Option<Duration>) -> Result<(), AskError>;

    /// Wait up to `timeout` for every member of the daemon's Job Object to exit. `Duration::MAX` is
    /// no bound.
    fn wait_tree_timeout(&self, timeout: Duration) -> Result<TreeDrain, cosca::error::Error>;
}

/// A failed ask ([`Spawned::terminate_tree`]): cosca's `StopError`, which only cosca can make, as a value a test can
/// state too.
#[derive(Debug)]
pub(crate) struct AskError {
    pub(crate) error: cosca::error::Error,
    /// Whether the request was sent. The error's variant does not say.
    pub(crate) outcome: SendOutcome,
}

impl From<StopError> for AskError {
    fn from(e: StopError) -> AskError {
        AskError {
            outcome: e.outcome(),
            error: e.into(),
        }
    }
}

/// How a line is reported to the Event Log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Severity {
    Error,
    /// The daemon runs, but something about its registration needs the administrator.
    Warning,
    /// Nothing is wrong: the shim says what it did.
    Information,
}

/// Where the shim's failure, warning and information lines go.
pub(crate) trait Channels: Send + Sync {
    /// Opens the default log at `path` as [`LogKind::Default`] and holds it for the run, so later appends and
    /// `open_log` of that path share one handle that survives an install taking the account out of the file's
    /// permissions. Held again by path if the file was deleted. Nothing is held if it cannot be opened.
    fn hold_default(&self, path: &Path) -> io::Result<()>;

    /// Append `line` and a newline to the file at `path`, opening it as `kind` says (the held default log is
    /// not opened again). The line is written in one `write`, so output another handle appends to the same
    /// file cannot split it.
    fn append(&self, path: &Path, line: &str, kind: LogKind) -> io::Result<()>;

    /// Report `line` to the Windows Event Log as `severity`. Best-effort: this is itself a
    /// failure-reporting path.
    fn event_log(&self, severity: Severity, line: &str);
}

/// The production implementation of all three traits. One `Real` serves one shim: the [`Os`] and the
/// [`Channels`] of a run are the same value, so they share the one handle held on the default log.
#[derive(Default)]
pub(crate) struct Real {
    /// The default logs [`Channels::hold_default`] opened (or a use did), by path: one handle for each, kept for the
    /// run, so a use of another path never gives up this one.
    held: Mutex<HashMap<PathBuf, Arc<File>>>,
}

impl Real {
    /// The default log at `path` through the handle held on it: the one [`Channels::hold_default`] opened,
    /// unless its file has been deleted (the handle is then released) or none is held; then the path is opened
    /// ([`default_log::open_for_append`], which makes nothing) and that handle is held. The new handle is held by
    /// the same call that made it, so two uses at once cannot each open one.
    fn default_log(&self, path: &Path) -> io::Result<Arc<File>> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(file) = held.get(path) {
            if !default_log::is_deleted(file)? {
                return Ok(Arc::clone(file));
            }
            // Released first: where the delete is not a POSIX one, a handle on the deleted file keeps its name
            // and blocks the install's remake. A daemon's output handle is a clone of this one, and a new file made
            // meanwhile is not what it writes.
            held.remove(path);
        }
        let file = Arc::new(default_log::open_for_append(path)?);
        held.insert(path.to_path_buf(), Arc::clone(&file));
        Ok(file)
    }
}

impl Os for Real {
    fn spawn(&self, mut cmd: cosca::Command) -> Result<Box<dyn Spawned>, cosca::error::Error> {
        Ok(Box::new(cmd.spawn().map_err(release_unreaped)?))
    }

    fn thread(&self, name: &str, f: Box<dyn FnOnce() + Send>) -> io::Result<JoinHandle<()>> {
        std::thread::Builder::new().name(name.to_string()).spawn(f)
    }

    fn open_log(&self, path: &Path, kind: LogKind) -> io::Result<File> {
        match kind {
            LogKind::Default => self.default_log(path)?.try_clone(),
            LogKind::Own => open_own(path),
        }
    }
}

impl Spawned for cosca::Child {
    fn containment(&self) -> Containment {
        cosca::Child::containment(self)
    }

    fn wait(&self) -> Result<ExitStatus, cosca::error::Error> {
        cosca::Child::wait(self)
    }

    fn try_wait(&self) -> Result<Option<ExitStatus>, cosca::error::Error> {
        cosca::Child::try_wait(self)
    }

    fn kill(&self) -> Result<(), cosca::error::Error> {
        cosca::Child::kill(self)
    }

    fn send_kill_tree(&self) -> Result<(), cosca::error::Error> {
        cosca::Child::send_kill_tree(self)
    }

    fn terminate_tree(&self, timeout: Option<Duration>) -> Result<(), AskError> {
        Ok(match timeout {
            Some(timeout) => self.terminate_tree_timeout(timeout),
            None => cosca::Child::terminate_tree(self),
        }?)
    }

    fn wait_tree_timeout(&self, timeout: Duration) -> Result<TreeDrain, cosca::error::Error> {
        cosca::Child::wait_tree_timeout(self, timeout)
    }
}

impl Channels for Real {
    fn hold_default(&self, path: &Path) -> io::Result<()> {
        self.default_log(path).map(drop)
    }

    fn append(&self, path: &Path, line: &str, kind: LogKind) -> io::Result<()> {
        match kind {
            LogKind::Default => append_line(&mut &*self.default_log(path)?, line),
            LogKind::Own => append_line(&mut open_own(path)?, line),
        }
    }

    fn event_log(&self, severity: Severity, line: &str) {
        eventlog::report(severity, line);
    }
}

/// The OS error code SCM is told for a refused spawn: the first one on the error's `source()`
/// chain ([`os_error_in`]), and `ERROR_FILE_NOT_FOUND` for a `NotFound` with no code anywhere. The
/// shim passes only argv, so
/// `std` searches `PATH` for a bare program name before `CreateProcessW` is called, and its miss is
/// `NotFound` with no code (a missing absolute path fails in `CreateProcessW`, with the code).
/// Nothing else on the spawn path makes a code-less `NotFound`.
pub(crate) fn spawn_error_code(e: &cosca::error::Error) -> Option<i32> {
    os_error_in(e).or_else(|| match e {
        cosca::error::Error::Io(io) if io.kind() == std::io::ErrorKind::NotFound => Some(ERROR_FILE_NOT_FOUND as i32),
        _ => None,
    })
}

/// Opens a `logs:` path of the daemon's own for appending, making the file but no folder, and refusing a link at its
/// name, as the default log is opened ([`default_log::open_appending`]): `install` judged the path as it was.
fn open_own(path: &Path) -> io::Result<File> {
    match default_log::open_appending(path, true)? {
        AppendOutcome::Opened(file) => Ok(file),
        AppendOutcome::Link => Err(advised(
            io::ErrorKind::Other,
            format!("{} is a link, which the daemon's log does not follow", path.display()),
            "Remove it, then start the daemon again",
        )),
    }
}

/// One `write` call, so another handle's appends cannot split the line.
fn append_line(out: &mut impl Write, line: &str) -> io::Result<()> {
    out.write_all(format!("{line}\n").as_bytes())
}

#[cfg(test)]
pub(crate) mod fake;

#[cfg(test)]
#[path = "os_tests.rs"]
mod os_tests;
