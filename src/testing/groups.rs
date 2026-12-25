//! Test groups: the tests that change real system state, gated by environment variables.
//!
//! - `GOETIA_TEST_<GROUP>`: unset or `1` runs the group's tests, `0` ignores them (skuld names the
//!   variable), any other value fails them.
//! - `GOETIA_TEST_<GROUP>_CONSENT`: a test in a group that runs fails unless this is exactly `1`
//!   (unset is `0`); any value but `0` and `1` fails it too. Set it only in a sandbox: a container,
//!   a VM or CI.
//! - A consented group on a host that is not elevated fails; it never skips.
//!
//! A test joins a group by taking its fixture: `#[fixture(scm_group)] _group: &Group`.
//!
//! A test that needs something a host may lack, and changes no system state, has a switch and no
//! consent: see `need`. So has a test that only reads this host's service manager: see
//! [`native_manager_enabled`].

use super::elevation::ELEVATED;

/// Witness that a group fixture passed; only the group fixtures build one.
pub struct Group(());

/// The switch of the tests that need `SeDebugPrivilege`, which an unelevated Windows host lacks.
pub(crate) const DEBUG_PRIVILEGE: &str = "GOETIA_TEST_DEBUG_PRIVILEGE";

/// The switch of the tests that make directories root owns and give files to other uids, or folders
/// Administrators own, which need an elevated token (root, or an Administrator shell). They change
/// nothing outside their own temporary directory, so there is no consent variable.
pub(crate) const ROOT_DIRS: &str = "GOETIA_TEST_ROOT_DIRS";

/// The switch of the tests that take a folder they make for one an untrusted account owns. For some elevated accounts
/// Windows makes Administrators the owner of every new folder.
pub(crate) const OWN_FOLDERS: &str = "GOETIA_TEST_OWN_FOLDERS";

/// A group's variable and what its tests do (for the consent message).
struct Spec {
    env: &'static str,
    what: &'static str,
}

const SCM: Spec = Spec {
    env: "GOETIA_TEST_SCM",
    what: "install, start, stop and remove real Windows services, register, run and remove real Task Scheduler \
           tasks (and their \\Goetia folder), write the real registry (service keys and scratch keys under \
           HKLM\\SOFTWARE), create local user accounts, write under %ProgramFiles% and %ProgramData%, take the \
           machine-wide install lock, and read the Windows Event Log",
};

const SYSTEMD: Spec = Spec {
    env: "GOETIA_TEST_SYSTEMD",
    what: "write unit files and drop-ins under /etc/systemd/system, enable, start, stop and remove real systemd \
           units, and run systemctl as root",
};

const LAUNCHD: Spec = Spec {
    env: "GOETIA_TEST_LAUNCHD",
    what: "write plists under /Library/LaunchDaemons and bootstrap, kickstart and boot out real launchd jobs as root",
};

/// Reads a test variable (a group's, its consent's, or a `need` switch): `Ok(None)` if unset,
/// `Ok(Some(flag))` for `1`/`0`, `Err` naming the variable and value otherwise.
fn switch(name: &str, var: &impl Fn(&str) -> Option<String>) -> Result<Option<bool>, String> {
    match var(name).as_deref() {
        None => Ok(None),
        Some("1") => Ok(Some(true)),
        Some("0") => Ok(Some(false)),
        Some(other) => Err(format!("{name} is {other:?}: set it to 0 or 1, or leave it unset")),
    }
}

/// The group variable and the consent variable of `group_var`, each read by [`switch`]: an invalid
/// value of either is an error whatever the other says.
fn read_group(group_var: &str, var: &impl Fn(&str) -> Option<String>) -> Result<(Option<bool>, Option<bool>), String> {
    Ok((switch(group_var, var)?, switch(&format!("{group_var}_CONSENT"), var)?))
}

/// Every variable of every group goetia knows, and the [`DEBUG_PRIVILEGE`], [`ROOT_DIRS`] and [`OWN_FOLDERS`]
/// switches, whether or not this OS has tests that use them. `Err` names the first invalid one.
pub(crate) fn validate_all(var: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    [SCM, SYSTEMD, LAUNCHD]
        .iter()
        .try_for_each(|spec| read_group(spec.env, &var).map(drop))?;
    [DEBUG_PRIVILEGE, ROOT_DIRS, OWN_FOLDERS]
        .iter()
        .try_for_each(|name| switch(name, &var).map(drop))
}

/// [`validate_all`] on this process's environment.
pub(crate) fn validate_environment() {
    if let Err(why) = validate_all(process_var) {
        eprintln!("error: {why}");
        std::process::exit(1);
    }
}

/// The rule behind every group: `Ok(false)` when `group_var` is `0`, `Ok(true)` when it is on and
/// consent is given, `Err` for an invalid value of either variable or for missing consent.
pub(crate) fn check_group(group_var: &str, var: impl Fn(&str) -> Option<String>) -> Result<bool, String> {
    let (group, consent) = read_group(group_var, &var)?;
    if group == Some(false) {
        return Ok(false);
    }
    if consent == Some(true) {
        return Ok(true);
    }
    Err(format!(
        "these tests change real system state and run only in a sandbox (a container, VM or CI); set \
         {group_var}_CONSENT=1 there to consent, or {group_var}=0 to turn the group off"
    ))
}

fn switched_off(var: &str) -> String {
    format!("{var}=0")
}

/// The `requires` of a test behind a switch variable (a group's, or [`DEBUG_PRIVILEGE`]): `Err` only
/// when `switch_var` is `0`. An invalid value is left to fail the test at setup, not skip it.
pub(crate) fn require_enabled(switch_var: &str, var: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    match switch(switch_var, &var) {
        Ok(Some(false)) => Err(switched_off(switch_var)),
        _ => Ok(()),
    }
}

/// A group's setup: [`check_group`]'s rule, then the host must be elevated. `what` says what the
/// group's tests do.
pub(crate) fn enter(
    group_var: &str,
    what: &str,
    var: impl Fn(&str) -> Option<String>,
    elevated: impl FnOnce() -> bool,
) -> Result<Group, String> {
    match check_group(group_var, var) {
        // skuld runs the body of a test whose `requires` failed when ignored tests are included
        // (`--run-ignored only`), so a group that is off refuses here as well.
        Ok(false) => Err(switched_off(group_var)),
        Ok(true) if elevated() => Ok(Group(())),
        Ok(true) => Err(format!(
            "the group {group_var} needs an elevated token (root, or an Administrator shell), which this \
             host's process lacks; set {group_var}=0 to turn it off"
        )),
        Err(why) => Err(format!("the group {group_var} runs tests that {what}: {why}")),
    }
}

/// Setup of a test that needs something the host may lack. Runs unless `switch_var` is `0`; fails
/// (naming the switch) when `holds` is `Ok(false)` (`missing` says what and how to provide it) or
/// `Err` (a failed probe, which does not prove the dependency absent). Never skips.
#[cfg(test)]
pub(crate) fn need(
    switch_var: &str,
    var: impl Fn(&str) -> Option<String>,
    missing: &str,
    holds: impl FnOnce() -> Result<bool, String>,
) -> Result<(), String> {
    // Not redundant with the fixture's `requires`: skuld runs an ignored test's body under
    // `--run-ignored only`, as in `enter`.
    if switch(switch_var, &var)? == Some(false) {
        return Err(switched_off(switch_var));
    }
    match holds() {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!("{missing}; or set {switch_var}=0 to opt out")),
        Err(probe) => Err(format!(
            "{probe} (the dependency may be present); or set {switch_var}=0 to opt out"
        )),
    }
}

/// The environment of this process. A value that is not Unicode is lossily decoded, so it is an
/// invalid value rather than an unset one.
pub(crate) fn process_var(name: &str) -> Option<String> {
    std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
}

/// Declares the fixture `$fixture` behind the switch `$switch`: `$enabled` ignores its tests when the
/// switch is `0`, and `$setup` is the fixture's body. `labels` are the labels of the tests that take it.
macro_rules! switched {
    ($(#[$meta:meta])* $fixture:ident, $enabled:ident, $switch:expr $(, labels = [$($label:ident),+])?; $output:ty = $setup:expr) => {
        fn $enabled() -> Result<(), String> {
            require_enabled($switch, process_var)
        }

        $(#[$meta])*
        #[skuld::fixture(requires = [$enabled] $(, labels = [$($label),+])?)]
        pub fn $fixture() -> Result<$output, String> {
            $setup
        }
    };
}

/// Declares the fixture `$fixture` of the group `$spec`. Every group needs an elevated token, so its
/// tests carry the [`ELEVATED`] label.
macro_rules! group {
    ($fixture:ident, $enabled:ident, $spec:expr) => {
        switched!(
            $fixture,
            $enabled,
            $spec.env,
            labels = [ELEVATED];
            Group = enter($spec.env, $spec.what, process_var, cosca::elevation::is_elevated)
        );
    };
}

/// The `requires` of a test that reads this host's service manager and changes nothing: ignored where the manager's
/// group is off, with no consent and no elevation.
pub fn native_manager_enabled() -> Result<(), String> {
    let spec = if cfg!(windows) {
        SCM
    } else if cfg!(target_os = "macos") {
        LAUNCHD
    } else {
        SYSTEMD
    };
    require_enabled(spec.env, process_var)
}

group!(scm_group, scm_enabled, SCM);
group!(systemd_group, systemd_enabled, SYSTEMD);
group!(launchd_group, launchd_enabled, LAUNCHD);

#[cfg(all(windows, test))]
switched!(
    /// Fixture of the tests that need `SeDebugPrivilege`; see the module doc of
    /// `backend::scm::kill::privilege_tests`.
    debug_privilege,
    debug_privilege_enabled,
    DEBUG_PRIVILEGE;
    () = need(
        DEBUG_PRIVILEGE,
        process_var,
        "this token does not hold SeDebugPrivilege; run with a token that does (an elevated one usually does)",
        crate::backend::scm::kill::holds_debug_privilege,
    )
);

#[cfg(all(windows, test))]
switched!(
    /// Fixture of the tests that take a folder they make for one an untrusted account owns.
    own_folders,
    own_folders_enabled,
    OWN_FOLDERS;
    () = need(
        OWN_FOLDERS,
        process_var,
        "the folders this account makes belong to an account goetia trusts (Administrators or SYSTEM), and these tests \
         need them to belong to the account itself; run them from a shell that is not elevated",
        crate::backend::scm::test_support::own_folders_are_untrusted,
    )
);

#[cfg(test)]
switched!(
    /// Fixture of the tests that make directories root owns, or folders Administrators own: they need an
    /// elevated token, and change nothing outside their own temporary directory.
    root_dirs,
    root_dirs_enabled,
    ROOT_DIRS;
    () = need(
        ROOT_DIRS,
        process_var,
        "this process is not elevated; run these tests as root (in a container, a VM or CI) or from an \
         Administrator shell",
        || Ok(cosca::elevation::is_elevated()),
    )
);

#[cfg(test)]
#[path = "groups_tests.rs"]
mod groups_tests;
