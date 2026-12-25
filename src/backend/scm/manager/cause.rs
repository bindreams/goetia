//! What kept a service from starting.

use std::io;
use std::path::PathBuf;

use super::{ScmSnapshot, ShimAnswer};
use crate::backend::InstalledService as _;
use crate::backend::scm::generate;
use crate::backend::scm::shim::embedded::shim_file;
use crate::backend::scm::shim::sweep::host_candidates;
use crate::backend::scm::wait::FailedStart;
use crate::diagnose::{Cwd, Start, StartCode, diagnose};
use crate::error::{AccountKey, BoxError, Error, Finding, StartAccount, carried_composite};
use crate::manager::Exit;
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
    /// gives the account if it does not exist ([`Scm::logon_refused`](super::Scm::logon_refused)).
    pub(in crate::backend::scm) fn diagnosed(
        &self,
        failed: Error,
        answer: &ShimAnswer,
        deadline: Deadline,
        refused: impl FnOnce() -> Option<AccountKey>,
    ) -> Error {
        // What `StartServiceW` failed with.
        let explained = |source: BoxError, missing_account| -> BoxError {
            match source.downcast::<io::Error>() {
                Ok(refusal) => {
                    let code = refusal.raw_os_error().map(StartCode::StartService);
                    match self.explained(*refusal, code, missing_account, deadline) {
                        Ok(diagnosed) => Box::new(diagnosed),
                        Err(refusal) => Box::new(refusal),
                    }
                }
                Err(other) => other,
            }
        };
        failed.map_cause(|cause| match cause {
            Error::NotStarted {
                id,
                account: StartAccount::Manager(said),
            } => Error::NotStarted {
                id,
                account: StartAccount::Manager(match *said {
                    Error::RawOs { os } => {
                        let code = carried_composite::<FailedStart>(&os).and_then(|failed| failed.code(answer.kind));
                        Box::new(
                            self.explained(os, code, None, deadline)
                                .unwrap_or_else(|os| Error::RawOs { os }),
                        )
                    }
                    other => Box::new(other),
                }),
            },
            Error::ServiceLogonFailed { service, source } => Error::ServiceLogonFailed {
                service,
                source: explained(source, refused()),
            },
            Error::Os { what, path, source } => Error::Os {
                what,
                path,
                source: explained(source, None),
            },
            other => other,
        })
    }

    /// `refusal`, of a start that failed with `code`, as [`Error::Diagnosed`]; as it is where a look finds nothing.
    fn explained(
        &self,
        refusal: io::Error,
        code: Option<StartCode>,
        missing_account: Option<AccountKey>,
        deadline: Deadline,
    ) -> Result<Error, io::Error> {
        let Some((finding, code)) = code.and_then(|code| Some((self.cause(code, missing_account, deadline)?, code)))
        else {
            return Err(refusal);
        };
        Ok(Error::Diagnosed {
            finding,
            code: match code {
                StartCode::Shim(code) => Some(Exit::Code(code as i32)),
                _ => None,
            },
            refusal: Box::new(Error::RawOs { os: refusal }),
        })
    }

    /// The cause of a start that failed with `code`, where a look finds it. `missing_account` is the account the service
    /// runs as, if that does not exist.
    pub(in crate::backend::scm) fn cause(
        &self,
        code: StartCode,
        missing_account: Option<AccountKey>,
        deadline: Deadline,
    ) -> Option<Finding> {
        // Looked up already, so it takes none of the start's time.
        if let Some(account) = missing_account {
            return Some(Finding::AccountNotFound { account });
        }
        // The shim's code is about the daemon, and Windows' about the program it starts, which for a hosted daemon is
        // the shim.
        let (cwd, programs) = match code {
            StartCode::Shim(_) => {
                let Some(Daemon::Hosted(daemon)) = &self.daemon else {
                    return None;
                };
                (daemon.cwd.as_deref(), program_candidates(daemon.command.first()?))
            }
            _ => (None, self.image_candidates()),
        };
        diagnose(
            code,
            Start {
                missing_account: Box::new(|| None),
                cwd: Cwd::used(cwd, cwd),
                programs,
            },
            deadline,
        )
    }

    /// Each file SCM may start for the registered image, where goetia knows which one it was told to start.
    ///
    /// None for an image with a `%` in it: SCM expands variables with the system's environment, and goetia has another.
    fn image_candidates(&self) -> Vec<PathBuf> {
        match &self.image {
            Some(image) if !image.contains('%') && self.names_one_program(image) => {
                host_candidates(image).into_iter().map(PathBuf::from).collect()
            }
            _ => Vec::new(),
        }
    }

    /// Whether the command line `image` says where its program's path ends. One without quotes and with a blank does not:
    /// the blank can be in the path. There the first piece has to be a program goetia knows, the spec's own or a shim.
    ///
    /// A [`StandaloneShim`](crate::shim::StandaloneShim) can have any name, so a missing one that is registered with
    /// arguments and no quotes is not found, and the error is Windows' own.
    fn names_one_program(&self, image: &str) -> bool {
        let image = image.trim();
        let Some((first, _)) = image.split_once([' ', '\t']) else {
            return true;
        };
        let is_the_specs = matches!(&self.daemon, Some(Daemon::Native { program }) if program == first);
        let is_a_shim = || {
            first
                .rsplit(['\\', '/'])
                .next()
                .is_some_and(|name| shim_file(name).is_some())
        };
        image.starts_with('"') || is_the_specs || is_a_shim()
    }
}

/// Each file the shim may start for `program`, a full path as every spec's is.
fn program_candidates(program: &str) -> Vec<PathBuf> {
    host_candidates(&format!("\"{program}\""))
        .into_iter()
        .map(PathBuf::from)
        .collect()
}
