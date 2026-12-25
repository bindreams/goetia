//! Why a start that the service manager refused did not run: what goetia looks at after the refusal, and what it finds.
//!
//! The code the manager gave picks what is looked at, and the look says only what it saw. Where there is no such code,
//! where the look itself fails (an access refusal, say) or takes too long, and where it sees nothing wrong, there is no
//! [`Finding`], and the refusal stands as the manager gave it.
//!
//! A finding says what is there now, and never changes how the start ended or the exit code. It is given only where goetia
//! knows what the manager tried to run. That the daemon "did not start" is said only for a code that its program cannot
//! give itself.

use std::fs::Metadata;
use std::io;
use std::path::{Path, PathBuf};

use crate::backend::standby::within;
use crate::error::{AccountKey, Finding};
use crate::manager::Exit;
use crate::manager::budget::Deadline;

#[cfg_attr(windows, path = "diagnose/windows.rs")]
#[cfg_attr(not(windows), path = "diagnose/unix.rs")]
mod platform;

/// The code a service manager gave for a start that failed.
// Each platform makes its own manager's, and the tests make all.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartCode {
    /// How systemd says the main process of the start ended.
    Systemd(Exit),
    /// launchd's exit code 78 of a launch.
    Launchd78,
    /// The Win32 code that goetia-shim, which runs the command, stopped with.
    Shim(u32),
    /// What `StartServiceW` failed with.
    StartService(i32),
}

/// One look at what a start needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    /// The account exists.
    Account,
    /// The working directory exists and is one.
    Cwd,
    /// The program exists and, on Unix, can be executed.
    Program,
    /// The program, which Windows took for none, exists.
    ProgramFormat,
}

impl StartCode {
    /// What this code can be about, in the order the manager needs it.
    pub(crate) fn checks(self) -> &'static [Check] {
        match self {
            StartCode::Systemd(Exit::Code(200)) => &[Check::Cwd],
            StartCode::Systemd(Exit::Code(203)) => &[Check::Program],
            StartCode::Systemd(Exit::Code(217)) => &[Check::Account],
            StartCode::Systemd(_) => &[],
            StartCode::Launchd78 => &[Check::Cwd, Check::Program],
            StartCode::Shim(2 | 3) | StartCode::StartService(2) => &[Check::Program],
            StartCode::Shim(267) => &[Check::Cwd],
            StartCode::Shim(216) | StartCode::StartService(216) => &[Check::ProgramFormat],
            StartCode::StartService(1069) => &[Check::Account],
            StartCode::Shim(_) | StartCode::StartService(_) => &[],
        }
    }
}

/// What the manager started, as the checks look at it. What is absent is not looked at.
pub(crate) struct Start {
    /// The account it runs as, if that does not exist.
    pub(crate) missing_account: Box<dyn Fn() -> Option<AccountKey> + Send>,
    pub(crate) cwd: Cwd,
    /// Each file the manager may have taken for the program, in its order.
    pub(crate) programs: Vec<PathBuf>,
}

/// The directory the program was to start in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cwd {
    /// The manager's own, which is the root directory on Unix: the spec names none.
    Default,
    /// The spec's.
    Spec(PathBuf),
    /// Another than the spec says. It is not looked at, and nor is a path relative to it.
    Other,
}

impl Cwd {
    /// `spec`'s, if that is `held`, the one the manager says it used.
    pub(crate) fn used(spec: Option<&Path>, held: Option<&Path>) -> Cwd {
        match spec {
            _ if spec != held => Cwd::Other,
            Some(cwd) => Cwd::Spec(cwd.to_path_buf()),
            None => Cwd::Default,
        }
    }
}

/// The first thing the checks of `code` find wrong with `start`, if they find it before `deadline`, which is the start's
/// own and is cut short as [`Deadline::for_report`] says: a path can be on a network share that does not answer, and so
/// can a directory of accounts.
pub(crate) fn diagnose(code: StartCode, start: Start, deadline: Deadline) -> Option<Finding> {
    let checks = code.checks();
    if checks.is_empty() {
        return None;
    }
    within(deadline.for_report(), "the cause was found", move || {
        Ok(first_wrong(checks, &start))
    })
    .ok()
    .flatten()
}

fn first_wrong(checks: &[Check], start: &Start) -> Option<Finding> {
    checks.iter().find_map(|check| match check {
        Check::Account => (start.missing_account)().map(|account| Finding::AccountNotFound { account }),
        Check::Cwd => match &start.cwd {
            Cwd::Spec(cwd) => directory(cwd),
            Cwd::Default | Cwd::Other => None,
        },
        Check::Program => platform::program(&start.programs, &start.cwd),
        Check::ProgramFormat => format(&start.programs),
    })
}

/// What is wrong with `cwd`.
fn directory(cwd: &Path) -> Option<Finding> {
    let path = cwd.to_path_buf();
    match look(cwd)? {
        Seen::Nothing => Some(Finding::DirectoryMissing { path }),
        Seen::Something(found) => (!found.is_dir()).then_some(Finding::NotADirectory { path }),
    }
}

/// What is wrong with a program whose format Windows refused: the first of `programs` that is a file is it.
fn format(programs: &[PathBuf]) -> Option<Finding> {
    let is_file = |path: &&PathBuf| matches!(look(path), Some(Seen::Something(found)) if found.is_file());
    match programs.iter().find(is_file) {
        Some(path) => Some(Finding::NotAProgram { path: path.clone() }),
        None => missing(programs),
    }
}

/// That none of `programs` exists. The first stands for all.
fn missing(programs: &[PathBuf]) -> Option<Finding> {
    let first = programs.first()?;
    let none_exists = programs.iter().all(|path| matches!(look(path), Some(Seen::Nothing)));
    none_exists.then(|| Finding::ProgramMissing { path: first.clone() })
}

/// What stands at a path, its links followed.
enum Seen {
    Nothing,
    Something(Metadata),
}

/// Looks at `path`. `None` if that fails, which says nothing of what is there.
fn look(path: &Path) -> Option<Seen> {
    match std::fs::metadata(path) {
        Ok(found) => Some(Seen::Something(found)),
        // The second: something on the way to it is a file.
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Some(Seen::Nothing),
        Err(_) => None,
    }
}

#[cfg(test)]
#[path = "diagnose_tests.rs"]
mod diagnose_tests;
