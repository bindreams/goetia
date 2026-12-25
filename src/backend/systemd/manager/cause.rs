//! What kept the program of a failed start from running.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::discover::{RawState, raw_state};
use super::{Fragment, Systemd, UnitKind, task, unit_name, unit_path};
use crate::backend::InstalledService as _;
use crate::backend::bounded::Role;
use crate::backend::client::Wait;
use crate::diagnose::{Cwd, Start, StartCode, diagnose};
use crate::error::{Error, Finding, StartAccount};
use crate::manager::Exit;
use crate::manager::budget::Deadline;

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
        let code = exit.map(StartCode::Systemd);
        let Some((finding, code)) = code.and_then(|code| Some((self.finding(snapshot, code, deadline)?, code))) else {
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
                    code: code.into(),
                    refusal,
                })),
            },
            other => other,
        })
    }

    fn finding(&self, snapshot: &Fragment, code: StartCode, deadline: Deadline) -> Option<Finding> {
        diagnose(code, deadline, |deadline| {
            let common = snapshot.blob().ok()?.spec.common();
            (self.systemctl.shares_mounts() && self.runs_as_generated(snapshot, deadline)).then(|| Start {
                missing_account: Some(Box::new(move || self.getent.missing(&common.user, deadline))),
                cwd: Cwd::of(common.cwd.as_deref()),
                programs: common.command.first().map(PathBuf::from).into_iter().collect(),
            })
        })
    }

    /// Whether what systemd ran for `snapshot`'s service is what goetia generates for its spec, so that the spec's paths
    /// and account are those systemd used. `false` also where that cannot be told by `deadline`.
    ///
    /// The file is read again, after systemd's answer: the snapshot is from before the start.
    fn runs_as_generated(&self, snapshot: &Fragment, deadline: Deadline) -> bool {
        let id = snapshot.id().as_str();
        let unit = unit_name(id, UnitKind::Service);
        let wait = Wait::Bounded {
            role: Role::UncountedQuery,
            deadline,
        };
        let Ok(loaded) = self.systemctl.show(&unit, &Loaded::PROPERTIES, &[], wait) else {
            return false;
        };
        let generated = snapshot
            .blob()
            .ok()
            .and_then(|blob| task::regenerate(&blob.spec, snapshot).ok());
        match (raw_state(id), generated) {
            (Ok(RawState::Regular(text)), Some(units)) => text == units.service && Loaded(&loaded).is_file_of(id),
            _ => false,
        }
    }
}

/// What `systemctl show` says of where a unit's definition is from.
struct Loaded<'a>(&'a BTreeMap<String, String>);

impl Loaded<'_> {
    const PROPERTIES: [&'static str; 3] = ["FragmentPath", "DropInPaths", "NeedDaemonReload"];

    /// Where a package puts a drop-in for every service. goetia takes for granted that one there changes neither the tree
    /// that a service runs in nor its account. Fedora ships one, `10-timeout-abort.conf`.
    const PACKAGED_FOR_EVERY_SERVICE: &'static str = "/usr/lib/systemd/system/service.d/";

    /// Whether systemd holds the service `id` as goetia's file for it says: loaded from that file, and not changed since,
    /// with no drop-in but a package's for every service.
    ///
    /// `NeedDaemonReload` compares the file's modification time with the time of the load. So a file that was put back with
    /// its old date, and no `daemon-reload` after it, passes for the one that systemd runs.
    fn is_file_of(&self, id: &str) -> bool {
        let is = |property, value: &str| self.0.get(property).is_some_and(|shown| shown == value);
        // systemctl puts a path with a blank in it in quotes, and so it is refused.
        let dropins = self.0.get("DropInPaths").map(|paths| paths.split_whitespace());
        is("FragmentPath", &unit_path(id, UnitKind::Service).display().to_string())
            && is("NeedDaemonReload", "no")
            && dropins.is_some_and(|mut paths| paths.all(|path| path.starts_with(Self::PACKAGED_FOR_EVERY_SERVICE)))
    }
}

#[cfg(test)]
#[path = "cause_tests.rs"]
mod cause_tests;
