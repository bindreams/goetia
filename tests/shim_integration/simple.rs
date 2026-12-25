//! The `protocol: plain` conformance suite and round-trip tests, kept here
//! because they need a built shim. See `tests/scm_integration/managed.rs`
//! for the `protocol: native` analogues these mirror.

use std::collections::BTreeMap;

use goetia::backend::scm::manager::Scm;
use goetia::backend::scm::wait::{Armed, Observed, QueriedState, ScmActor as _, StopSeen, SystemScmActor, WantState};
use goetia::decide::Outcome;
use goetia::error::Error;
use goetia::manager::conformance;
use goetia::manager::{Budget, Installed, RunInFlight, ServiceManager as _, State};
use goetia::shim::{CheckPermissions, StandaloneShim};
use goetia::spec::{DaemonSpec, ServiceSpec};
use goetia::testing::service_fields;
use windows_service::service::ServiceAccess;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use crate::common::{
    LogDir, ShimGuard, UNIT_DIR_EXCLUSIVE, conformance_mk, fixture_command, fixture_command_with_exe, manager,
    simple_spec,
};
use crate::deny::Denied;
use crate::support::{self, Group, scm_group};

/// The label `tests/scm_integration/managed.rs` declares and documents, shared with it by label
/// *name*: both binaries drive the one SCM on the host.
#[skuld::label]
pub(crate) const SCM_DENIAL: skuld::Label;

fn seed_foreign(id: &str) {
    support::cmd::run(
        "sc.exe",
        &[
            "create",
            id,
            "binPath=",
            &support::current_exe_str(),
            "start=",
            "demand",
        ],
    )
    .expect_ok();
}

/// A hand-edit `sc config` can make without touching `Parameters`: change the display name. The
/// host command is not a candidate: `regenerate` keeps the installed one, so changing it is never a
/// conflict, while `DisplayName` is in the registration's `Display` and the blob cannot explain it.
fn hand_edit(id: &str) {
    let name = format!("{id} (hand-edited)");
    support::cmd::run("sc.exe", &["config", id, "DisplayName=", &name]).expect_ok();
}

// Step 1: conformance =================================================================================================

/// `SCM_DENIAL`: seeding `UNDETERMINED_ID` denies an elevated reader one service's
/// `Parameters` for the length of the run, which puts an `Undetermined` entry in every concurrent
/// `list()`.
#[skuld::test(labels = [SCM_DENIAL, UNIT_DIR_EXCLUSIVE], serial = SCM_DENIAL | UNIT_DIR_EXCLUSIVE)]
fn simple_passes_conformance(#[fixture(scm_group)] _group: &Group) {
    let logs = LogDir::new();
    let mgr = manager();
    // A foreign service runs no shim, so it needs no `ShimGuard`.
    let _foreign = support::ServiceGuard::new(conformance::FOREIGN_ID);
    // These guards drop after `run`'s uninstall and remove the pre-decode logs; make each before
    // its id's first write.
    let guards = std::cell::RefCell::new(BTreeMap::new());
    let guard = |id: &str| {
        if id == conformance::FOREIGN_ID {
            return;
        }
        guards
            .borrow_mut()
            .entry(id.to_string())
            .or_insert_with(|| ShimGuard::new(id));
    };
    let mk = |id: &str| {
        guard(id);
        conformance_mk(&logs, id)
    };

    seed_foreign(conformance::FOREIGN_ID);

    mgr.install(&mk(conformance::HAND_EDITED_ID), false)
        .expect("seed install for the hand-edit scenario");
    hand_edit(conformance::HAND_EDITED_ID);

    // Seed `UNDETERMINED_ID`, exactly as `tests/scm_integration/managed.rs` does: install
    // normally, then deny reading the one key that carries the marker.
    mgr.install(&mk(conformance::UNDETERMINED_ID), false)
        .expect("seed install for the undetermined scenario");
    let _undetermined_denied = Denied::parameters(conformance::UNDETERMINED_ID);

    conformance::run(&mgr, &mk);
}

// Step 2: round trip, start/stop/status, uninstall, list ==============================================================

#[skuld::test(labels = [SCM_DENIAL, UNIT_DIR_EXCLUSIVE], serial = SCM_DENIAL | UNIT_DIR_EXCLUSIVE)]
fn install_then_list_round_trips_without_the_source_file(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);

    let outcome = mgr.install(&spec, false).expect("install");
    assert!(matches!(outcome, Outcome::Create), "{outcome:?}");

    let installed = mgr.list().expect("list");
    let found = installed
        .into_iter()
        .find_map(|entry| match entry {
            Installed::Ours { spec: s, .. } if s.common().id.as_str() == id => Some(s),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{id} did not appear in list"));
    assert_eq!(found, spec, "round-tripped spec must equal the original exactly");

    let status = mgr.status(&spec.common().id).expect("status");
    assert_eq!(status.common().state, State::Stopped);
    assert!(!status.common().enabled);
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn start_stop_status_reflect_reality(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);
    let started = support::ConnectBack::listen();
    let spec = simple_spec(&id, fixture_command("report", &[&started.port().to_string()]), &logs);
    mgr.install(&spec, false).expect("install");

    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the fixture (spawned by the shim) to report running");
    let status = mgr.status(&spec.common().id).expect("status while running");
    assert_eq!(status.common().state, State::Running);
    let pid = status.common().pid.expect("protocol: plain reports the shim's own pid");

    // `DaemonStatus.pid`'s own doc comment promises this is
    // `goetia-shim.exe`'s pid, not the daemon's — SCM knows no
    // other process for this service. Confirm it names the shim, not the
    // fixture.
    let tasklist = support::cmd::run("tasklist.exe", &["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]);
    assert!(
        tasklist.ok() && tasklist.stdout.to_lowercase().contains("goetia-shim.exe"),
        "pid {pid} reported by status() is not goetia-shim.exe:\n{tasklist}"
    );

    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");
    let status = mgr.status(&spec.common().id).expect("status after stop");
    assert_eq!(status.common().state, State::Stopped);
}

#[skuld::test(labels = [SCM_DENIAL, UNIT_DIR_EXCLUSIVE], serial = SCM_DENIAL | UNIT_DIR_EXCLUSIVE)]
fn uninstall_leaves_nothing(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    mgr.install(&spec, false).expect("install");

    mgr.uninstall(&spec.common().id, RunInFlight::Stop).expect("uninstall");

    let query = support::cmd::run("sc.exe", &["query", &id]);
    assert!(!query.ok(), "service should no longer exist:\n{query}");

    let installed = mgr.list().expect("list");
    assert!(
        !support::may_account_for(&installed, &id),
        "uninstalled id must not appear in list"
    );
}

#[skuld::test(labels = [SCM_DENIAL, UNIT_DIR_EXCLUSIVE], serial = SCM_DENIAL | UNIT_DIR_EXCLUSIVE)]
fn list_ignores_foreign_services(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    // A foreign service runs no shim, so it needs no `ShimGuard`.
    let guard = support::ServiceGuard::new(&id);
    seed_foreign(guard.id());

    let mgr = manager();
    let installed = mgr.list().expect("list");
    assert!(
        !support::may_account_for(&installed, &id),
        "a foreign service must never appear in list"
    );
}

/// A program Windows cannot run: `start` fails and says so, and under it is the shim's line that says why, from the log it is in
/// alone. Once the program can run the same command starts it, and shows no log.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_command_that_cannot_run_shows_the_shims_line(#[fixture(scm_group)] _group: &Group) {
    for own_log in [false, true] {
        let id = support::random_test_id();
        let logs = LogDir::new();
        let _guard = ShimGuard::new(&id);
        let exe = logs.path().join("x.exe");
        std::fs::write(&exe, "not a program").expect("write the program");
        let command = fixture_command_with_exe(exe.to_str().expect("a UTF-8 path"), "report", &["1"]);
        let mut fields = service_fields(simple_spec(&id, command, &logs));
        if !own_log {
            fields.common.logs = None;
        }
        let spec = ServiceSpec::new(fields).map(DaemonSpec::from).expect("a spec");
        manager().install(&spec, false).expect("install");
        let start = || support::cmd::run(env!("CARGO_BIN_EXE_goetia"), &["daemon", "start", &id]);

        let failed = start();

        assert_eq!(failed.code, Some(1), "own log: {own_log}: {failed}");
        assert!(
            failed.stderr.starts_with(&format!(
                "[ERROR] `{id}` did not start: {} is not a program this Windows can run. (exit code 216)\n",
                exe.display()
            )),
            "own log: {own_log}: {failed}"
        );
        let places: Vec<&str> = failed
            .stderr
            .lines()
            .filter(|line| line.starts_with("    Last lines of ") || line.contains("gained no lines"))
            .collect();
        let own = format!("    Last lines of {} since the start:", logs.path_for(&id).display());
        let default = format!(r"\Goetia\logs\{id}.log since the start:");
        assert!(
            matches!(places.as_slice(), [place] if if own_log { *place == own } else { place.ends_with(&default) }),
            "own log: {own_log}: {failed}"
        );
        for of_another_place in ["could not be read", "was emptied"] {
            assert!(
                !failed.stderr.contains(of_another_place),
                "own log: {own_log}: {failed}"
            );
        }
        assert!(
            failed.stderr.lines().any(|line| line.starts_with("        ")
                && line.contains(": spawn ")
                && line.ends_with("(os error 216)")),
            "own log: {own_log}: {failed}"
        );

        std::fs::copy(support::current_exe_str(), &exe).expect("put a program there");
        let started = start().expect_ok();

        assert!(started.stdout.contains("started"), "own log: {own_log}: {started}");
        assert!(
            !started.stderr.contains("Last lines of"),
            "own log: {own_log}: {started}"
        );
    }
}

/// `goetia daemon start` of a service fails with `said` as the whole of its first line, and a wait is over with it.
#[track_caller]
fn assert_does_not_start(id: &str, said: &str) {
    let failed = support::cmd::run(env!("CARGO_BIN_EXE_goetia"), &["daemon", "start", id]);
    assert_eq!(failed.code, Some(1), "{failed}");
    assert!(
        failed
            .stderr
            .starts_with(&format!("[ERROR] `{id}` did not start: {said}\n")),
        "{failed}"
    );
}

/// The program is removed after the install. Once it is back the same command starts it.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_start_whose_program_is_gone_names_it(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let _guard = ShimGuard::new(&id);
    let exe = logs.path().join("the program.exe");
    std::fs::copy(support::current_exe_str(), &exe).expect("copy a program");
    let command = fixture_command_with_exe(exe.to_str().expect("a UTF-8 path"), "report", &["1"]);
    manager()
        .install(&simple_spec(&id, command, &logs), false)
        .expect("install");
    std::fs::remove_file(&exe).expect("remove the program");

    assert_does_not_start(&id, &format!("{} does not exist. (exit code 2)", exe.display()));

    std::fs::copy(support::current_exe_str(), &exe).expect("put the program back");
    support::cmd::run(env!("CARGO_BIN_EXE_goetia"), &["daemon", "start", &id]).expect_ok();
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_start_whose_cwd_is_gone_names_it(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let _guard = ShimGuard::new(&id);
    let cwd = logs.path().join("work here");
    std::fs::create_dir(&cwd).expect("make the cwd");
    let mut fields = service_fields(simple_spec(&id, fixture_command("report", &["1"]), &logs));
    fields.common.cwd = Some(cwd.clone());
    let spec = ServiceSpec::new(fields).map(DaemonSpec::from).expect("a spec");
    manager().install(&spec, false).expect("install");
    std::fs::remove_dir(&cwd).expect("remove the cwd");

    assert_does_not_start(
        &id,
        &format!("its `cwd` {} does not exist. (exit code 267)", cwd.display()),
    );

    std::fs::write(&cwd, "").expect("put a file there");
    assert_does_not_start(
        &id,
        &format!("its `cwd` {} is not a directory. (exit code 267)", cwd.display()),
    );

    std::fs::remove_file(&cwd).expect("remove the file");
    std::fs::create_dir(&cwd).expect("make the cwd again");
    support::cmd::run(env!("CARGO_BIN_EXE_goetia"), &["daemon", "start", &id]).expect_ok();
}

// The host the manager registers ======================================================================================

/// A host of another version is refused before anything is registered: the copy of the shim has
/// every occurrence of this crate's version in it replaced by a different one of the same length.
// Labelled but not serial: it takes the install lock, as every `protocol: plain` install does.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn install_refuses_host_of_another_version(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let dir = support::cleanup::DirGuard::new(tempfile::tempdir().expect("tempdir for the host copy").keep());
    let copy = dir.path().join("goetia-shim.exe");
    let _copy = support::cleanup::FileGuard::new(copy.clone());
    let _guard = ShimGuard::new(&id);

    let version = env!("CARGO_PKG_VERSION");
    let other: String = version
        .chars()
        .map(|c| {
            c.to_digit(10)
                .map_or(c, |d| char::from_digit((d + 1) % 10, 10).unwrap())
        })
        .collect();
    assert_ne!(other, version);
    let mut patched = std::fs::read(env!("CARGO_BIN_EXE_goetia-shim")).expect("read the shim");
    let mut replaced = 0;
    let mut at = 0;
    while at + version.len() <= patched.len() {
        if patched[at..at + version.len()] == *version.as_bytes() {
            patched[at..at + version.len()].copy_from_slice(other.as_bytes());
            replaced += 1;
            at += version.len();
        } else {
            at += 1;
        }
    }
    assert!(replaced > 0, "the shim holds its own version");
    std::fs::write(&copy, patched).expect("write the patched copy");

    let mgr = Scm::with_shim(StandaloneShim::new(copy, vec![]), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);

    match mgr.install(&spec, false) {
        Err(Error::ShimMarkerVersion { found, expected, .. }) => {
            assert_eq!((found, expected), (other, version.to_string()))
        }
        other => panic!("a host of another version must be refused, got {other:?}"),
    }
    let query = support::cmd::run("sc.exe", &["query", &id]);
    assert!(!query.ok(), "no service may be created:\n{query}");
}

/// A manager with no provider judges a service another provider's host runs: `status` and `list`
/// regenerate from the installed registration, whose host and arguments stay as they were.
#[skuld::test(labels = [SCM_DENIAL, UNIT_DIR_EXCLUSIVE], serial = SCM_DENIAL | UNIT_DIR_EXCLUSIVE)]
fn status_through_new_keeps_a_standalone_host(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let _guard = ShimGuard::new(&id);
    let with_args = Scm::with_shim(
        StandaloneShim::new(
            std::path::PathBuf::from(env!("CARGO_BIN_EXE_goetia-shim")),
            vec!["--probe".to_string()],
        ),
        CheckPermissions::Disable,
    );
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    with_args.install(&spec, false).expect("install");
    let installed = support::cmd::run("sc.exe", &["qc", &id]).expect_ok().stdout;
    assert!(installed.contains("--probe"), "{installed}");

    let bare = Scm::new();
    bare.status(&spec.common().id)
        .expect("status through a manager with no provider");
    let listed = bare.list().expect("list through a manager with no provider");

    assert!(
        listed
            .iter()
            .any(|entry| matches!(entry, Installed::Ours { spec: s, .. } if s.common().id.as_str() == id)),
        "{id} must be listed as ours: {listed:?}"
    );
    let after = support::cmd::run("sc.exe", &["qc", &id]).expect_ok().stdout;
    assert_eq!(after, installed, "status and list change nothing");
}

// Step 3: STOP_PENDING through teardown ===============================================================================

/// The shim reports `STOP_PENDING`, accepting no controls, from the moment it takes a stop until it
/// reports `STOPPED`; SCM would otherwise show the service as `RUNNING` throughout the teardown.
/// Fails if the shim stops reporting `STOP_PENDING`, or reports it with controls still accepted.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn the_shim_reports_stop_pending_then_stopped(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);
    let started = support::ConnectBack::listen();
    let spec = simple_spec(&id, fixture_command("report", &[&started.port().to_string()]), &logs);
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the fixture (spawned by the shim) to report running");

    let scm = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .expect("connect to the service manager");
    let service = scm
        .open_service(&id, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP)
        .expect("open the service");

    // Armed while RUNNING, which is outside the mask, so the first delivery is the stop's own.
    let mut actor = SystemScmActor::open(&id).expect("open the service for notifications");
    let armed = actor
        .arm(WantState::Stopped, Budget::Unbounded.start())
        .expect("arm the STOP_PENDING notification");
    assert!(
        matches!(armed, Armed::Registered(s) if s.state == QueriedState::Running),
        "the arm: {armed:?}"
    );
    service.stop().expect("send stop");
    let observed = actor
        .wait_callback(Budget::Unbounded.start())
        .expect("wait for the first state after a stop");
    assert_eq!(observed, Some(Observed::Pending), "the first state after a stop");
    // The shim reports STOP_PENDING with no control accepted; read from the notification, not queried,
    // as a fresh query can land on STOPPED, which also accepts nothing.
    assert_eq!(
        actor.delivered_controls_accepted(),
        0,
        "no control is accepted while stopping"
    );

    support::scm_wait::wait_for_stopped(&mut actor, &id, StopSeen::Pending);
}
