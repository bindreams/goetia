//! What kept a service from starting.

use std::io;
use std::path::{Path, PathBuf};

use super::{ScmSnapshot, ShimAnswer};
use crate::backend::InstalledService as _;
use crate::backend::scm::generate;
use crate::backend::scm::shim::embedded::shim_name;
use crate::backend::scm::shim::sweep::host_candidates;
use crate::backend::scm::wait::FailedStart;
use crate::diagnose::{Cwd, Start, StartCode, diagnose};
use crate::error::{AccountKey, BoxError, Error, Finding, StartAccount, carried_composite};
use crate::manager::budget::Deadline;
use crate::spec::{DaemonFields, DaemonSpec};

/// What a service runs, for the look at why its start failed.
#[derive(Default)]
pub(in crate::backend::scm) struct Runs {
    /// The daemon as the spec says it, where the metadata can be read.
    pub(in crate::backend::scm) daemon: Option<Daemon>,
    /// The registered `ImagePath`, where it can be read.
    pub(in crate::backend::scm) image: Option<String>,
}

/// What runs a service's daemon.
pub(in crate::backend::scm) enum Daemon {
    /// goetia-shim, which is the service.
    Hosted(DaemonFields),
    /// SCM: the daemon is the service, and this is its program.
    Native { program: String },
}

impl Daemon {
    fn of(spec: &DaemonSpec) -> Option<Self> {
        let common = spec.common();
        Some(match generate::hosted(spec) {
            true => Daemon::Hosted(common.clone()),
            false => Daemon::Native {
                program: common.command.first()?.clone(),
            },
        })
    }
}

impl Runs {
    pub(super) fn of(snapshot: &ScmSnapshot) -> Self {
        Runs {
            daemon: snapshot.blob().ok().and_then(|blob| Daemon::of(&blob.spec)),
            image: snapshot
                .config()
                .ok()
                .map(|config| config.executable_path.to_string_lossy().into_owned()),
        }
    }

    /// `failed`, the failed start of a service that `answer` judged, with the cause of it where a look finds that before
    /// `deadline`. A logon that Windows refused also calls `refused`, which forgets the prompt's answer for the account and
    /// gives the account if the lookup found none ([`Scm::logon_refused`](super::Scm::logon_refused)).
    pub(in crate::backend::scm) fn diagnosed(
        &self,
        failed: Error,
        answer: &ShimAnswer,
        deadline: Deadline,
        refused: impl FnOnce() -> Option<AccountKey>,
    ) -> Error {
        // What `StartServiceW` failed with.
        let explained = |source: BoxError, find: &dyn Fn(StartCode) -> Option<Finding>| -> BoxError {
            match source.downcast::<io::Error>() {
                Ok(refusal) => {
                    let code = refusal.raw_os_error().map(StartCode::StartService);
                    match explained_os(*refusal, code, find) {
                        Ok(diagnosed) => Box::new(diagnosed),
                        Err(refusal) => Box::new(refusal),
                    }
                }
                Err(other) => other,
            }
        };
        let look = |code| self.cause(code, deadline);
        failed.map_cause(|cause| match cause {
            Error::NotStarted {
                id,
                account: StartAccount::Manager(said),
            } => Error::NotStarted {
                id,
                account: StartAccount::Manager(match *said {
                    Error::RawOs { os } => {
                        let code = carried_composite::<FailedStart>(&os).and_then(|failed| failed.code(answer.kind));
                        Box::new(explained_os(os, code, look).unwrap_or_else(|os| Error::RawOs { os }))
                    }
                    other => Box::new(other),
                }),
            },
            // The account has been looked up already, so naming it takes none of the start's time.
            Error::ServiceLogonFailed { service, source } => {
                let missing = refused().map(|account| Finding::AccountNotFound { account });
                Error::ServiceLogonFailed {
                    service,
                    source: explained(source, &|_| missing.clone()),
                }
            }
            Error::Os { what, path, source } => Error::Os {
                what,
                path,
                source: explained(source, &look),
            },
            other => other,
        })
    }

    /// The cause of a start that failed with `code`, where a look finds it.
    pub(in crate::backend::scm) fn cause(&self, code: StartCode, deadline: Deadline) -> Option<Finding> {
        diagnose(code, deadline, |_| {
            // The shim's code is about the daemon, and Windows' about the program it starts, which for a hosted daemon
            // is the shim.
            let (cwd, programs) = match code {
                StartCode::Shim(_) => {
                    let Some(Daemon::Hosted(daemon)) = &self.daemon else {
                        return None;
                    };
                    (daemon.cwd.as_deref(), program_candidates(daemon.command.first()?))
                }
                _ => (None, self.image_candidates()),
            };
            Some(Start {
                missing_account: None,
                cwd: Cwd::of(cwd),
                programs,
            })
        })
    }

    /// Each file SCM may start for the registered image, where goetia knows which one it was told to start.
    ///
    /// None for an image with a `%` in it: SCM expands variables with the system's environment, and goetia has another.
    /// None for one that is not a full path: SCM looks for it from another directory than goetia's.
    fn image_candidates(&self) -> Vec<PathBuf> {
        match &self.image {
            Some(image) if !image.contains('%') && self.names_one_program(image) => {
                let candidates = host_candidates(image);
                if !candidates.iter().all(|path| Path::new(path).is_absolute()) {
                    return Vec::new();
                }
                candidates.into_iter().map(PathBuf::from).collect()
            }
            _ => Vec::new(),
        }
    }

    /// Whether the command line `image` says where its program's path ends. One without quotes and with a blank does not:
    /// the blank can be in the path. There the first piece has to be a program goetia knows, the spec's own or a shim.
    ///
    /// A [`StandaloneShim`](crate::shim::StandaloneShim) can have any name, so one registered with arguments and no
    /// quotes is not looked for, and the error is Windows' own.
    fn names_one_program(&self, image: &str) -> bool {
        let image = image.trim();
        let Some((first, _)) = image.split_once([' ', '\t']) else {
            return true;
        };
        let is_the_specs = matches!(&self.daemon, Some(Daemon::Native { program }) if program == first);
        image.starts_with('"') || is_the_specs || shim_name(first).is_some()
    }
}

/// `refusal`, of a start that failed with `code`, as [`Error::Diagnosed`] with what `find` finds; as it is where that is
/// nothing.
fn explained_os(
    refusal: io::Error,
    code: Option<StartCode>,
    find: impl FnOnce(StartCode) -> Option<Finding>,
) -> Result<Error, io::Error> {
    let Some((finding, code)) = code.and_then(|code| Some((find(code)?, code))) else {
        return Err(refusal);
    };
    Ok(Error::Diagnosed {
        finding,
        code: code.into(),
        refusal: Box::new(Error::RawOs { os: refusal }),
    })
}

/// Each file the shim may start for `program`, a full path as every spec's is.
fn program_candidates(program: &str) -> Vec<PathBuf> {
    host_candidates(&format!("\"{program}\""))
        .into_iter()
        .map(PathBuf::from)
        .collect()
}
