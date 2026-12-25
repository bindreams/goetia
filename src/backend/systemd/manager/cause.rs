//! What kept the program of a failed start from running.

use std::path::{Path, PathBuf};

use super::{Fragment, Systemd, UnitKind, dirs, identity_for, unit_name};
use crate::backend::InstalledService as _;
use crate::diagnose::{Cwd, Start, StartCode, diagnose};
use crate::error::{Error, Finding, StartAccount};
use crate::manager::Exit;
use crate::manager::budget::Deadline;
use crate::spec::DaemonSpec;

impl Systemd {
    /// `failed`, the failed start of `snapshot`'s service, with the cause of `exit` where a look finds it before
    /// `deadline`, the start's own.
    pub(super) fn diagnosed(
        &self,
        failed: Error,
        snapshot: &Fragment,
        exit: Option<Exit>,
        deadline: Deadline,
    ) -> Error {
        let Some((finding, code)) =
            exit.and_then(|exit| Some((self.finding(snapshot, StartCode::Systemd(exit), deadline)?, exit)))
        else {
            return failed;
        };
        failed.map_cause(|cause| match cause {
            Error::NotStarted {
                id,
                account: StartAccount::Manager(refusal),
            } => Error::NotStarted {
                id,
                account: StartAccount::Manager(Box::new(Error::Diagnosed {
                    finding,
                    code: Some(code),
                    refusal,
                })),
            },
            other => other,
        })
    }

    fn finding(&self, snapshot: &Fragment, code: StartCode, deadline: Deadline) -> Option<Finding> {
        if code.checks().is_empty() {
            return None;
        }
        let spec = &snapshot.blob().ok()?.spec;
        let held = self.held(snapshot.id().as_str())?;
        let common = spec.common();
        let user = held.runs_as(spec).then(|| common.user.clone());
        diagnose(
            code,
            Start {
                missing_account: Box::new(move || dirs::missing_account(user.as_ref()?)),
                cwd: Cwd::used(
                    common.cwd.as_deref(),
                    (!held.cwd.is_empty()).then_some(Path::new(&held.cwd)),
                ),
                programs: held.runs(spec).into_iter().collect(),
            },
            deadline,
        )
    }

    /// What systemd holds of `id`'s service. `None` where it does not say, and:
    /// - where it runs the service in a tree of its own, whose paths are not this system's;
    /// - where a program that ran can have ended with the code during the start itself: under any `Type=` but `exec`,
    ///   which can have several commands too, and while an `ExecStartPost=` runs.
    ///
    /// A drop-in that mounts something over one path (`BindPaths=`, `TemporaryFileSystem=`) is not seen here: what is
    /// looked at then is what this system has at that path.
    fn held(&self, id: &str) -> Option<Held> {
        const PROPERTIES: [&str; 7] = [
            "Type",
            "ExecStart",
            "ExecStartPost",
            "User",
            "WorkingDirectory",
            "RootDirectory",
            "RootImage",
        ];
        let unit = unit_name(id, UnitKind::Service);
        // systemd leaves out a command that a unit has none of.
        let mut shown = self
            .systemctl
            .show_with_optional(&unit, &PROPERTIES, &["ExecStart", "ExecStartPost"])
            .ok()?;
        let mut take = |property| shown.remove(property).unwrap_or_default();
        let own_tree = !take("RootDirectory").is_empty() || !take("RootImage").is_empty();
        let ends_at_exec = take("Type") == "exec" && take("ExecStartPost").is_empty();
        (!own_tree && ends_at_exec).then(|| Held {
            exec_start: take("ExecStart"),
            user: take("User"),
            cwd: take("WorkingDirectory"),
        })
    }
}

/// What systemd runs a service with, as `systemctl show` prints it. A drop-in, or a file that is not reloaded, can make
/// it differ from what the service's spec says, and then what is wrong with the spec's value is not why a start failed.
struct Held {
    exec_start: String,
    user: String,
    cwd: String,
}

impl Held {
    fn runs_as(&self, spec: &DaemonSpec) -> bool {
        identity_for(&spec.common().user).is_ok_and(|identity| identity.user == self.user)
    }

    /// The program of `spec`, if it is what systemd runs. systemd prints a path as it is, whatever is in it, so the text
    /// is compared with what it would print and not taken apart.
    fn runs(&self, spec: &DaemonSpec) -> Option<PathBuf> {
        // systemd drops the doubled slashes and `.` parts of a path, and so does `components`.
        let program: PathBuf = Path::new(spec.common().command.first()?).components().collect();
        self.exec_start
            .starts_with(&format!("{{ path={} ; argv[]=", program.display()))
            .then_some(program)
    }
}

#[cfg(test)]
#[path = "cause_tests.rs"]
mod cause_tests;
