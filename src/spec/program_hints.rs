//! Where the program of a refused bare `command[0]` is, for the hints of the refusal.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use cosca::lookup::{self, ErrorPolicy};

use super::interpolate;
use super::vars::Vars;
use crate::error::{Error, Hint};

/// The `env` whose `PATH` the hints search: the one this host's daemon would have, whichever pass refuses the name.
/// `authored` is the manifest's as this host's backend merges it, not yet substituted. A value that does not
/// substitute is empty: nothing is found through it, and this process's `PATH` does not stand in for it.
pub(super) fn hint_env(authored: &BTreeMap<String, String>, vars: &Vars) -> BTreeMap<String, String> {
    let substituted = |value| interpolate::scalar(value, "env", vars).map_or_else(|_| String::new(), |it| it.text);
    authored
        .iter()
        .map(|(name, value)| (name.clone(), substituted(value)))
        .collect()
}

/// `err` with its hints, if it is the refusal of a bare `command[0]`; any other error comes back as it is. `env` is
/// [`hint_env`]'s. Only for an error that is reported, and only where this host would run the name: another platform's
/// means nothing here.
pub(super) fn with_hints(mut err: Error, env: &BTreeMap<String, String>, base_dir: &Path) -> Error {
    if let Error::BareCommand { program, hints, .. } = &mut err {
        *hints = hints_for(program, env, base_dir);
    }
    err
}

/// A lookup that fails gives no hint: the refusal is the error.
fn hints_for(program: &str, env: &BTreeMap<String, String>, base_dir: &Path) -> Vec<Hint<'static>> {
    let policy = ErrorPolicy::PASS_OVER_ANY;
    let mut hints = Vec::new();

    // `find` rather than a join, so that on Windows `rclone` finds `rclone.exe`. On POSIX it answers with a folder
    // too, hence `is_file`.
    let relative = format!("./{program}");
    let no_env = std::iter::empty::<(OsString, OsString)>();
    if let Ok(Some(beside)) = lookup::find(relative.as_ref(), Some(base_dir), no_env, &policy)
        && beside.file.is_file()
    {
        hints.push(Hint::new(format!(
            "`{program}` is found in the manifest directory; write `{relative}` to use a relative path"
        )));
    }

    // The manifest's `env` first: `find` takes the first `PATH` there is, by the host's own comparison of names.
    let env = env.iter().map(|(name, value)| (name.into(), value.into()));
    let env = env.chain(std::env::vars_os());
    if let Ok(Some(on_path)) = lookup::find(program.as_ref(), None, env, &policy) {
        hints.push(Hint::new(format!(
            "`{program}` is found on PATH as `{}`; use absolute path to skip lookup",
            on_path.file.display()
        )));
    }

    hints
}
