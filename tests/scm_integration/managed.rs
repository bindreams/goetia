//! `protocol: native` integration tests against a real SCM. See the module doc
//! comment on `goetia::backend::scm::manager` for the five traps these
//! cover, and `fixture.rs` for the daemon process every spec here runs.

use std::collections::BTreeMap;
use std::process::Command;
use std::time::Duration;

use goetia::backend::scm::manager::Scm;
use goetia::decide::Outcome;
use goetia::error::{Error, RecordHolder};
use goetia::manager::conformance;
use goetia::manager::{Budget, Installed, RunInFlight, ServiceManager as _, State};
use goetia::shim::CheckPermissions;
use goetia::spec::{AccountId, DaemonFields, DaemonSpec, Id, Protocol, Restart, ServiceFields, ServiceSpec, User};
use goetia::testing::{EVENT_SOURCE_KEY, EVENT_TYPES_SUPPORTED, FakeProvider, command, service_fields, shown_sid};
use windows_service::service::ServiceAccess;
use windows_service::service_manager::{ServiceManager as WinServiceManager, ServiceManagerAccess};
use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, RegType};

use crate::common::{self, conformance_mk, fixture_command};
use crate::deny::Denied;
use crate::install_helper::INSTALL_AS;
use crate::support::raw_registry::{create_link, create_raw_key, set_raw_value};
use crate::support::registry::{
    create_parameters_key, parameters_key, service_key, try_parameters_key, try_service_key,
};
use crate::support::{self, ConnectBack, Group, ScratchKey, ServiceGuard, scm_group};
use crate::tasks::{assert_places_nothing, service_as, task_as};

/// Held by every test that denies an elevated reader something under
/// `HKLM\SYSTEM\CurrentControlSet\Services` (the `Parameters` key or a service object), by every
/// test whose assertion reads the aggregate `list` entry (`support::may_account_for`), by
/// `tests/cli_binary.rs`'s `list` test, and by the tests here and in `tests/shim_integration` that
/// install, rewrite or uninstall a service and read it back through `list`, so they take turns
/// rather than race. The hazards:
///
/// - Two concurrent unreadable services make `list` report one nameless `Undetermined` entry
///   instead of a named one, so a deny test's lookup of its own service by name fails.
/// - A negative assertion that counts the aggregate fails while any service is denied.
/// - A service-object denial makes a concurrent `list` report an error for that service, which
///   `cli_binary`'s `list_json` refuses.
///
/// Shared with `tests/shim_integration` and `tests/cli_binary.rs` by label *name*: skuld serializes
/// across processes by it, and all three drive the one SCM on the host.
#[skuld::label]
const SCM_DENIAL: skuld::Label;

/// Held by every test here that takes the machine-wide install lock (a `protocol: plain` install),
/// which the lock tests in `src/backend/scm/shim/lock_tests.rs` and `tests/shim_integration` poll
/// for who holds it. Shared with both by label *name*.
#[skuld::label]
pub(crate) const UNIT_DIR_EXCLUSIVE: skuld::Label;

fn id_of(s: &str) -> Id {
    Id::try_from(s).expect("random_test_id/short local ids are valid Ids")
}

/// A fresh, installed `protocol: native` service at `id`, with no ports wired up.
pub(crate) fn install_native(mgr: &Scm, id: &str) -> DaemonSpec {
    // The command is `conformance_mk`'s; the protocol is stated here, not inherited from it.
    let fields = ServiceFields {
        protocol: Protocol::Native,
        ..service_fields(conformance_mk(id))
    };
    let spec = DaemonSpec::from(ServiceSpec::new(fields).expect("a valid spec"));
    mgr.install(&spec, false).expect("install");
    spec
}

pub(crate) fn seed_foreign(id: &str) {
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

/// A hand-edit `sc config` can make without touching `Parameters`: append an
/// argument to the command line. Changes the registration's `Arguments` line,
/// which the embedded blob cannot explain — the Windows analogue of a
/// unit-file `MemoryMax=8G` a spec-level diff would render invisible.
fn hand_edit(id: &str) {
    let mutated = format!("\"{}\" --hand-edited", support::current_exe_str());
    support::cmd::run("sc.exe", &["config", id, "binPath=", &mutated]).expect_ok();
}

// Step 1: conformance =================================================================================================

/// `SCM_DENIAL`: seeding `UNDETERMINED_ID` denies an elevated reader one service's
/// `Parameters` for the length of the run, which puts an `Undetermined` entry naming that id in
/// every concurrent `list()` (a nameless aggregate if another service is unreadable too).
#[skuld::test(labels = [SCM_DENIAL], serial = SCM_DENIAL)]
fn scm_passes_conformance(#[fixture(scm_group)] _group: &Group) {
    let _foreign_guard = ServiceGuard::new(conformance::FOREIGN_ID);
    seed_foreign(conformance::FOREIGN_ID);

    let mgr = Scm::new();
    let _hand_edited_guard = ServiceGuard::new(conformance::HAND_EDITED_ID);
    mgr.install(&conformance_mk(conformance::HAND_EDITED_ID), false)
        .expect("seed install for the hand-edit scenario");
    hand_edit(conformance::HAND_EDITED_ID);

    // Seed `UNDETERMINED_ID`: install normally, then deny reading the one key that carries the
    // marker. An explicit `Deny` ACE stops the elevated reader too (see `deny.rs`), so the read
    // that would classify this id never completes. The deny is declared last so it is lifted
    // before `sc delete` runs; cleanup is ours, not `run`'s.
    let _undetermined_guard = ServiceGuard::new(conformance::UNDETERMINED_ID);
    mgr.install(&conformance_mk(conformance::UNDETERMINED_ID), false)
        .expect("seed install for the undetermined scenario");
    let _undetermined_denied = Denied::parameters(conformance::UNDETERMINED_ID);

    conformance::run(&mgr, &conformance_mk);
}

// Step 2: round trip, conflict, start/stop/status, uninstall, list ====================================================

#[skuld::test(labels = [SCM_DENIAL], serial = SCM_DENIAL)]
fn install_then_list_round_trips_without_the_source_file(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);

    let mut env = BTreeMap::new();
    env.insert("GOETIA_TEST_KEY".to_string(), "value".to_string());
    let spec = ServiceSpec::new({
        let base = support::base_fields(&id, fixture_command(&id, 1, 1, "plain"));
        ServiceFields {
            common: DaemonFields { env, ..base.common },
            ..base
        }
    })
    .map(DaemonSpec::from)
    .unwrap();

    let outcome = mgr.install(&spec, false).expect("install");
    assert!(matches!(outcome, Outcome::Create), "{outcome:?}");

    // There is no manifest file for SCM to begin with — the whole spec's
    // survival depends on the `Parameters` blob in the registry.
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

/// SCM matches service names case-insensitively, so a request for `ID` reaches the service
/// installed as `id`. Neither `install` (forced or not) nor `preview_install` may write over it.
#[skuld::test(labels = [SCM_DENIAL], serial = SCM_DENIAL)]
fn a_differently_cased_id_is_refused_and_leaves_the_service_unchanged(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let upper = id.to_uppercase();
    let _guard = ServiceGuard::new(&id);
    let _upper_guard = ServiceGuard::new(&upper);
    let installed = install_native(&mgr, &id);

    let requested = ServiceSpec::new({
        let base = service_fields(installed.clone());
        ServiceFields {
            common: DaemonFields {
                id: id_of(&upper),
                ..base.common
            },
            ..base
        }
    })
    .map(DaemonSpec::from)
    .unwrap();
    let expected = Outcome::RefuseOtherDaemon { installed: id_of(&id) };

    assert_eq!(mgr.preview_install(&requested).expect("preview_install"), expected);
    for force in [false, true] {
        assert_eq!(
            mgr.install(&requested, force).expect("install"),
            expected,
            "force={force}"
        );
    }

    let after = mgr
        .list()
        .expect("list")
        .into_iter()
        .find_map(|entry| match entry {
            Installed::Ours { spec, .. } if spec.common().id.as_str().eq_ignore_ascii_case(&id) => Some(spec),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{id} did not appear in list"));
    assert_eq!(after, installed, "the installed service must not be written over");
}

/// `apply` restates the start type the service has when it updates one, because `change_config`
/// always sends a real `dwStartType`. An update that restated the create default instead would undo
/// `enable` here, silently. `enable` rather than `disable` is the one to pin: a fresh service is
/// already demand-start, so a service reset to the default would still read as disabled.
#[skuld::test]
fn an_update_keeps_the_start_type_enable_set(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let command = fixture_command(&id, 1, 1, "plain");
    let spec = ServiceSpec::new(support::base_fields(&id, command.clone()))
        .map(DaemonSpec::from)
        .unwrap();
    mgr.install(&spec, false).expect("install");
    mgr.enable(&spec.common().id).expect("enable");
    assert!(
        mgr.status(&spec.common().id)
            .expect("status after enable")
            .common()
            .enabled
    );

    let changed = ServiceSpec::new({
        let base = support::base_fields(&id, command);
        ServiceFields {
            common: DaemonFields {
                env: BTreeMap::from([("GOETIA_TEST_KEY".to_string(), "value".to_string())]),
                ..base.common
            },
            ..base
        }
    })
    .map(DaemonSpec::from)
    .unwrap();
    let outcome = mgr.install(&changed, false).expect("install the changed spec");
    assert!(matches!(outcome, Outcome::Update { .. }), "{outcome:?}");

    assert!(
        mgr.status(&spec.common().id)
            .expect("status after the update")
            .common()
            .enabled,
        "the update must not reset the start type `enable` set"
    );
}

#[skuld::test]
fn sc_config_binpath_change_is_detected_as_conflict(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);

    hand_edit(&id);

    let outcome = mgr
        .install(&spec, false)
        .expect("install over a hand-edited artifact must not error");
    match outcome {
        Outcome::Conflict { artifact_diff, .. } => assert!(!artifact_diff.is_empty(), "conflict must carry a diff"),
        other => panic!("expected Conflict, got {other:?}"),
    }

    let forced = mgr.install(&spec, true).expect("forced install");
    assert!(
        !matches!(forced, Outcome::Conflict { .. }),
        "force must resolve it: {forced:?}"
    );
}

#[skuld::test]
fn start_stop_status_reflect_reality(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let started = ConnectBack::listen();
    let stopped = ConnectBack::listen();
    let spec = ServiceSpec::new(support::base_fields(
        &id,
        fixture_command(&id, started.port(), stopped.port(), "plain"),
    ))
    .map(DaemonSpec::from)
    .unwrap();
    mgr.install(&spec, false).expect("install");

    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the fixture to report SERVICE_RUNNING");
    let status = mgr.status(&spec.common().id).expect("status while running");
    assert_eq!(status.common().state, State::Running);
    assert!(
        status.common().pid.is_some(),
        "protocol: native reports the daemon's own pid, not a shim's"
    );

    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");
    stopped.accept("the fixture to handle SERVICE_CONTROL_STOP");
    let status = mgr.status(&spec.common().id).expect("status after stop");
    assert_eq!(status.common().state, State::Stopped);
}

// kill ================================================================================================================

/// The fixture as a daemon that reports in on every start, under `restart`. `on-failure`, not
/// `always`: SCM's recovery actions are what restart a service whose process was terminated.
pub(crate) fn reporting(id: &str, restart: Restart, started: &ConnectBack, stopped: &ConnectBack) -> DaemonSpec {
    ServiceSpec::new(ServiceFields {
        restart,
        restart_delay: Some(Duration::from_secs(1)),
        ..support::base_fields(id, fixture_command(id, started.port(), stopped.port(), "plain"))
    })
    .map(DaemonSpec::from)
    .unwrap()
}

#[skuld::test]
fn a_killed_on_failure_daemon_comes_back_with_a_new_pid(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let (started, stopped) = (ConnectBack::listen(), ConnectBack::listen());
    let spec = reporting(&id, Restart::OnFailure, &started, &stopped);
    mgr.install(&spec, false).expect("install");

    support::kill::a_killed_daemon_comes_back_with_a_new_pid(&mgr, &spec.common().id, &started);
}

#[skuld::test]
fn a_killed_never_restart_daemon_stays_down(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let (started, stopped) = (ConnectBack::listen(), ConnectBack::listen());
    let spec = reporting(&id, Restart::Never, &started, &stopped);
    mgr.install(&spec, false).expect("install");

    support::kill::a_killed_daemon_that_never_restarts_stays_down(&mgr, &spec.common().id, &started, &|| {
        let scm = WinServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).expect("open SCM");
        let service = scm
            .open_service(&id, ServiceAccess::QUERY_CONFIG)
            .expect("open the service to read its failure actions");
        let configured = service.get_failure_actions().expect("failure actions");
        assert!(
            configured.actions.is_none_or(|actions| actions.is_empty()),
            "the service has failure actions configured"
        );
    });
}

/// After `kill`, `start` sees the restart the recovery action made, or makes it now: the service is
/// `STOPPED` while SCM waits out the action's delay, and a `start` from there starts it.
#[skuld::test]
fn a_start_after_a_kill_sees_the_restart(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let (started, stopped) = (ConnectBack::listen(), ConnectBack::listen());
    let spec = ServiceSpec::new(ServiceFields {
        restart: Restart::OnFailure,
        restart_delay: Some(Duration::from_secs(5)),
        ..support::base_fields(&id, fixture_command(&id, started.port(), stopped.port(), "plain"))
    })
    .map(DaemonSpec::from)
    .unwrap();
    mgr.install(&spec, false).expect("install");

    support::kill::a_start_after_a_kill_sees_the_restart(&mgr, &spec.common().id, &started);
}

#[skuld::test]
fn killing_a_stopped_service_is_not_running(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let (started, stopped) = (ConnectBack::listen(), ConnectBack::listen());
    let spec = reporting(&id, Restart::Never, &started, &stopped);
    mgr.install(&spec, false).expect("install");
    let get_manager = || -> goetia::Result<Box<dyn goetia::manager::ServiceManager>> { Ok(Box::new(Scm::new())) };

    support::kill::killing_a_stopped_daemon_is_not_running(&get_manager, &spec.common().id);

    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the fixture to report SERVICE_RUNNING");
    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");
    stopped.accept("the fixture to handle SERVICE_CONTROL_STOP");
    support::kill::killing_a_stopped_daemon_is_not_running(&get_manager, &spec.common().id);
}

#[skuld::test(labels = [SCM_DENIAL], serial = SCM_DENIAL)]
fn uninstall_leaves_nothing(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);

    mgr.uninstall(&spec.common().id, RunInFlight::Stop).expect("uninstall");

    support::scm_wait::wait_for_record_gone(&id);

    let installed = mgr.list().expect("list");
    assert!(
        !support::may_account_for(&installed, &id),
        "uninstalled id must not appear in list"
    );
}

#[skuld::test(labels = [SCM_DENIAL], serial = SCM_DENIAL)]
fn list_ignores_foreign_services(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    seed_foreign(guard.id());

    let mgr = Scm::new();
    let installed = mgr.list().expect("list");
    assert!(
        !support::may_account_for(&installed, &id),
        "a foreign service must never appear in list"
    );
}

// Step 3: uninstall then immediate reinstall ==========================================================================

#[skuld::test]
fn uninstall_then_immediate_reinstall_succeeds(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let started = ConnectBack::listen();
    let stopped = ConnectBack::listen();
    let spec = ServiceSpec::new(support::base_fields(
        &id,
        fixture_command(&id, started.port(), stopped.port(), "plain"),
    ))
    .map(DaemonSpec::from)
    .unwrap();

    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the fixture to report SERVICE_RUNNING");

    // Uninstalling a *running* service is the real test of
    // delete-after-stop: `delete` must not run until a confirmed stop, or the service survives
    // and the immediate reinstall below is refused (`Error::MarkedForDeletion`).
    mgr.uninstall(&spec.common().id, RunInFlight::Stop)
        .expect("uninstall a running service");
    stopped.accept("the fixture to handle SERVICE_CONTROL_STOP as part of uninstall");

    let outcome = mgr.install(&spec, false).expect("immediate reinstall");
    assert!(matches!(outcome, Outcome::Create), "{outcome:?}");
}

/// A handle in another program keeps the record of an uninstalled service, and until it closes SCM answers every read of
/// it as for an installed one. An install of the id, as the same service or as a task, still has everything to make.
#[skuld::test]
fn an_uninstalled_service_that_a_handle_keeps_is_not_installed_for_an_install(#[fixture(scm_group)] _group: &Group) {
    // A task's preview asks for the shim host.
    let mgr = support::stock_shim_manager();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);
    let kept = support::opened_elsewhere(&id);
    mgr.uninstall(&spec.common().id, RunInFlight::Stop).expect("uninstall");
    kept.query_status().expect("the handle keeps the record");

    let service = mgr.preview_install(&spec).expect("preview the service");
    let task = mgr
        .preview_install(&task_as(&spec.common().id, User::Root, None))
        .expect("preview a task of the id");
    drop(kept);
    let installed = mgr.install(&spec, false).expect("install once the handle is closed");

    assert!(matches!(service, Outcome::Create), "{service:?}");
    assert!(matches!(task, Outcome::Create), "{task:?}");
    assert!(matches!(installed, Outcome::Create), "{installed:?}");
    let again = mgr.preview_install(&spec).expect("preview what is installed now");
    assert!(matches!(again, Outcome::UpToDate), "{again:?}");
}

/// Asserts that `answer`, what `verb` of `id` gave, refuses goetia's own service that was deleted while it runs.
#[track_caller]
pub(crate) fn assert_kept_by_the_service(verb: &str, answer: &Result<Outcome, Error>, id: &str) {
    assert!(
        matches!(
            answer,
            Err(Error::MarkedForDeletion { id: refused, kept_by: RecordHolder::Service }) if refused == id
        ),
        "{verb}: {answer:?}"
    );
}

/// A service another program deleted while it runs keeps running, so there is no installing over it until it stops.
#[skuld::test]
fn an_install_over_a_running_service_marked_for_deletion_is_refused_until_it_stops(
    #[fixture(scm_group)] _group: &Group,
) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let (started, stopped) = (ConnectBack::listen(), ConnectBack::listen());
    let spec = reporting(&id, Restart::Never, &started, &stopped);
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the fixture to report SERVICE_RUNNING");
    support::cmd::run("sc.exe", &["delete", &id]).expect_ok();

    let answers = [
        ("install", mgr.install(&spec, false)),
        ("install --force", mgr.install(&spec, true)),
        ("diff", mgr.preview_install(&spec)),
    ];

    for (verb, answer) in answers {
        assert_kept_by_the_service(verb, &answer, &id);
    }
    // One that runs the shim host is refused before it places the host.
    let shim = command(env!("CARGO_BIN_EXE_goetia-shim"));
    let (provider, calls) = FakeProvider::new(shim.clone(), shim);
    let hosted = Scm::with_shim(provider, CheckPermissions::Disable)
        .install(&service_as(&spec.common().id, Protocol::Plain), false);
    assert_kept_by_the_service("install of a plain service", &hosted, &id);
    assert_places_nothing(&calls.lock().unwrap());
    // The marker alone makes it goetia's, so metadata that does not decode changes nothing.
    let parameters = parameters_key(&id, KEY_READ | KEY_WRITE);
    let metadata: String = parameters.get_value("Spec").expect("read Spec");
    parameters
        .set_value("Spec", &"not valid base64".to_string())
        .expect("overwrite Spec");
    let undecodable = [
        ("install", mgr.install(&spec, false)),
        ("install --force", mgr.install(&spec, true)),
        ("diff", mgr.preview_install(&spec)),
    ];
    parameters.set_value("Spec", &metadata).expect("put Spec back");
    for (verb, answer) in undecodable {
        assert_kept_by_the_service(&format!("{verb} over undecodable metadata"), &answer, &id);
    }
    // An id that differs in case finds the same service, which is another daemon's to that id.
    let upper = reporting(&id.to_uppercase(), Restart::Never, &started, &stopped);
    let other = mgr.preview_install(&upper).expect("preview the id in upper case");
    assert!(matches!(other, Outcome::RefuseOtherDaemon { .. }), "{other:?}");
    // With no marker it is not goetia's, and `goetia daemon stop` would refuse it.
    let marker: String = parameters.get_value("Marker").expect("read Marker");
    parameters.delete_value("Marker").expect("delete Marker");
    let foreign = [
        ("install", mgr.install(&spec, false)),
        ("install --force", mgr.install(&spec, true)),
        ("diff", mgr.preview_install(&spec)),
    ];
    parameters.set_value("Marker", &marker).expect("put Marker back");
    for (verb, answer) in foreign {
        assert!(
            matches!(&answer, Ok(Outcome::RefuseForeign { .. })),
            "{verb} of a service with no marker: {answer:?}"
        );
    }
    // What the error says to do.
    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");
    stopped.accept("the fixture to handle SERVICE_CONTROL_STOP");
    let installed = mgr.install(&spec, false).expect("re-run install");
    assert!(matches!(installed, Outcome::Create), "{installed:?}");
}

/// A service whose own key denies the reader is not known to be marked, and is classified as any other. One of goetia's
/// is known as its own, and cannot be compared: the denied key also holds its `Environment`.
#[skuld::test(labels = [SCM_DENIAL], serial)]
fn an_install_reads_a_service_whose_own_key_denies_the_reader(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let (ours, foreign) = (support::random_test_id(), support::random_test_id());
    let _guards = [ServiceGuard::new(&ours), ServiceGuard::new(&foreign)];
    let spec = install_native(&mgr, &ours);
    seed_foreign(&foreign);
    let _denied = [Denied::service_key(&ours), Denied::service_key(&foreign)];
    let blocked = try_service_key(&foreign, KEY_READ).expect_err("the deny ACE applies");
    assert_eq!(blocked.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32), "{blocked:?}");

    let of_foreign = mgr.preview_install(&conformance_mk(&foreign));
    let of_ours = mgr.preview_install(&spec);

    assert!(
        matches!(&of_foreign, Ok(Outcome::RefuseForeign { .. })),
        "{of_foreign:?}"
    );
    assert!(matches!(&of_ours, Ok(Outcome::RefuseUnusable { .. })), "{of_ours:?}");
}

// Step 4: uninstall reports a service that will not stop, leaves it disabled, and is re-runnable ======================

#[skuld::test]
fn uninstall_errors_when_service_will_not_stop(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let started = ConnectBack::listen();
    // `refuse-stop`: the fixture reports RUNNING with an empty
    // `controls_accepted`, so the service reads RUNNING without accepting
    // STOP, and `uninstall` fails at once (a state it can see), not on a
    // wait that has to time out (this project forbids time-based sync).
    let spec = ServiceSpec::new(support::base_fields(
        &id,
        fixture_command(&id, started.port(), 1, "refuse-stop"),
    ))
    .map(DaemonSpec::from)
    .unwrap();

    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the fixture to report SERVICE_RUNNING");

    let err = mgr
        .uninstall(&spec.common().id, RunInFlight::Stop)
        .expect_err("a service that declines SERVICE_CONTROL_STOP cannot be stopped by uninstall");
    let text = err.report().to_string();
    assert!(
        text.contains("does not accept STOP")
            && text.contains("was not deleted and is now disabled")
            && text.contains("Its start type was manual")
            && text.contains(&format!("goetia daemon disable {id}"))
            && text.contains("goetia daemon kill"),
        "error should say why, that the service was not deleted and is disabled, the installed start type \
         (DEMAND_START is `manual`) with its command, and the remedy: {err}"
    );

    // The service is still there, running, and left disabled: `uninstall` does not put the start type back.
    let status = mgr
        .status(&spec.common().id)
        .expect("status: the service must still exist");
    assert_eq!(status.common().state, State::Running);
    let config = support::cmd::run("sc.exe", &["qc", &id]).expect_ok();
    assert!(
        config.stdout.contains("DISABLED"),
        "start type should be left DISABLED after the failed uninstall:\n{config}"
    );

    // The named remedy, then the retry: it succeeds and the record goes.
    mgr.kill(&spec.common().id)
        .expect("kill the service uninstall could not stop");
    mgr.uninstall(&spec.common().id, RunInFlight::Stop)
        .expect("re-running uninstall after the kill");
    support::scm_wait::wait_for_record_gone(&id);
}

/// Measures which code SCM gives a STOP to a RUNNING service that accepts none (the unit tests
/// script 1052 and 1061 alike): `stop` reads the status either way and returns the "does not accept
/// STOP" error at once. The call returns; a wait would hang.
#[skuld::test]
fn stop_of_a_service_that_accepts_no_stop_says_so_without_waiting(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let started = ConnectBack::listen();
    let spec = ServiceSpec::new(support::base_fields(
        &id,
        fixture_command(&id, started.port(), 1, "refuse-stop"),
    ))
    .map(DaemonSpec::from)
    .unwrap();

    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the fixture to report SERVICE_RUNNING");

    for (what, budget) in [("stop", Budget::Unbounded), ("stop --timeout 0", Budget::Immediate)] {
        let text = mgr
            .stop(&spec.common().id, Some(budget))
            .expect_err("a service that declines SERVICE_CONTROL_STOP cannot be stopped")
            .report()
            .to_string();
        assert!(
            text.contains("does not accept STOP") && text.contains("goetia daemon kill"),
            "{what}: {text}"
        );
    }

    mgr.kill(&spec.common().id)
        .expect("kill the service stop could not stop");
}

// Step 5: an install interrupted before the metadata write is recoverable =============================================

#[skuld::test]
fn interrupted_install_is_recoverable(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = ServiceSpec::new(support::base_fields(&id, fixture_command(&id, 1, 1, "plain")))
        .map(DaemonSpec::from)
        .unwrap();

    // Simulate a crash between `CreateServiceW` and the `Parameters` write:
    // create the real service by hand, with the command `registration()`
    // would build, but never write `Parameters` at all.
    let cmd = fixture_command(&id, 1, 1, "plain");
    let cmdline = format!("\"{}\" {}", cmd[0], cmd[1..].join(" "));
    support::cmd::run(
        "sc.exe",
        &["create", guard.id(), "binPath=", &cmdline, "start=", "demand"],
    )
    .expect_ok();

    // `protocol: native` has no second ownership proof (see the module doc
    // comment on `manager`): the orphan is indistinguishable from a
    // stranger's service, so `install` must refuse rather than adopt it —
    // with or without `--force`, which never overrides a foreign refusal.
    for force in [false, true] {
        let outcome = mgr
            .install(&spec, force)
            .unwrap_or_else(|e| panic!("install over the orphan must not error (force={force}): {e}"));
        match outcome {
            Outcome::RefuseForeign { recovery } => assert!(!recovery.hint.to_string().is_empty()),
            other => panic!("expected RefuseForeign (force={force}), got {other:?}"),
        }
    }

    // The named recovery is real: delete the orphan through the native
    // tool, then `install` completes it cleanly.
    support::cmd::run("sc.exe", &["delete", guard.id()]).expect_ok();
    let recovered = mgr.install(&spec, false).expect("install after the recovery command");
    assert!(matches!(recovered, Outcome::Create), "{recovered:?}");
}

// Step 6: env on protocol: native (spec §8 must-verify #5) ============================================================

#[skuld::test]
fn managed_kind_environment_availability(#[fixture(scm_group)] _group: &Group) {
    const VAR: &str = "GOETIA_SCM_ENV_PROBE";
    const VALUE: &str = "goetia-managed-env-probe-value";

    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let started = ConnectBack::listen();

    let mut env = BTreeMap::new();
    env.insert(VAR.to_string(), VALUE.to_string());
    let spec = ServiceSpec::new({
        let base = support::base_fields(&id, fixture_command(&id, started.port(), 1, &format!("env:{VAR}")));
        ServiceFields {
            common: DaemonFields { env, ..base.common },
            ..base
        }
    })
    .map(DaemonSpec::from)
    .unwrap();

    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    let reported = started.accept_line("the fixture to report its own environment");

    support::record_probe(
        "scm-managed-env",
        &format!(
            "mechanism: HKLM\\SYSTEM\\CurrentControlSet\\Services\\<name>\\Environment (REG_MULTI_SZ)\n\
             var: {VAR}\n\
             expected: {VALUE}\n\
             observed: {reported}\n\
             supported: {}\n",
            reported == VALUE,
        ),
    );
    assert_eq!(
        reported, VALUE,
        "protocol: native env support (design spec §8 must-verify #5): the daemon process did not see its \
         configured environment variable"
    );
}

// `Environment` is part of the compared registration ==================================================================

fn environment_of(id: &str) -> Option<Vec<String>> {
    match service_key(id, KEY_READ).get_value::<Vec<String>, _>("Environment") {
        Ok(lines) => Some(lines),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => panic!("read Environment of {id}: {e}"),
    }
}

/// A drifted registration previews as a `Conflict`, `install --force` restores it, and the next
/// preview is `UpToDate`. Returns the conflict's diff.
fn assert_conflict_cleared_by_force(mgr: &Scm, spec: &DaemonSpec) -> String {
    let outcome = mgr.preview_install(spec).expect("preview_install");
    let Outcome::Conflict { artifact_diff, .. } = outcome else {
        panic!("expected Conflict for a hand-edited registration, got {outcome:?}");
    };

    let forced = mgr.install(spec, true).expect("forced install");
    assert!(!matches!(forced, Outcome::Conflict { .. }), "{forced:?}");
    let again = mgr.preview_install(spec).expect("preview_install after force");
    assert!(matches!(again, Outcome::UpToDate), "{again:?}");
    artifact_diff
}

const INSTALLED_ENVIRONMENT: &str = "GOETIA_TEST_KEY=value";

/// An installed `protocol: native` service whose spec sets one environment variable.
fn install_with_environment(mgr: &Scm, id: &str) -> DaemonSpec {
    let env = BTreeMap::from([("GOETIA_TEST_KEY".to_string(), "value".to_string())]);
    let spec = ServiceSpec::new({
        let base = support::base_fields(id, fixture_command(id, 1, 1, "plain"));
        ServiceFields {
            common: DaemonFields { env, ..base.common },
            ..base
        }
    })
    .map(DaemonSpec::from)
    .unwrap();
    mgr.install(&spec, false).expect("install");
    spec
}

#[skuld::test]
fn a_hand_edited_environment_is_a_conflict(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_with_environment(&mgr, &id);

    service_key(&id, KEY_WRITE)
        .set_value("Environment", &vec!["HAND_EDITED=1".to_string()])
        .expect("overwrite Environment");

    let diff = assert_conflict_cleared_by_force(&mgr, &spec);
    assert!(diff.contains("HAND_EDITED=1"), "{diff}");
    assert_eq!(environment_of(&id), Some(vec![INSTALLED_ENVIRONMENT.to_string()]));
}

#[skuld::test]
fn a_deleted_environment_is_a_conflict(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_with_environment(&mgr, &id);

    service_key(&id, KEY_WRITE)
        .delete_value("Environment")
        .expect("delete Environment");

    assert_conflict_cleared_by_force(&mgr, &spec);
    assert_eq!(environment_of(&id), Some(vec![INSTALLED_ENVIRONMENT.to_string()]));
}

/// Failure actions are compared too, and `sc.exe` is how they are edited by hand.
#[skuld::test]
fn reset_failure_actions_are_a_conflict(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = ServiceSpec::new(ServiceFields {
        restart: Restart::OnFailure,
        restart_delay: Some(Duration::from_secs(3)),
        ..support::base_fields(&id, fixture_command(&id, 1, 1, "plain"))
    })
    .map(DaemonSpec::from)
    .unwrap();
    mgr.install(&spec, false).expect("install");

    support::cmd::run("sc.exe", &["failureflag", &id, "0"]).expect_ok();
    support::cmd::run("sc.exe", &["failure", &id, "reset=", "0", "actions=", ""]).expect_ok();

    let diff = assert_conflict_cleared_by_force(&mgr, &spec);
    assert!(diff.contains("FailureActions"), "{diff}");
}

/// A wrong-typed `Environment` is a hand edit too: a `Conflict` that `--force` clears, not an error.
#[skuld::test]
fn a_wrong_typed_environment_is_a_conflict(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_with_environment(&mgr, &id);

    service_key(&id, KEY_WRITE)
        .set_value("Environment", &INSTALLED_ENVIRONMENT)
        .expect("overwrite Environment with a REG_SZ");

    let diff = assert_conflict_cleared_by_force(&mgr, &spec);
    assert!(diff.contains("REG_SZ"), "{diff}");
    assert_eq!(environment_of(&id), Some(vec![INSTALLED_ENVIRONMENT.to_string()]));
}

/// The registry stores any type number; `winreg` cannot read one above `REG_QWORD` (11).
#[skuld::test]
fn an_environment_of_an_unknown_registry_type_is_a_conflict(#[fixture(scm_group)] _group: &Group) {
    const UNKNOWN_TYPE: u32 = 12;

    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_with_environment(&mgr, &id);

    let key = service_key(&id, KEY_WRITE);
    let name: Vec<u16> = "Environment".encode_utf16().collect();
    set_raw_value(&key, &name, UNKNOWN_TYPE, INSTALLED_ENVIRONMENT.as_bytes());

    let diff = assert_conflict_cleared_by_force(&mgr, &spec);
    assert!(diff.contains(&format!("type {UNKNOWN_TYPE}")), "{diff}");
    assert_eq!(environment_of(&id), Some(vec![INSTALLED_ENVIRONMENT.to_string()]));
}

/// An `UpToDate` install writes nothing, so a second install of either kind must compare equal on
/// everything the first wrote: failure actions, `Environment`, `Parameters`. A `protocol: plain`
/// service's `Environment` is empty on both sides, whatever its spec's `env` says. It is registered
/// but never started, so the shim is only provided and checked, never run: its manager has a provider,
/// which `Scm::new()` has not.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn install_twice_is_up_to_date_for_both_kinds(#[fixture(scm_group)] _group: &Group) {
    for kind in [Protocol::Native, Protocol::Plain] {
        let mgr = match kind {
            Protocol::Native => Scm::new(),
            Protocol::Plain => support::stock_shim_manager(),
        };
        let id = support::random_test_id();
        let _guard = ServiceGuard::new(&id);
        let env = BTreeMap::from([("GOETIA_TEST_KEY".to_string(), "value".to_string())]);
        let spec = ServiceSpec::new({
            let base = support::base_fields(&id, fixture_command(&id, 1, 1, "plain"));
            ServiceFields {
                common: DaemonFields { env, ..base.common },
                protocol: kind,
                restart: Restart::OnFailure,
                restart_delay: Some(Duration::from_secs(3)),
                stop_action: Default::default(),
            }
        })
        .map(DaemonSpec::from)
        .unwrap();

        let first = mgr.install(&spec, false).expect("install");
        assert!(matches!(first, Outcome::Create), "{kind:?}: {first:?}");
        let second = mgr.install(&spec, false).expect("reinstall, unchanged spec");
        assert!(matches!(second, Outcome::UpToDate), "{kind:?}: {second:?}");

        let expected = match kind {
            Protocol::Native => Some(vec!["GOETIA_TEST_KEY=value".to_string()]),
            Protocol::Plain => None,
        };
        assert_eq!(environment_of(&id), expected, "{kind:?}");
    }
}

/// An install that finds a service up to date still sees that its default log is there: the shim makes no
/// log, and the message it gives for one that is gone says to install again, so that install makes it.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn an_up_to_date_install_makes_a_deleted_default_log_again(#[fixture(scm_group)] _group: &Group) {
    let mgr = support::stock_shim_manager();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = ServiceSpec::new(ServiceFields {
        protocol: Protocol::Plain,
        ..support::base_fields(&id, fixture_command(&id, 1, 1, "plain"))
    })
    .map(DaemonSpec::from)
    .unwrap();
    let log = support::shim_default_log(&support::program_data(), &id);
    let first = mgr.install(&spec, false).expect("install");
    assert!(matches!(first, Outcome::Create), "{first:?}");
    assert!(log.is_file(), "the install made {}", log.display());
    std::fs::remove_file(&log).unwrap_or_else(|e| panic!("delete {}: {e}", log.display()));

    let again = mgr.install(&spec, false).expect("install again");

    assert!(matches!(again, Outcome::UpToDate), "{again:?}");
    assert!(log.is_file(), "the install made {} again", log.display());
}

/// The `Goetia` event source, which an install registers for its daemons and no daemon's removal takes back. Taken
/// while it is registered, it puts back what it found when it is dropped, whatever the test did to it.
pub(crate) struct EventSourceChanged {
    message_file: String,
}

impl EventSourceChanged {
    fn root() -> winreg::RegKey {
        winreg::RegKey::predef(HKEY_LOCAL_MACHINE)
    }

    pub(crate) fn capture() -> Self {
        let key = Self::root()
            .open_subkey_with_flags(EVENT_SOURCE_KEY, KEY_READ)
            .expect("the event source is registered");
        Self {
            message_file: key.get_value("EventMessageFile").expect("read EventMessageFile"),
        }
    }

    /// The key as an install leaves it, made if it is gone.
    fn put_back(&self) -> std::io::Result<()> {
        let (key, _) = Self::root().create_subkey_with_flags(EVENT_SOURCE_KEY, KEY_READ | KEY_WRITE)?;
        key.set_value("EventMessageFile", &self.message_file)?;
        key.set_value("TypesSupported", &EVENT_TYPES_SUPPORTED)
    }

    /// Damages the source in each way, and after each runs `install`, an install that finds its daemon up to
    /// date, and requires it to have made the source as an install does.
    pub(crate) fn assert_made_again_by(&self, mut install: impl FnMut()) {
        for damage in ["a changed TypesSupported", "a lost key"] {
            let damaged = if damage == "a lost key" {
                Self::root().delete_subkey(EVENT_SOURCE_KEY)
            } else {
                Self::root()
                    .open_subkey_with_flags(EVENT_SOURCE_KEY, KEY_WRITE)
                    .and_then(|key| key.set_value("TypesSupported", &0u32))
            };
            damaged.unwrap_or_else(|e| panic!("damage the event source ({damage}): {e}"));

            install();

            let key = Self::root()
                .open_subkey_with_flags(EVENT_SOURCE_KEY, KEY_READ)
                .unwrap_or_else(|e| panic!("{damage}: the install did not make {EVENT_SOURCE_KEY}: {e}"));
            assert_eq!(
                key.get_value::<String, _>("EventMessageFile").ok().as_deref(),
                Some(self.message_file.as_str()),
                "{damage}: EventMessageFile"
            );
            assert_eq!(
                key.get_value::<u32, _>("TypesSupported").ok(),
                Some(EVENT_TYPES_SUPPORTED),
                "{damage}: TypesSupported"
            );
        }
    }
}

impl Drop for EventSourceChanged {
    /// Never panics, so a drop that runs while the test unwinds still goes on.
    fn drop(&mut self) {
        support::cleanup::warn_left_behind(support::cleanup::retrying(|| {
            self.put_back()
                .err()
                .map(|e| format!("put back {EVENT_SOURCE_KEY}: {e}"))
        }));
    }
}

/// An install that finds a service up to date still registers the `Goetia` event source, restoring a changed or
/// missing key. Serial: every install writes that key.
#[skuld::test(serial)]
fn an_up_to_date_install_registers_the_event_source_again(#[fixture(scm_group)] _group: &Group) {
    let mgr = support::stock_shim_manager();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = ServiceSpec::new(ServiceFields {
        protocol: Protocol::Plain,
        ..support::base_fields(&id, fixture_command(&id, 1, 1, "plain"))
    })
    .map(DaemonSpec::from)
    .unwrap();
    let first = mgr.install(&spec, false).expect("install");
    assert!(matches!(first, Outcome::Create), "{first:?}");

    EventSourceChanged::capture().assert_made_again_by(|| {
        let again = mgr.install(&spec, false).expect("install again");
        assert!(matches!(again, Outcome::UpToDate), "{again:?}");
    });
}

/// A `logs:` in goetia's log folder is refused at install, whether it names this daemon's default log, which
/// is not there yet on a first install, or another daemon's: a service account cannot make a file in the
/// folder, and a SYSTEM service would append to another daemon's log. Nothing is installed.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_logs_in_goetias_log_folder_is_refused_at_install(#[fixture(scm_group)] _group: &Group) {
    let mgr = support::stock_shim_manager();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    for named in [id.as_str(), "another-daemon"] {
        let logs = support::shim_default_log(&support::program_data(), named);
        let base = support::base_fields(&id, fixture_command(&id, 1, 1, "plain"));
        let spec = ServiceSpec::new(ServiceFields {
            common: DaemonFields {
                logs: Some(logs),
                ..base.common
            },
            protocol: Protocol::Plain,
            ..base
        })
        .map(DaemonSpec::from)
        .unwrap();

        let refused = mgr.install(&spec, false).expect_err("a `logs:` in the logs folder");

        let said = refused.report().to_string();
        assert!(said.contains("is inside goetia's own log folder"), "{named}: {said}");
        assert!(
            said.contains("Remove `logs:` to use goetia's own log"),
            "{named}: {said}"
        );
        let absent = mgr.status(&id_of(&id)).expect_err("nothing was installed");
        assert!(
            matches!(absent.cause(), goetia::Error::NotInstalled { .. }),
            "{named}: {absent:?}"
        );
    }
}

/// goetia owns `Parameters` whole: `install --force` removes a stray value and a subkey, and a
/// marker stored in another case is still ours, so the service reads as unchanged afterwards.
#[skuld::test]
fn force_install_removes_strays_from_parameters_and_keeps_the_service_ours(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);

    let parameters = parameters_key(&id, KEY_READ | KEY_WRITE);
    let marker: String = parameters.get_value("Marker").expect("read Marker");
    parameters.delete_value("Marker").expect("delete Marker");
    parameters.set_value("marker", &marker).expect("write marker");
    parameters.set_value("Stray", &"x").expect("write Stray");
    let (subkey, _) = parameters.create_subkey("Sub").expect("create Sub");
    subkey.set_value("Nested", &"y").expect("write Nested");

    let forced = mgr.install(&spec, true).expect("forced install");
    assert!(!matches!(forced, Outcome::Conflict { .. }), "{forced:?}");

    let parameters = parameters_key(&id, KEY_READ);
    let stray = parameters.get_value::<String, _>("Stray");
    assert!(
        matches!(&stray, Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        "the stray value survived: {stray:?}"
    );
    let sub = parameters.open_subkey("Sub");
    assert!(
        matches!(&sub, Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        "the subkey survived"
    );
    let again = mgr.preview_install(&spec).expect("preview_install after force");
    assert!(matches!(again, Outcome::UpToDate), "{again:?}");
    mgr.status(&spec.common().id)
        .expect("status: the service still reads as ours");
}

/// A stray subkey, or a value that is not a string, is the only difference from what goetia wrote:
/// it is still a `Conflict`, and `install --force` removes it.
#[skuld::test]
fn a_stray_subkey_or_non_string_value_alone_is_a_conflict_that_force_removes(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);

    let parameters = parameters_key(&id, KEY_READ | KEY_WRITE);
    let (subkey, _) = parameters.create_subkey("Sub").expect("create Sub");
    subkey.set_value("Nested", &"y").expect("write Nested");
    let diff = assert_conflict_cleared_by_force(&mgr, &spec);
    assert!(diff.contains("Sub"), "{diff}");
    let parameters = parameters_key(&id, KEY_READ | KEY_WRITE);
    assert!(
        matches!(parameters.open_subkey("Sub"), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        "the subkey survived"
    );

    parameters.set_value("Count", &7u32).expect("write a REG_DWORD");
    let diff = assert_conflict_cleared_by_force(&mgr, &spec);
    assert!(diff.contains("Count"), "{diff}");
    let count = parameters_key(&id, KEY_READ).get_value::<u32, _>("Count");
    assert!(
        matches!(&count, Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        "the REG_DWORD survived: {count:?}"
    );
    mgr.status(&spec.common().id)
        .expect("status: the service still reads as ours");
}

/// `RegDeleteTreeW` follows a registry link: a stray link under `Parameters` would have its target
/// wiped. `--force` deletes the link itself and leaves the target as it was.
#[skuld::test]
fn force_install_deletes_a_stray_registry_link_and_leaves_its_target(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    // Declared first, so that it is removed last.
    let target = ScratchKey::new(&format!("link-target-{id}"));
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);
    let target_key = target.create();
    target_key.set_value("Keep", &"x").expect("write Keep");
    target_key.create_subkey("Child").expect("create Child");
    let parameters = parameters_key(&id, KEY_READ | KEY_WRITE);
    let _link = create_link(&parameters, "Link", &target.nt_path());

    assert_conflict_cleared_by_force(&mgr, &spec);

    let parameters = parameters_key(&id, KEY_READ);
    let names: Vec<String> = parameters.enum_keys().map(|name| name.expect("enumerate")).collect();
    assert!(names.is_empty(), "the link survived: {names:?}");
    assert_eq!(target_key.get_value::<String, _>("Keep").expect("read Keep"), "x");
    target_key
        .open_subkey("Child")
        .expect("the target's own subkey survived");
}

/// `Parameters` itself may be a registry link. A link key cannot hold goetia's values (a write of
/// any value but `SymbolicLinkValue` to it is denied), and goetia reads it as itself, never through
/// its target: so a service whose `Parameters` was replaced by a link to a key holding goetia's four
/// values is no longer goetia's. `list` omits it, `status` and `install`, forced or not, refuse it as
/// foreign, and the target and the link are as they were.
#[skuld::test(labels = [SCM_DENIAL], serial = SCM_DENIAL)]
fn a_parameters_that_is_a_link_to_goetias_values_is_foreign_and_install_leaves_target_and_link_alone(
    #[fixture(scm_group)] _group: &Group,
) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    // Declared first, so that it is removed last.
    let target = ScratchKey::new(&format!("link-target-{id}"));
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);
    let units = |text: &str| -> Vec<u16> { text.encode_utf16().collect() };

    // The target holds goetia's four values, copied from the installed `Parameters`, and a `Keep`.
    let parameters = parameters_key(&id, KEY_READ);
    let fields: Vec<(String, winreg::RegValue)> = parameters.enum_values().map(|v| v.expect("enumerate")).collect();
    drop(parameters);
    let target_key = target.create();
    target_key.set_value("Keep", &"x").expect("write Keep");
    for (name, value) in &fields {
        target_key
            .set_raw_value(name, value)
            .expect("copy a value to the target");
    }

    // `Parameters` becomes a link to it.
    let service = service_key(&id, KEY_READ | KEY_WRITE);
    service.delete_subkey_all("Parameters").expect("remove Parameters");
    let _link = create_link(&service, "Parameters", &target.nt_path());

    let listed = mgr.list().expect("list");
    assert!(
        !listed.iter().any(|entry| match entry {
            Installed::Ours { spec, .. } => spec.common().id.as_str() == id,
            Installed::OursUnusable { name, .. } => name == &id,
            // An aggregate may stand for this id: fail rather than certify what `list` cannot.
            Installed::Undetermined { name, .. } => name.as_deref().is_none_or(|n| n == id),
        }),
        "a service whose Parameters is a link is not goetia's, and omitted: {listed:?}"
    );
    let status = mgr.status(&spec.common().id).expect_err("status of a foreign service");
    assert!(matches!(status.cause(), goetia::Error::Foreign { .. }), "{status:?}");
    for force in [false, true] {
        let outcome = mgr.install(&spec, force).expect("install");
        assert!(
            matches!(outcome, Outcome::RefuseForeign { .. }),
            "force={force}: {outcome:?}"
        );
    }

    // The refusals wrote nothing through the link. A write through it would have removed `Keep`,
    // which is a stray to goetia, and the link still points at the target: opened as itself it holds
    // its `SymbolicLinkValue`, and opened as every other reader does it is the target.
    assert_eq!(target_key.get_value::<String, _>("Keep").expect("read Keep"), "x");
    let as_itself = create_raw_key(&service, &units("Parameters"), 0);
    let held = as_itself
        .get_raw_value("SymbolicLinkValue")
        .expect("Parameters is still a link");
    let link_value: Vec<u8> = units(&target.nt_path())
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect();
    assert_eq!(held.bytes, link_value);
    let followed = parameters_key(&id, KEY_READ);
    for (name, value) in &fields {
        let seen = followed
            .get_raw_value(name)
            .unwrap_or_else(|e| panic!("the target lost {name}: {e}"));
        assert_eq!(seen.bytes, value.bytes, "{name} through the link");
        assert_eq!(seen.vtype, value.vtype, "{name} through the link");
    }
}

/// `RegDeleteTreeW` below the top level stops at a NUL, so a stray subkey holding a child named
/// `a\0b` would stay. `--force` removes the whole subtree.
#[skuld::test]
fn force_install_removes_a_stray_subkey_holding_a_child_whose_name_has_a_nul(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);
    let parameters = parameters_key(&id, KEY_READ | KEY_WRITE);
    let (sub, _) = parameters.create_subkey("Sub").expect("create Sub");
    let nul_named: Vec<u16> = "a\0b".encode_utf16().collect();
    let child = create_raw_key(&sub, &nul_named, 0);
    child.set_value("Nested", &"y").expect("write Nested");
    drop(child);
    drop(sub);

    assert_conflict_cleared_by_force(&mgr, &spec);

    let parameters = parameters_key(&id, KEY_READ);
    let names: Vec<String> = parameters.enum_keys().map(|name| name.expect("enumerate")).collect();
    assert!(names.is_empty(), "the subtree survived: {names:?}");
}

/// What `winreg` cannot enumerate must still be drift that `install --force` removes: a goetia field
/// stored as `REG_EXPAND_SZ`, a value of a type above `REG_QWORD`, and a name that is not valid UTF-16.
#[skuld::test]
fn force_install_removes_strays_that_winreg_cannot_enumerate(#[fixture(scm_group)] _group: &Group) {
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const CUSTOM_TYPE: u32 = 0x20;
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);
    let parameters = parameters_key(&id, KEY_READ | KEY_WRITE);
    let units = |text: &str| -> Vec<u16> { text.encode_utf16().collect() };
    // UTF-16LE with the closing NUL, as a string value is stored.
    let sz = |text: &str| -> Vec<u8> { units(text).into_iter().chain([0]).flat_map(u16::to_le_bytes).collect() };

    set_raw_value(&parameters, &units("Schema"), REG_EXPAND_SZ, &sz("1"));
    let diff = assert_conflict_cleared_by_force(&mgr, &spec);
    assert!(diff.contains("Schema") && diff.contains("REG_EXPAND_SZ"), "{diff}");

    // A `Marker` another tool rewrote as another string type is still goetia's: the service stays
    // ours, and `--force` writes it back as `REG_SZ`.
    let marker: String = parameters.get_value("Marker").expect("read Marker");
    set_raw_value(&parameters, &units("Marker"), REG_EXPAND_SZ, &sz(&marker));
    mgr.status(&spec.common().id)
        .expect("status: a rewritten Marker is still ours");
    let diff = assert_conflict_cleared_by_force(&mgr, &spec);
    assert!(diff.contains("Marker") && diff.contains("REG_EXPAND_SZ"), "{diff}");
    assert_eq!(
        parameters.get_value::<String, _>("Marker").expect("read Marker"),
        marker
    );
    assert_eq!(
        parameters.get_raw_value("Marker").expect("read Marker raw").vtype,
        RegType::REG_SZ,
        "--force writes Marker back as REG_SZ"
    );

    set_raw_value(&parameters, &units("Custom"), CUSTOM_TYPE, b"bytes");
    let diff = assert_conflict_cleared_by_force(&mgr, &spec);
    assert!(
        diff.contains("Custom") && diff.contains(&CUSTOM_TYPE.to_string()),
        "{diff}"
    );

    set_raw_value(&parameters, &[0x41, 0xD800], REG_SZ, &sz("x"));
    let diff = assert_conflict_cleared_by_force(&mgr, &spec);
    assert!(diff.contains(r#"value "A\u{d800}" of type REG_SZ"#), "{diff}");
    mgr.status(&spec.common().id)
        .expect("status: the service still reads as ours");
}

/// `RegDeleteValueW` stops at a NUL, so a stray `Marker\0x` would delete goetia's `Marker` or stay.
/// `--force` removes it by its whole name and leaves goetia's four values as they were.
#[skuld::test]
fn force_install_removes_a_stray_whose_name_holds_a_nul_and_keeps_marker(#[fixture(scm_group)] _group: &Group) {
    const REG_SZ: u32 = 1;
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);
    let parameters = parameters_key(&id, KEY_READ | KEY_WRITE);
    let marker: String = parameters.get_value("Marker").expect("read Marker");
    let units: Vec<u16> = "Marker\0x".encode_utf16().collect();
    let bytes: Vec<u8> = "x\0".encode_utf16().flat_map(u16::to_le_bytes).collect();

    set_raw_value(&parameters, &units, REG_SZ, &bytes);
    let diff = assert_conflict_cleared_by_force(&mgr, &spec);

    assert!(diff.contains(r"Marker\0x"), "{diff}");
    assert_eq!(
        parameters.get_value::<String, _>("Marker").expect("read Marker"),
        marker
    );
    let mut names: Vec<String> = parameters
        .enum_values()
        .map(|value| value.expect("enumerate").0)
        .collect();
    names.sort();
    assert_eq!(names, ["Marker", "Schema", "Spec", "Version"]);
}

/// The key is rewritten, never replaced: a handle opened before `--force` reads the new values after.
#[skuld::test]
fn force_install_rewrites_parameters_in_place_so_a_handle_held_across_it_still_reads(
    #[fixture(scm_group)] _group: &Group,
) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);
    let held = parameters_key(&id, KEY_READ | KEY_WRITE);
    held.set_value("Stray", &"x").expect("write Stray");

    let forced = mgr.install(&spec, true).expect("forced install");
    assert!(!matches!(forced, Outcome::Conflict { .. }), "{forced:?}");

    held.get_value::<String, _>("Marker")
        .expect("the handle opened before --force still reads Marker");
    let stray = held.get_value::<String, _>("Stray");
    assert!(
        matches!(&stray, Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        "--force left the stray behind: {stray:?}"
    );
}

// Step 7: a real account gets SeServiceLogonRight =====================================================================

#[skuld::test]
fn real_account_gets_service_logon_right(#[fixture(scm_group)] _group: &Group) {
    // Windows local (SAM) account names are capped at 20 characters.
    let suffix = format!("{:08x}", rand::random::<u32>());
    let account = format!("gt{suffix}");
    // <=14 chars: longer passwords make `net user ... /add` prompt
    // interactively about pre-Windows-2000 compatibility, which hangs
    // waiting on stdin in CI.
    let password = "Goetia!Test12";
    let _user_guard = support::LocalUserGuard::create(&account, password);

    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);

    // `GOETIA_SERVICE_PASSWORD` is scoped to this one child process — see
    // `install_helper.rs`'s module doc comment for why that matters.
    let output = Command::new(support::current_exe_str())
        .arg(INSTALL_AS)
        .arg(&id)
        .arg(format!(r".\{account}"))
        .env("GOETIA_SERVICE_PASSWORD", password)
        .output()
        .expect("spawn the install-as-account helper");
    assert!(
        output.status.success(),
        "install as a real account failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // The real proof: the service can actually reach RUNNING under this
    // account. Without `SeServiceLogonRight`, `StartServiceW` fails with
    // error 1069 (`ERROR_SERVICE_LOGON_FAILED`) — `start` uses a real
    // `NotifyServiceStatusChangeW` wait (`scm_wait`), so this either
    // observes RUNNING or fails immediately, never hanging on a poll.
    let mgr = Scm::new();
    let target = id_of(&id);
    // `Budget::Unbounded`, not `DEFAULT`: the subject here is the logon right, not latency. A
    // first logon under a freshly created account builds a user profile, which routinely outruns
    // the 10s default on a runner — measured at 24,737 ms on a green run, and 14,349 ms when
    // `DEFAULT` turned it into a failure whose message blamed `SeServiceLogonRight` for what was
    // only a slow profile build. A larger fixed number would just move the guess; unbounded says
    // what is meant.
    mgr.start(&target, Budget::Unbounded).unwrap_or_else(|e| {
        panic!("service under a real account failed to start (SeServiceLogonRight likely not granted): {e}")
    });
    let status = mgr.status(&target).expect("status");
    assert_eq!(status.common().state, State::Running);
    let _ = mgr.stop(&target, Some(Budget::DEFAULT));
}

fn goetia_start(id: &str) -> support::cmd::Run {
    support::cmd::run(env!("CARGO_BIN_EXE_goetia"), &["daemon", "start", id])
}

/// The program of a `protocol: native` service is the image SCM starts: it is removed after the install, and then
/// replaced by a file that is no program.
#[skuld::test]
fn a_start_whose_image_is_gone_names_it(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    let exe = dir.path().join("the program.exe");
    std::fs::copy(support::current_exe_str(), &exe).expect("copy a program");
    let mut fields = service_fields(conformance_mk(&id));
    fields.protocol = Protocol::Native;
    fields.common.command[0] = exe.to_str().expect("a UTF-8 path").to_owned();
    let spec = ServiceSpec::new(fields).map(DaemonSpec::from).expect("a spec");
    Scm::new().install(&spec, false).expect("install");
    std::fs::remove_file(&exe).expect("remove the program");
    let assert_says = |said: String| {
        let failed = goetia_start(&id);
        assert_eq!(failed.code, Some(1), "{failed}");
        let line = format!("[ERROR] `{id}` did not start: {} {said}\n", exe.display());
        assert!(failed.stderr.starts_with(&line), "{failed}");
    };

    assert_says("does not exist. (os error 2)".to_owned());

    std::fs::write(&exe, "not a program").expect("write a file that is no program");
    assert_says("is not a program this Windows can run. (os error 216)".to_owned());
}

/// A start that does not wait names the cause too, as does the start of a `restart` that does not. After that stop,
/// which nobody waited for, where the service ended up is not established.
#[skuld::test]
fn a_request_whose_image_is_gone_names_it(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    let exe = dir.path().join("the program.exe");
    std::fs::copy(support::current_exe_str(), &exe).expect("copy a program");
    let mut fields = service_fields(conformance_mk(&id));
    fields.protocol = Protocol::Native;
    fields.common.command[0] = exe.to_str().expect("a UTF-8 path").to_owned();
    let spec = ServiceSpec::new(fields).map(DaemonSpec::from).expect("a spec");
    Scm::new().install(&spec, false).expect("install");
    std::fs::remove_file(&exe).expect("remove the program");
    let request = |verb| support::cmd::run(env!("CARGO_BIN_EXE_goetia"), &["daemon", verb, &id, "--timeout", "0"]);
    let refused = format!("ailed to start `{id}`: {} does not exist. (os error 2)", exe.display());

    let started = request("start");
    assert_eq!(started.code, Some(1), "{started}");
    assert_eq!(
        started.stderr.lines().next(),
        Some(&*format!("[ERROR] F{refused}")),
        "{started}"
    );

    let restarted = request("restart");
    assert_eq!(restarted.code, Some(4), "{restarted}");
    let first = restarted.stderr.lines().next().unwrap_or_default();
    assert!(
        first.starts_with(&format!("[ERROR] `{id}` was not restarted")),
        "{restarted}"
    );
    assert!(first.ends_with(&format!(": f{refused}")), "{restarted}");
}

/// SCM refuses both logons with one code. Only an account that is gone is named, and the hint is about that.
#[skuld::test]
fn a_logon_refusal_tells_a_deleted_account_from_a_right_it_lacks(#[fixture(scm_group)] _group: &Group) {
    let user = support::LocalUserGuard::create_random();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let name = format!(r".\{}", user.name());
    let output = Command::new(support::current_exe_str())
        .args([INSTALL_AS, &id, &name])
        .env("GOETIA_SERVICE_PASSWORD", support::LocalUserGuard::PASSWORD)
        .output()
        .expect("spawn the install-as-account helper");
    assert!(output.status.success(), "{output:?}");

    user.revoke("SeServiceLogonRight");
    let refused = goetia_start(&id);
    assert_eq!(refused.code, Some(1), "{refused}");
    assert!(refused.stderr.contains("(os error 1069)"), "{refused}");
    assert!(refused.stderr.contains("the password may be wrong"), "{refused}");
    assert!(!refused.stderr.contains("was not found"), "{refused}");

    drop(user);
    let refused = goetia_start(&id);
    assert_eq!(refused.code, Some(1), "{refused}");
    let said = format!("user `{name}` was not found on this machine. (os error 1069)");
    assert!(refused.stderr.contains(&said), "{refused}");
    assert!(
        refused.stderr.contains("Hint: If the account was deleted, create it"),
        "{refused}"
    );
    assert!(!refused.stderr.contains("the password may be wrong"), "{refused}");
}

/// Each spelling of a real user installs its service, a change of the spelling alone being an update, and registers it
/// for the user. An install that finds the service up to date reads no password and still grants the account
/// `SeServiceLogonRight`, which a start under it needs.
#[skuld::test]
fn an_up_to_date_install_of_a_real_users_service_needs_no_password_and_grants_the_service_right(
    #[fixture(scm_group)] _group: &Group,
) {
    let user = support::LocalUserGuard::create_random();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    // A child makes each install, as `real_account_gets_service_logon_right` does: the variable is the child's own.
    let install = |written: &User, password: Option<&str>| {
        let mut child = Command::new(support::current_exe_str());
        child.arg(INSTALL_AS).arg(&id);
        match written {
            User::Name(name) => child.arg(name),
            User::Id(AccountId::Sid(sid)) => child.arg(user.name()).arg(sid),
            other => panic!("{other:?} is no spelling of a user"),
        };
        match password {
            Some(password) => child.env("GOETIA_SERVICE_PASSWORD", password),
            None => child.env_remove("GOETIA_SERVICE_PASSWORD"),
        };
        let output = child.output().expect("spawn the install-as-account helper");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "install as {written:?} failed: stdout={stdout} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
    };
    for (nth, written) in user.spellings().iter().enumerate() {
        let installed = install(written, Some(support::LocalUserGuard::PASSWORD));
        let expected = if nth == 0 { "OK Create" } else { "OK Update" };
        assert!(installed.starts_with(expected), "{written:?}: {installed}");
        let registered = common::query_account_name(&id).expect("the service names an account");
        assert_eq!(
            common::sid_string_for_account(&registered),
            shown_sid(&user.sid()),
            "{written:?}: registered as `{registered}`"
        );
        user.revoke("SeServiceLogonRight");
        assert!(!user.holds("SeServiceLogonRight"), "the right is taken away");

        let again = install(written, None);

        assert!(again.starts_with("OK UpToDate"), "{written:?}: {again}");
        assert!(
            user.holds("SeServiceLogonRight"),
            "{written:?}: the install granted the right again"
        );
    }
}

// Step 8: built-in service accounts install and run without a password or a logon-right grant =========================

/// `S-1-5-19` is `LocalService`'s well-known SID. `LookupAccountSidW` on an
/// English runner resolves it to `NT AUTHORITY\LOCAL SERVICE` — a space,
/// not the `LocalService` an author writes — so this passes both with and
/// without `windows_builtin`'s space-folding. Its real value is as a
/// regression marker for a *localised* host, where the name lookup would
/// return something in another language the fold cannot match at all: do
/// not delete this as redundant with `local_service_account_installs_and_
/// round_trips` below, which never goes through `LookupAccountSidW` at
/// all.
#[skuld::test]
fn a_well_known_sid_resolves_without_a_name_lookup(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = ServiceSpec::new({
        let base = support::base_fields(&id, fixture_command(&id, 1, 1, "plain"));
        ServiceFields {
            common: DaemonFields {
                user: User::Id(AccountId::Sid("S-1-5-19".to_string())),
                ..base.common
            },
            ..base
        }
    })
    .map(DaemonSpec::from)
    .unwrap();

    let outcome = mgr
        .install(&spec, false)
        .expect("a well-known SID resolving to a built-in account must not need a password");
    assert!(matches!(outcome, Outcome::Create), "{outcome:?}");
    assert_eq!(
        common::query_account_name(&id).as_deref(),
        Some(r"NT AUTHORITY\LocalService"),
        "SCM must store the canonical spelling, not whatever LookupAccountSidW happened to return"
    );
}

#[skuld::test]
fn local_service_account_installs_and_round_trips(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = ServiceSpec::new({
        let base = support::base_fields(&id, fixture_command(&id, 1, 1, "plain"));
        ServiceFields {
            common: DaemonFields {
                user: User::Name("LocalService".to_string()),
                ..base.common
            },
            ..base
        }
    })
    .map(DaemonSpec::from)
    .unwrap();

    let outcome = mgr
        .install(&spec, false)
        .expect("installing as LocalService must not require GOETIA_SERVICE_PASSWORD");
    assert!(matches!(outcome, Outcome::Create), "{outcome:?}");
    assert_eq!(
        common::query_account_name(&id).as_deref(),
        Some(r"NT AUTHORITY\LocalService")
    );

    // The real proof: a second, unchanged install must see no drift at
    // all — if SCM had stored a different spelling than it was given, this
    // would be a permanent phantom diff on every future install of this id.
    let second = mgr.install(&spec, false).expect("reinstall, unchanged spec");
    assert!(matches!(second, Outcome::UpToDate), "{second:?}");
}

#[skuld::test]
fn a_local_service_daemon_actually_runs(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    // Held past the `install`/`start`/`stop` calls below and dropped (which
    // deletes the copy) only once nothing further needs to launch it.
    let exe = support::WorldReadableExe::new(&id);
    let started = ConnectBack::listen();
    let stopped = ConnectBack::listen();
    let spec = ServiceSpec::new({
        let base = support::base_fields(
            &id,
            common::fixture_command_with_exe(&exe.path_str(), &id, started.port(), stopped.port(), "plain"),
        );
        ServiceFields {
            common: DaemonFields {
                user: User::Name("LocalService".to_string()),
                ..base.common
            },
            ..base
        }
    })
    .map(DaemonSpec::from)
    .unwrap();

    mgr.install(&spec, false).expect("install as LocalService");
    // The real claim this feature makes: not just that the account string
    // is syntactically acceptable to `CreateServiceW` (`install` already
    // proves that), but that it is an identity Windows can actually launch
    // a process under.
    // Unbounded for the reason `real_account_gets_service_logon_right` gives: the subject is the
    // identity, not latency, and a timeout would read as "LocalService cannot launch a process".
    mgr.start(&spec.common().id, Budget::Unbounded)
        .expect("start as LocalService");
    started.accept("the fixture to report SERVICE_RUNNING under LocalService");
    let status = mgr.status(&spec.common().id).expect("status while running");
    assert_eq!(status.common().state, State::Running);

    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");
    stopped.accept("the fixture to handle SERVICE_CONTROL_STOP under LocalService");
}

#[skuld::test]
fn local_system_by_name_installs_like_root(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let by_name = ServiceSpec::new({
        let base = support::base_fields(&id, fixture_command(&id, 1, 1, "plain"));
        ServiceFields {
            common: DaemonFields {
                user: User::Name("LocalSystem".to_string()),
                ..base.common
            },
            ..base
        }
    })
    .map(DaemonSpec::from)
    .unwrap();
    let outcome = mgr.install(&by_name, false).expect("install as LocalSystem by name");
    assert!(matches!(outcome, Outcome::Create), "{outcome:?}");

    // Not an equality check on the whole `ScmRegistration`: `generate::
    // registration` embeds the whole spec in the registration's parameters
    // (`FIELD_SPEC`, `src/backend/scm/generate.rs:199`), and `spec.user` is
    // `User::Name("LocalSystem")` here but `User::Root` for the comparison
    // install below (`src/spec.rs:104-115`), so the two blobs always
    // differ. What must agree is the live account SCM reports — the same
    // account `User::Root` produces.
    let root_id = support::random_test_id();
    let _root_guard = ServiceGuard::new(&root_id);
    let by_root = ServiceSpec::new(support::base_fields(&root_id, fixture_command(&root_id, 1, 1, "plain")))
        .map(DaemonSpec::from)
        .unwrap();
    mgr.install(&by_root, false).expect("install as User::Root");

    let by_name_account = common::query_account_name(&id);
    let by_root_account = common::query_account_name(&root_id);
    assert!(
        by_name_account.is_some(),
        "a LocalSystem service always reports *some* spelling of its account, never nothing"
    );
    assert_eq!(
        by_name_account, by_root_account,
        "user: {{name: LocalSystem}} must read back identically to user: root"
    );
}

#[skuld::test]
fn a_builtin_account_is_never_given_a_stale_password(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);

    // `GOETIA_SERVICE_PASSWORD` is scoped to this one child process — see
    // `install_helper.rs`'s module doc comment for why that matters.
    // Windows rejects a real password for a built-in account outright, so
    // a *successful start* afterwards is the only observable proof this
    // value never reached `CreateServiceW`: `install` succeeding alone
    // would not distinguish "never read" from "read, and happened not to
    // be rejected".
    let output = Command::new(support::current_exe_str())
        .arg(INSTALL_AS)
        .arg(&id)
        .arg("LocalService")
        .env("GOETIA_SERVICE_PASSWORD", "not-a-real-password")
        .output()
        .expect("spawn the install-as-account helper");
    assert!(
        output.status.success(),
        "install as LocalService with a stale password set failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let mgr = Scm::new();
    let target = id_of(&id);
    // Unbounded for the reason `real_account_gets_service_logon_right` gives: a timeout here would
    // blame a stale password for what was only a slow start.
    mgr.start(&target, Budget::Unbounded).unwrap_or_else(|e| {
        panic!("service under LocalService failed to start (a stale password likely reached CreateServiceW): {e}")
    });
    let status = mgr.status(&target).expect("status");
    assert_eq!(status.common().state, State::Running);
    let _ = mgr.stop(&target, Some(Budget::DEFAULT));
}

// A precondition that fails fails the install before any service write ================================================

/// One `install` of `id` as `account`, with a password set, in a child process (see `install_helper.rs`).
fn install_as(id: &str, account: &str) -> std::process::Output {
    Command::new(support::current_exe_str())
        .arg(INSTALL_AS)
        .arg(id)
        .arg(account)
        .env("GOETIA_SERVICE_PASSWORD", "Goetia!Test12")
        .output()
        .expect("spawn the install-as-account helper")
}

/// A `user.name` is not resolved at install time, so an account that does not exist reaches the
/// `SeServiceLogonRight` grant, which cannot look it up: the first precondition of `apply` fails.
fn missing_account() -> String {
    format!("gtnone{:08x}", rand::random::<u32>())
}

#[skuld::test]
fn a_failed_precondition_creates_no_service(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let account = missing_account();

    let output = install_as(guard.id(), &format!(r".\{account}"));

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !output.status.success(),
        "install as a missing account succeeded: {stdout}"
    );
    assert!(stdout.contains(&account), "the error must name the account: {stdout}");
    let query = support::cmd::run("sc.exe", &["query", guard.id()]);
    assert!(
        !query.ok(),
        "no service may exist after a failed precondition:\n{query}"
    );
}

#[skuld::test]
fn a_failed_precondition_leaves_an_installed_service_unchanged(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);
    let account_before = common::query_account_name(&id);

    let account = missing_account();
    let output = install_as(&id, &format!(r".\{account}"));
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        !output.status.success(),
        "install as a missing account succeeded: {stdout}"
    );
    assert!(stdout.contains(&account), "the error must name the account: {stdout}");
    assert_eq!(common::query_account_name(&id), account_before);
    let after = mgr.preview_install(&spec).expect("preview_install");
    assert!(matches!(after, Outcome::UpToDate), "{after:?}");
}

// Round-tripping restart: on-failure (the Some(fa) branch of apply_failure_actions/read_failure_actions) ==============

#[skuld::test(labels = [SCM_DENIAL], serial = SCM_DENIAL)]
fn restart_on_failure_round_trips_failure_actions(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = ServiceSpec::new(ServiceFields {
        restart: Restart::OnFailure,
        restart_delay: Some(Duration::from_secs(3)),
        ..support::base_fields(&id, fixture_command(&id, 1, 1, "plain"))
    })
    .map(DaemonSpec::from)
    .unwrap();

    let outcome = mgr.install(&spec, false).expect("install");
    assert!(matches!(outcome, Outcome::Create), "{outcome:?}");

    // A second, unchanged install must read back exactly what was written —
    // proving `read_failure_actions`'s reconstruction agrees with
    // `apply_failure_actions`'s write, not merely that both compile.
    let second = mgr.install(&spec, false).expect("reinstall, unchanged spec");
    assert!(matches!(second, Outcome::UpToDate), "{second:?}");

    let installed = mgr.list().expect("list");
    let found = installed
        .into_iter()
        .find_map(|entry| match entry {
            Installed::Ours { spec: s, .. } if s.common().id.as_str() == id => Some(s),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{id} did not appear in list"));
    assert_eq!(service_fields(found.clone()).restart, Restart::OnFailure);
    assert_eq!(
        service_fields(found.clone()).restart_delay,
        Some(Duration::from_secs(3))
    );
}

// Ownership::OursUnusable: a blob that decodes but whose account can no longer be resolved ============================

#[skuld::test(labels = [SCM_DENIAL], serial = SCM_DENIAL)]
fn deleted_account_makes_the_service_oursunusable(#[fixture(scm_group)] _group: &Group) {
    let suffix = format!("{:08x}", rand::random::<u32>());
    let account = format!("gt{suffix}");
    // <=14 chars: longer passwords make `net user ... /add` prompt
    // interactively about pre-Windows-2000 compatibility, which hangs
    // waiting on stdin in CI.
    let password = "Goetia!Test12";
    let user_guard = support::LocalUserGuard::create(&account, password);
    let sid = common::sid_string_for_account(&account);

    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);

    // `user: {id: <sid>}` — a `User::Name` account never fails to
    // re-resolve (`identity::resolve` does no lookup for it at all), so
    // only the SID path can reach `Ownership::OursUnusable` once the
    // account is gone.
    let output = Command::new(support::current_exe_str())
        .arg(INSTALL_AS)
        .arg(guard.id())
        .arg(&account)
        .arg(&sid)
        .env("GOETIA_SERVICE_PASSWORD", password)
        .output()
        .expect("spawn the install-as-account helper");
    assert!(
        output.status.success(),
        "install as a real account (by SID) failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Delete the account out from under the already-installed service, then
    // drop the guard's own cleanup obligation for it (nothing left to
    // delete).
    drop(user_guard);

    let installed = Scm::new().list().expect("list after the account is gone");
    let entry = installed
        .into_iter()
        .find(|entry| match entry {
            Installed::Ours { spec, .. } => spec.common().id.as_str() == id,
            Installed::OursUnusable { name, .. } => name == &id,
            Installed::Undetermined { name, .. } => name.as_deref() == Some(id.as_str()),
        })
        .unwrap_or_else(|| panic!("{id} disappeared from list entirely instead of becoming OursUnusable"));
    match entry {
        entry @ Installed::OursUnusable { .. } => {
            assert!(!entry.unusable_reason().unwrap_or_default().is_empty());
        }
        Installed::Ours { .. } | Installed::Undetermined { .. } => {
            panic!("expected OursUnusable once the account backing `user.id` is deleted")
        }
    }
}

/// The generator refuses to regenerate a blob that says `restart: always`: an install over it is
/// unusable, not a silent rewrite.
#[skuld::test]
fn install_refuses_an_always_blob_as_unusable(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);

    let always = ServiceSpec::new(ServiceFields {
        restart: Restart::Always,
        ..service_fields(spec.clone())
    })
    .map(DaemonSpec::from)
    .unwrap();
    parameters_key(&id, KEY_WRITE)
        .set_value("Spec", &goetia::blob::encode(&always))
        .expect("write Spec");

    let outcome = mgr.preview_install(&spec).expect("preview_install");
    let Outcome::RefuseUnusable { reason, recovery } = &outcome else {
        panic!("expected RefuseUnusable for an always blob, got {outcome:?}");
    };
    let reason = reason.to_string();
    assert!(reason.contains("restart: always"), "{reason}");
    let recovery = recovery
        .as_ref()
        .expect("a refused blob carries a recovery")
        .to_string();
    assert!(
        recovery.contains(&format!("goetia daemon uninstall {id}")),
        "{recovery}"
    );
}

// A read that did not complete: the aggregate, and the two objects that produce it ====================================

/// Whether the aggregate is a privilege artifact or a permanent fixture, asserted rather than
/// assumed: on an elevated run this host must leave nothing undetermined at all, or
/// `goetia daemon list` exits `4` on every Windows machine forever and the code stops meaning
/// anything. That every service's `Parameters` is readable to an Administrator is the *claim*, not
/// the precondition — if some service denies even that, this reddens and the finding is real: the
/// notice's remedy would then not be the whole remedy.
///
/// `no_aggregate_entry_is_emitted_for_a_zero_count` already covers the code-only half (an aggregate
/// emitted unconditionally); what this uniquely pins is the claim about the runner.
#[skuld::test(labels = [SCM_DENIAL], serial)]
fn an_elevated_list_leaves_nothing_undetermined(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    install_native(&mgr, guard.id());

    let listed = mgr.list().expect("list");

    // Non-vacuous: an elevated reader decodes this service's own marker and lists it, so a run whose
    // reader could in fact read nothing fails here instead of passing on an empty listing.
    assert!(
        listed
            .iter()
            .any(|entry| matches!(entry, Installed::Ours { spec, .. } if spec.common().id.as_str() == id)),
        "the installed daemon must actually appear: {listed:?}"
    );
    let undetermined: Vec<&Installed> = listed
        .iter()
        .filter(|entry| matches!(entry, Installed::Undetermined { .. }))
        .collect();
    assert!(
        undetermined.is_empty(),
        "an elevated caller was expected to read every service's Parameters; something on this host \
         was not read, which makes `daemon list` exit 4 here for every caller: {undetermined:?}"
    );
}

/// The `Parameters` boundary. A service whose metadata key denies reading is a service whose marker
/// was never read, so goetia established neither that it owns the id nor that it does not — and
/// `Kind::Unusable` would put goetia's name and `uninstall`'s advice on what may be a stranger's
/// service.
#[skuld::test(labels = [SCM_DENIAL], serial = SCM_DENIAL)]
fn status_of_a_service_whose_parameters_deny_reading_is_undetermined(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, guard.id());
    mgr.status(&spec.common().id)
        .expect("status before the denial: the marker reads back fine");

    let _denied = Denied::parameters(&id);

    // The deny ACE really took. Administrators do not bypass an explicit deny, but a test that
    // passed because the ACE never applied would certify nothing at all.
    let blocked = try_parameters_key(&id, KEY_READ)
        .err()
        .unwrap_or_else(|| panic!("the deny ACE did not apply: the Parameters of {id} are still readable"));
    assert_eq!(blocked.kind(), std::io::ErrorKind::PermissionDenied, "{blocked}");

    let err = mgr
        .status(&spec.common().id)
        .expect_err("a marker that was never read settles nothing about the id");
    let goetia::Error::Undetermined {
        id: reported, recovery, ..
    } = &err
    else {
        panic!("neither ownership nor absence was established, so neither may be claimed: {err:?}");
    };
    assert_eq!(reported, &id);
    assert!(
        recovery.to_string().contains("Run the command as Administrator"),
        "a denial is the one cause elevation fixes: {recovery}"
    );
}

/// `list` must not fail on a foreign service whose own key denies the unelevated reader: a denied
/// open counts as standing. An explicit `Deny` ACE stops the elevated reader the same way (see
/// `deny.rs`), so this stands in for an unelevated `list`, which this suite has no way to run. A
/// goetia service with the same denial is still listed as its own, which shows that the scan reached it.
#[skuld::test(labels = [SCM_DENIAL], serial)]
fn list_reads_a_service_whose_own_key_denies_the_reader_as_standing(#[fixture(scm_group)] _group: &Group) {
    #[derive(Clone, Copy, Debug)]
    enum Seed {
        /// No `Parameters` key.
        ForeignBare,
        /// A `Parameters` that holds no marker: readable, and not goetia's.
        ForeignWithParameters,
        Goetias,
    }
    for seed in [Seed::ForeignBare, Seed::ForeignWithParameters, Seed::Goetias] {
        let mgr = Scm::new();
        let id = support::random_test_id();
        let guard = ServiceGuard::new(&id);
        match seed {
            Seed::ForeignBare => seed_foreign(guard.id()),
            Seed::ForeignWithParameters => {
                seed_foreign(guard.id());
                create_parameters_key(&id);
            }
            Seed::Goetias => {
                install_native(&mgr, guard.id());
            }
        }

        // What the host's `list` says is undetermined before the denial: other services may be
        // unreadable, and two of them aggregate into one entry with no name.
        let undetermined = |listed: &[Installed]| -> Vec<String> {
            listed
                .iter()
                .filter(|entry| matches!(entry, Installed::Undetermined { .. }))
                .map(|entry| format!("{entry:?}"))
                .collect()
        };
        let baseline = undetermined(&mgr.list().expect("list before the denial"));

        let _denied = Denied::service_key(&id);

        // The deny took, as `ERROR_ACCESS_DENIED`: opening the service key to read it fails.
        let blocked = try_service_key(&id, KEY_READ)
            .err()
            .unwrap_or_else(|| panic!("the deny ACE did not apply: `{id}` is still readable"));
        assert_eq!(blocked.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32), "{blocked:?}");

        let listed = mgr
            .list()
            .expect("a service key denied to the reader must not fail `list`");

        // The denial adds nothing undetermined: the same entries as before it, whatever they carry.
        assert_eq!(undetermined(&listed), baseline, "{seed:?}: {listed:?}");
        let ours = listed
            .iter()
            .any(|entry| matches!(entry, Installed::Ours { spec, .. } if spec.common().id.as_str() == id));
        let named = listed.iter().any(|entry| match entry {
            Installed::OursUnusable { name, .. } => name == &id,
            _ => false,
        });
        match seed {
            Seed::Goetias => assert!(ours, "the scan did not reach a service it must list: {listed:?}"),
            _ => assert!(
                !ours && !named,
                "{seed:?}: a stranger's service was claimed: {listed:?}"
            ),
        }
    }
}

/// The same boundary on the `list` side, and what the entry standing for it is allowed to say. One
/// denied `Parameters` read is one entry that names its service — and carries the *rendered cause*
/// `registry::read_parameters` built: the key, the operation and the Win32 message.
#[skuld::test(labels = [SCM_DENIAL], serial = SCM_DENIAL)]
fn list_reports_a_denied_parameters_read_with_the_cause_it_established(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    install_native(&mgr, guard.id());

    // Non-vacuity: before the denial this service is one of goetia's own, decoded and listed.
    assert!(
        mgr.list()
            .expect("list before the denial")
            .iter()
            .any(|entry| matches!(entry, Installed::Ours { spec, .. } if spec.common().id.as_str() == id)),
        "the service must be readable before the denial, or the assertion below proves nothing"
    );

    let _denied = Denied::parameters(&id);

    let listed = mgr.list().expect("one denied read must not take down the listing");

    let reason = listed
        .iter()
        .find_map(|entry| match entry {
            Installed::Undetermined { name, reason } if name.as_deref() == Some(id.as_str()) => Some(reason),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a service whose marker was never read is neither claimed nor omitted: {listed:?}"))
        .to_string();
    assert!(
        reason.contains(&support::registry::parameters_path(&id)),
        "the entry must name the key whose read did not complete: {reason}"
    );
    assert!(
        !listed
            .iter()
            .any(|entry| matches!(entry, Installed::Ours { spec, .. } if spec.common().id.as_str() == id)),
        "the marker went unread, so ownership may not be claimed: {listed:?}"
    );
}

/// A service key under `Services` taken out and replaced by a registry link to a missing key, then
/// put back on drop. SCM keeps the service in its own database, so it still opens by name.
///
/// Declare it after the `ServiceGuard` of the service, so that it is put back before the service is
/// deleted, and before the link guard made by [`create_link`], so that the link is removed first.
struct SwappedServiceKey {
    id: String,
    /// The service's key as it was, under `saved`'s `service`.
    saved: ScratchKey,
}

impl SwappedServiceKey {
    /// Copies `Services\<id>` aside and deletes it. The guard exists before either.
    fn take_out(id: &str, saved: ScratchKey) -> Self {
        let guard = Self {
            id: id.to_string(),
            saved,
        };
        let (copy, _) = guard.saved.create().create_subkey("service").expect("create the copy");
        let services = services_key();
        services.copy_tree(id, &copy).expect("copy the service key aside");
        services.delete_subkey_all(id).expect("delete the service key");
        guard
    }
}

impl Drop for SwappedServiceKey {
    /// Never panics, so a drop that runs while the test unwinds still goes on.
    fn drop(&mut self) {
        let put_back = || -> std::io::Result<()> {
            let (key, _) = try_services_key()?.create_subkey(&self.id)?;
            let saved =
                winreg::RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(self.saved.path(), KEY_READ)?;
            saved.copy_tree("service", &key)
        };
        support::cleanup::warn_left_behind(support::cleanup::retrying(|| {
            put_back()
                .err()
                .map(|e| format!(r"put back the service key of {}: {e}", self.id))
        }));
    }
}

fn try_services_key() -> std::io::Result<winreg::RegKey> {
    winreg::RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(support::SCM_SERVICES_KEY, KEY_READ | KEY_WRITE)
}

fn services_key() -> winreg::RegKey {
    try_services_key().expect("open Services")
}

/// A service key that is a registry link to a missing key is a key SCM has a service at, but nothing
/// below it can be read: `list` reports it in the unreadable aggregate, `status` is `Undetermined`,
/// and neither calls it a stranger's or absent. SCM still opens the service by name, so the
/// `Undetermined` of `status` is the registry read's, not the open's.
///
/// `SCM_DENIAL`: the unreadable service puts an `Undetermined` entry naming it in every concurrent
/// `list()`.
#[skuld::test(labels = [SCM_DENIAL], serial = SCM_DENIAL)]
fn a_service_key_that_is_a_link_to_a_missing_key_is_undetermined_for_list_and_status(
    #[fixture(scm_group)] _group: &Group,
) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    seed_foreign(&id);
    let target = ScratchKey::new(&format!("dangling-target-{id}"));
    let _swapped = SwappedServiceKey::take_out(&id, ScratchKey::new(&format!("dangling-saved-{id}")));
    let services = services_key();
    let _link = create_link(&services, &id, &target.nt_path());

    let scm = WinServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).expect("open SCM");
    scm.open_service(&id, ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG)
        .unwrap_or_else(|e| panic!("SCM must still open a service whose key is a dangling link: {e}"));

    let listed = mgr
        .list()
        .expect("one unreadable service must not take down the listing");
    let reason = listed
        .iter()
        .find_map(|entry| match entry {
            Installed::Undetermined { name, reason } if name.as_deref() == Some(id.as_str()) => Some(reason),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a service whose key cannot be read is neither claimed nor omitted: {listed:?}"))
        .to_string();
    assert!(
        reason.contains(&support::registry::service_path(&id)),
        "the entry must name the service key: {reason}"
    );

    let err = mgr
        .status(&id_of(&id))
        .expect_err("a service whose key cannot be read settles nothing about the id");
    assert!(
        matches!(&err, goetia::Error::Undetermined { id: reported, .. } if reported == &id),
        "{err:?}"
    );
}

/// The service key taken out with nothing in its place, while SCM still opens the service: the
/// registry disagrees with SCM, so `status` is `Undetermined` naming the missing key, neither absent
/// nor foreign. `list` enumerates `Services`, where the key is not, so it has nothing to report for
/// the id: it is not listed.
///
/// `SCM_DENIAL`: `status` here is `Undetermined`, and the service is a stranger to concurrent
/// `list()` assertions.
#[skuld::test(labels = [SCM_DENIAL], serial = SCM_DENIAL)]
fn a_service_scm_holds_whose_key_is_gone_is_undetermined_for_status_and_not_listed(
    #[fixture(scm_group)] _group: &Group,
) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    seed_foreign(&id);
    let _swapped = SwappedServiceKey::take_out(&id, ScratchKey::new(&format!("gone-saved-{id}")));

    let scm = WinServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).expect("open SCM");
    scm.open_service(&id, ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG)
        .unwrap_or_else(|e| panic!("SCM must still open a service whose key is gone: {e}"));

    let err = mgr
        .status(&id_of(&id))
        .expect_err("a service SCM holds whose key is gone is not absent");
    let goetia::Error::Undetermined {
        id: reported, reason, ..
    } = &err
    else {
        panic!("{err:?}");
    };
    assert_eq!(reported, &id);
    let reason = reason.report().to_string();
    assert!(
        reason.contains(&support::registry::service_path(&id)),
        "the reason must name the missing service key: {reason}"
    );

    let listed = mgr.list().expect("list");
    assert!(
        !listed.iter().any(|entry| match entry {
            Installed::Ours { spec, .. } => spec.common().id.as_str() == id,
            Installed::OursUnusable { name, .. } | Installed::Undetermined { name: Some(name), .. } => name == &id,
            Installed::Undetermined { name: None, .. } => false,
        }),
        "a key that is not under Services is not enumerated: {listed:?}"
    );
}

/// The service-object boundary, which the `Parameters` test cannot reach: every verb but `install`
/// opens the service object first, so a DACL denying `SERVICE_QUERY_CONFIG`/`SERVICE_QUERY_STATUS`
/// stops goetia before it ever looks at the metadata. Fixing `read_parameters` alone would leave
/// this path — and therefore `status` and `install` — still claiming ownership it never proved.
#[skuld::test(labels = [SCM_DENIAL], serial = SCM_DENIAL)]
fn status_of_a_service_whose_object_denies_querying_is_undetermined(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, guard.id());

    let _denied = Denied::service_query(&id);

    // The deny ACE really took, and as `ERROR_ACCESS_DENIED` specifically — the code the recovery
    // text is keyed on.
    let scm = WinServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).expect("open SCM");
    let blocked = scm
        .open_service(&id, ServiceAccess::QUERY_STATUS)
        .err()
        .unwrap_or_else(|| panic!("the deny ACE did not apply: `{id}` is still queryable"));
    assert!(
        matches!(&blocked, windows_service::Error::Winapi(io) if io.raw_os_error() == Some(5)),
        "{blocked:?}"
    );

    let err = mgr
        .status(&spec.common().id)
        .expect_err("a service object goetia could not open settles nothing about the id");
    let goetia::Error::Undetermined {
        id: reported, recovery, ..
    } = &err
    else {
        panic!("`NotInstalled` would claim absence, `Unusable` ownership; neither was established: {err:?}");
    };
    assert_eq!(reported, &id);
    assert!(
        recovery.to_string().contains("Run the command as Administrator"),
        "a denial is the one cause elevation fixes: {recovery}"
    );
}

/// The service denies only `DC`, so `read` still proves it is goetia's and the verb's own open
/// fails: exit `1`, not `Undetermined` (exit `4`).
///
/// Writes a real service's DACL, so it runs only on CI. `Denied` drops before `ServiceGuard`,
/// restoring the DACL before the delete.
#[skuld::test]
fn enable_and_disable_of_a_service_that_denies_changing_its_config_fail_as_the_verb(
    #[fixture(scm_group)] _group: &Group,
) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, guard.id());

    let _denied = Denied::service_change_config(&id);

    // The deny ACE really took, as `ERROR_ACCESS_DENIED`, and queries still work.
    let scm = WinServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).expect("open SCM");
    let blocked = scm
        .open_service(&id, ServiceAccess::CHANGE_CONFIG)
        .err()
        .unwrap_or_else(|| panic!("the deny ACE did not apply: `{id}` is still changeable"));
    assert!(
        matches!(&blocked, windows_service::Error::Winapi(io) if io.raw_os_error() == Some(5)),
        "{blocked:?}"
    );
    mgr.status(&spec.common().id)
        .expect("the deny leaves the read intact, so the id stays classified as goetia's");

    type Verb = fn(&Scm, &Id) -> goetia::Result<()>;
    let verbs: [(&str, Verb); 2] = [("enable", |m, id| m.enable(id)), ("disable", |m, id| m.disable(id))];
    for (verb, run) in verbs {
        let err = run(&mgr, &spec.common().id).expect_err("a denied open cannot enable or disable");
        assert!(
            !matches!(err.cause(), goetia::Error::Undetermined { .. }),
            "{verb}: ownership was established by the read before the open: {err:?}"
        );
        assert!(!err.is_indeterminate(), "{verb}: exit 1, not 4: {err:?}");
        let report = err.report().to_string();
        assert!(
            report.contains(&format!("`{verb}` was denied access to service `{id}`")),
            "{verb}: {report}"
        );
    }
}

/// As above, for `uninstall`'s own opens of the service object: one that denies `DC` stops the
/// disable that precedes the delete, one that denies `DELETE` stops the delete. Either is exit `1`
/// naming `uninstall` and the service, says it was not deleted, and leaves the service installed.
/// `kill` has no case here: its open needs only `QUERY_STATUS`, which `read` needs too, so a denial
/// there is `read`'s `Undetermined`.
///
/// Writes a real service's DACL, so it runs only on CI.
#[skuld::test]
fn uninstall_of_a_service_that_denies_a_step_fails_as_the_verb_and_leaves_it_installed(
    #[fixture(scm_group)] _group: &Group,
) {
    type Case = (&'static str, fn(&str) -> Denied, &'static str);
    let cases: [Case; 2] = [
        (
            "DC",
            Denied::service_change_config,
            "was not deleted and nothing about it was changed",
        ),
        (
            "SD",
            Denied::service_delete,
            "is stopped and disabled, but was not deleted",
        ),
    ];
    for (denied_right, deny, says) in cases {
        let mgr = Scm::new();
        let id = support::random_test_id();
        let guard = ServiceGuard::new(&id);
        let spec = install_native(&mgr, guard.id());

        let _denied = deny(&id);

        let err = mgr
            .uninstall(&spec.common().id, RunInFlight::Stop)
            .expect_err("a denied open cannot disable or delete the service");
        assert!(
            !matches!(err.cause(), goetia::Error::Undetermined { .. }),
            "{denied_right}: ownership was established by the read before the open: {err:?}"
        );
        assert!(!err.is_indeterminate(), "{denied_right}: exit 1, not 4: {err:?}");
        let report = err.report().to_string();
        assert!(
            report.contains(&format!("`uninstall` was denied access to service `{id}`")),
            "{denied_right}: {report}"
        );
        assert!(report.contains(says), "{denied_right}: {report}");
        mgr.status(&spec.common().id)
            .unwrap_or_else(|e| panic!("{denied_right}: the service must still be installed: {e:?}"));
    }
}
