//! What kept a service from starting.

use std::path::PathBuf;

use super::ScmSnapshot;
use crate::backend::InstalledService as _;
use crate::backend::scm::generate;
use crate::backend::scm::shim::embedded::shim_file;
use crate::backend::scm::shim::sweep::host_candidates;
use crate::diagnose::{Cwd, Start, StartCode, diagnose};
use crate::error::{AccountKey, Finding};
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

    /// The cause of a start that failed with `code`, where a look finds it. `missing_account` is the account the service
    /// runs as, if that does not exist.
    pub(in crate::backend::scm) fn cause(
        &self,
        code: StartCode,
        missing_account: Option<AccountKey>,
    ) -> Option<Finding> {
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
            &Start {
                missing_account: &|| missing_account.clone(),
                cwd: Cwd::used(cwd, cwd),
                programs,
            },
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
