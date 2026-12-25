//! What kept a service from starting.

use std::path::{Path, PathBuf};

use super::ScmSnapshot;
use crate::backend::InstalledService as _;
use crate::backend::scm::generate;
use crate::backend::scm::shim::sweep::host_candidates;
use crate::diagnose::{Cwd, Start, StartCode, diagnose};
use crate::error::{AccountKey, Finding};
use crate::spec::DaemonFields;

/// What a service runs, for the look at why its start failed.
#[derive(Default)]
pub(in crate::backend::scm) struct Runs {
    /// The daemon that goetia-shim runs. `None` for a service that is its own program, and where the metadata cannot be
    /// read.
    pub(in crate::backend::scm) hosted: Option<DaemonFields>,
    /// The registered `ImagePath`, where it can be read.
    pub(in crate::backend::scm) image: Option<String>,
}

impl Runs {
    pub(super) fn of(snapshot: &ScmSnapshot) -> Self {
        Runs {
            hosted: snapshot
                .blob()
                .ok()
                .map(|blob| &blob.spec)
                .filter(|spec| generate::hosted(spec))
                .map(|spec| spec.common().clone()),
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
                let daemon = self.hosted.as_ref()?;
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

    /// Each file SCM may start for the registered image. None for one with a `%` in it: SCM expands variables with the
    /// system's environment, and goetia has another.
    fn image_candidates(&self) -> Vec<PathBuf> {
        match &self.image {
            Some(image) if !image.contains('%') => host_candidates(image).into_iter().map(PathBuf::from).collect(),
            _ => Vec::new(),
        }
    }
}

/// Each file the shim may start for `program`, which is looked for along `PATH` too if it is no full path: then there is
/// none to name.
fn program_candidates(program: &str) -> Vec<PathBuf> {
    if !Path::new(program).is_absolute() {
        return Vec::new();
    }
    host_candidates(&format!("\"{program}\""))
        .into_iter()
        .map(PathBuf::from)
        .collect()
}
