//! Tasks on the real Task Scheduler: the write side (install, change between a service and a task,
//! `enable`, `disable`, `uninstall`) and running one (`start`, `stop`, `kill`, `run`), through the
//! public manager. Every test registers and removes real tasks and takes the machine-wide install
//! lock, so it needs elevation like the rest of this binary (`scm_group`), and shares the labels the
//! lock's own tests poll by. A task's program is this binary, in one of the sentinel modes.

use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use goetia::backend::scm::manager::Scm;
use goetia::decide::Outcome;
use goetia::error::{Error, RecordHolder};
use goetia::manager::{Budget, Exit, Installed, RunInFlight, ServiceManager as _, State, Status, conformance};
use goetia::shim::CheckPermissions;
use goetia::spec::{DaemonSpec, Id, Protocol, ServiceFields, ServiceSpec, User};
use goetia::testing::{FakeProvider, command, remove_task, service_fields};
use winreg::enums::KEY_READ;

use crate::common::conformance_mk;
use crate::leave::marker_of;
use crate::managed::{EventSourceChanged, UNIT_DIR_EXCLUSIVE, seed_foreign};
use crate::support::read_goetia::ReadGoetia;
use crate::support::registry::service_key;
use crate::support::sentinel::{PRINT_AND_EXIT, RUN_UNTIL_KILLED};
use crate::support::windows_tasks::{EndsTheRunOnPanic, ProcessHandle, task_spec, task_status};
use crate::support::{self, ConnectBack, Group, LocalUserGuard, NeverAsked, ServiceGuard, scm_group};

pub(crate) const SCHEDULE: &str = "30 3 * * *";

/// A fresh test id, and what removes the task of that id, its run records and a service of it when the
/// guard goes out of scope (`ServiceGuard`). Declared before the thing it removes.
pub(crate) struct TaskGuard {
    pub id: Id,
    _guard: ServiceGuard,
}

impl TaskGuard {
    pub fn new() -> Self {
        let id = test_id();
        Self {
            _guard: ServiceGuard::new(id.as_str()),
            id,
        }
    }
}

/// A fresh test id, for a test that makes things its guard must outlive (and so makes the id before the
/// guard, with a [`ServiceGuard`] of it).
pub(crate) fn test_id() -> Id {
    Id::try_from(support::random_test_id().as_str()).expect("a test id is an id")
}

/// Where the shim of task `id` writes its run records.
pub(crate) fn records_of(id: &Id) -> PathBuf {
    support::task_records(id.as_str())
}

/// The task `id`, run by `user`, on a schedule: its program is never started here.
pub(crate) fn task_as(id: &Id, user: User, schedule: Option<&str>) -> DaemonSpec {
    task_spec(id, vec![support::current_exe_str()], schedule, user, None)
}

pub(crate) fn service_as(id: &Id, protocol: Protocol) -> DaemonSpec {
    let fields = ServiceFields {
        protocol,
        ..service_fields(conformance_mk(id.as_str()))
    };
    DaemonSpec::from(ServiceSpec::new(fields).expect("a valid service"))
}

/// An install that finds a task up to date still sees that its default log is there: see
/// `managed::an_up_to_date_install_makes_a_deleted_default_log_again`.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn an_up_to_date_install_of_a_task_makes_a_deleted_default_log_again(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    let spec = task_as(id, User::Root, Some(SCHEDULE));
    let log = support::shim_default_log(&support::program_data(), id.as_str());
    mgr.install(&spec, false).expect("install");
    assert!(log.is_file(), "the install made {}", log.display());
    std::fs::remove_file(&log).unwrap_or_else(|e| panic!("delete {}: {e}", log.display()));

    let again = mgr.install(&spec, false).expect("install again");

    assert!(matches!(again, Outcome::UpToDate), "{again:?}");
    assert!(log.is_file(), "the install made {} again", log.display());
}

/// An install that finds a task up to date makes its run-record directory again, which the shim only opens,
/// and clears the marker a dead uninstall left, which would make a `run` of the task back off.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn an_up_to_date_install_of_a_task_makes_its_run_records_again(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    let spec = task_as(id, User::Root, Some(SCHEDULE));
    let records = records_of(id);
    let marker = records.with_file_name(format!("{id}~removing"));
    mgr.install(&spec, false).expect("install");
    std::fs::remove_dir(&records).unwrap_or_else(|e| panic!("delete {}: {e}", records.display()));
    // Removed on every end of the test, and declared before the marker is written.
    let _marker = support::cleanup::FileGuard::new(marker.clone());
    std::fs::write(&marker, "").unwrap_or_else(|e| panic!("make {}: {e}", marker.display()));

    let again = mgr.install(&spec, false).expect("install again");

    assert!(matches!(again, Outcome::UpToDate), "{again:?}");
    assert!(records.is_dir(), "the install made {} again", records.display());
    assert!(!marker.exists(), "and took away {}", marker.display());
}

/// An install that finds a task up to date still registers the `Goetia` event source, restoring a changed or
/// missing key. Serial: every install writes that key.
#[skuld::test(serial)]
fn an_up_to_date_install_of_a_task_registers_the_event_source_again(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let mgr = support::stock_shim_manager();
    let spec = task_as(&guard.id, User::Root, Some(SCHEDULE));
    mgr.install(&spec, false).expect("install");

    EventSourceChanged::capture().assert_made_again_by(|| {
        let again = mgr.install(&spec, false).expect("install again");
        assert!(matches!(again, Outcome::UpToDate), "{again:?}");
    });
}

/// A `logs:` in goetia's log folder is refused at a task's install, as at a service's
/// (`managed::a_logs_in_goetias_log_folder_is_refused_at_install`). Nothing is installed.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_logs_in_goetias_log_folder_is_refused_at_a_tasks_install(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    for named in [id.as_str(), "another-daemon"] {
        let logs = support::shim_default_log(&support::program_data(), named);
        let spec = task_spec(
            id,
            vec![support::current_exe_str()],
            Some(SCHEDULE),
            User::Root,
            Some(&logs),
        );

        let refused = mgr.install(&spec, false).expect_err("a `logs:` in the logs folder");

        let said = refused.report().to_string();
        assert!(said.contains("is inside goetia's own log folder"), "{named}: {said}");
        let absent = mgr.status(id).expect_err("nothing was installed");
        assert!(
            matches!(absent.cause(), Error::NotInstalled { .. }),
            "{named}: {absent:?}"
        );
    }
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_task_installs_and_uninstalls(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    let spec = task_as(id, User::Root, Some(SCHEDULE));

    let outcome = mgr.install(&spec, false).expect("install");
    assert!(matches!(outcome, Outcome::Create), "{outcome:?}");

    let status = task_status(&mgr, id);
    assert_eq!(status.common.state, State::Idle);
    assert!(!status.common.enabled, "a task is installed disarmed");
    assert_eq!(status.next_run, None, "and a disarmed task has no next run");
    assert!(records_of(id).is_dir(), "the shim can write its records");
    let again = mgr.install(&spec, false).expect("install again");
    assert!(matches!(again, Outcome::UpToDate), "{again:?}");

    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");

    let gone = mgr.status(id).expect_err("the task is gone");
    assert!(matches!(gone.cause(), Error::NotInstalled { .. }), "{gone:?}");
    assert!(!records_of(id).exists(), "its records go with it");
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn enable_arms_and_disable_disarms_on_the_real_scheduler(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    let spec = task_as(id, User::Root, Some(SCHEDULE));
    mgr.install(&spec, false).expect("install");

    mgr.enable(id).expect("enable");
    let armed = task_status(&mgr, id);
    assert!(armed.common.enabled);
    assert!(armed.next_run.is_some(), "an armed daily task has a next run");
    let again = mgr.install(&spec, false).expect("install of an armed task");
    assert!(
        matches!(again, Outcome::UpToDate),
        "being armed is not drift: {again:?}"
    );
    assert!(
        task_status(&mgr, id).common.enabled,
        "a reinstall keeps the armed state"
    );

    mgr.disable(id).expect("disable");
    let disarmed = task_status(&mgr, id);
    assert!(!disarmed.common.enabled);
    assert_eq!(disarmed.next_run, None);

    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");
}

/// A task's principal is written as a SID, and registered as it: the three accounts that need no
/// password. A task that is armed is disarmed by the uninstall before it goes.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn each_well_known_account_installs_arms_and_uninstalls_a_task(#[fixture(scm_group)] _group: &Group) {
    let mgr = support::stock_shim_manager();
    for user in ["root", "LocalService", "NetworkService"] {
        let guard = TaskGuard::new();
        let id = &guard.id;
        let user = if user == "root" {
            User::Root
        } else {
            User::Name(user.to_owned())
        };
        let spec = task_as(id, user.clone(), Some(SCHEDULE));

        mgr.install(&spec, false)
            .unwrap_or_else(|e| panic!("install as {user:?}: {}", e.report()));
        mgr.enable(id)
            .unwrap_or_else(|e| panic!("enable as {user:?}: {}", e.report()));
        assert!(task_status(&mgr, id).common.enabled, "{user:?}");
        mgr.uninstall(id, RunInFlight::Stop)
            .unwrap_or_else(|e| panic!("uninstall of an armed task as {user:?}: {}", e.report()));
        assert!(mgr.status(id).is_err(), "{user:?}");
    }
}

/// A daemon changed between a service and a task: the old one is removed and the new created, in
/// either direction, for a service with and without the shim host.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_service_changes_to_a_task_and_back(#[fixture(scm_group)] _group: &Group) {
    let mgr = support::stock_shim_manager();
    for protocol in [Protocol::Native, Protocol::Plain] {
        let guard = TaskGuard::new();
        let id = &guard.id;
        let service = service_as(id, protocol);
        let as_task = task_as(id, User::Root, Some(SCHEDULE));
        mgr.install(&service, false).expect("install the service");

        let outcome = mgr.install(&as_task, false).expect("change it to a task");
        assert!(matches!(outcome, Outcome::Update { .. }), "{protocol:?}: {outcome:?}");
        assert_eq!(task_status(&mgr, id).common.state, State::Idle, "{protocol:?}");

        let back = mgr.install(&service, false).expect("change it back to a service");
        assert!(matches!(back, Outcome::Update { .. }), "{protocol:?}: {back:?}");
        assert!(
            matches!(mgr.status(id).expect("status"), Status::Service(_)),
            "{protocol:?}"
        );
        assert!(
            !records_of(id).exists(),
            "the task's records went with it: {protocol:?}"
        );
        mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");
    }
}

/// The install waited for the record of the old service, which a handle kept for as long as it waited.
fn assert_kept_by_a_handle(answer: &Result<Outcome, Error>, id: &Id) {
    assert!(
        matches!(
            answer,
            Err(Error::MarkedForDeletion { id: refused, kept_by: RecordHolder::Handle }) if refused == id.as_str()
        ),
        "{answer:?}"
    );
}

/// The service an install changed into a task can outlast it, in a handle another program holds. Changing the task back
/// waits for that service before it removes the task.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_task_stays_when_the_service_it_was_keeps_it_from_being_one_again(#[fixture(scm_group)] _group: &Group) {
    let mgr = support::stock_shim_manager();
    let guard = TaskGuard::new();
    let id = &guard.id;
    let service = service_as(id, Protocol::Native);
    mgr.install(&service, false).expect("install the service");
    let kept = support::opened_elsewhere(id.as_str());
    mgr.install(&task_as(id, User::Root, Some(SCHEDULE)), false)
        .expect("change it to a task");

    let refused = mgr.install(&service, false);

    assert_kept_by_a_handle(&refused, id);
    assert!(task_exists(id), "the task was removed");
    drop(kept);
    let back = mgr
        .install(&service, false)
        .expect("change it back once the handle is closed");
    assert!(matches!(back, Outcome::Update { .. }), "{back:?}");
    assert!(!task_exists(id), "the task stayed beside the service");
    assert!(matches!(mgr.status(id).expect("status"), Status::Service(_)));
}

/// A deleted service that another program keeps open still has the id, so no task is registered beside it. Whose service
/// it was does not matter. The install is refused before it asks for the password of the task's account and before it
/// places a shim.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_task_is_not_installed_beside_a_deleted_service_that_a_handle_keeps(#[fixture(scm_group)] _group: &Group) {
    assert!(
        std::env::var_os("GOETIA_SERVICE_PASSWORD").is_none(),
        "precondition: this process holds no password, so an install that needs one asks the prompt"
    );
    // Declared first, so the account goes after the task.
    let user = LocalUserGuard::create_random();
    let guard = TaskGuard::new();
    let id = &guard.id;
    seed_foreign(id.as_str());
    let kept = support::opened_elsewhere(id.as_str());
    support::cmd::run("sc.exe", &["delete", id.as_str()]).expect_ok();
    let shim = command(env!("CARGO_BIN_EXE_goetia-shim"));
    let (provider, calls) = FakeProvider::new(shim.clone(), shim);

    let refused = Scm::with_shim(provider, CheckPermissions::Disable)
        .with_password_prompt(NeverAsked)
        .install(&task_as(id, User::Name(user.name().to_owned()), Some(SCHEDULE)), false);

    assert_kept_by_a_handle(&refused, id);
    assert!(!task_exists(id), "a task was registered beside the service");
    assert_places_nothing(&calls.lock().unwrap());
    drop(kept);
    let mgr = support::stock_shim_manager();
    let installed = mgr
        .install(&task_as(id, User::Root, Some(SCHEDULE)), false)
        .expect("install once the handle is closed");
    assert!(matches!(installed, Outcome::Create), "{installed:?}");
    assert_eq!(task_status(&mgr, id).common.state, State::Idle);
}

/// Asserts that an install whose provider got `calls` took no shim from it and swept none.
#[track_caller]
pub(crate) fn assert_places_nothing(calls: &[&str]) {
    assert!(
        !calls.contains(&"provide") && !calls.contains(&"sweep"),
        "the install changed the shims: {calls:?}"
    );
}

/// Both a service and a task of goetia's are at the id. The task's install removes the service, whose record another
/// program keeps, and then has the older task to change: it does not wait for a record that it left itself.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_task_install_does_not_wait_for_the_service_that_it_removed(#[fixture(scm_group)] _group: &Group) {
    let mgr = support::stock_shim_manager();
    let guard = TaskGuard::new();
    let id = &guard.id;
    let task = task_as(id, User::Root, Some(SCHEDULE));
    let name = format!(r"\Goetia\{id}");
    mgr.install(&task_as(id, User::Root, Some("15 4 * * *")), false)
        .expect("install the older task");
    // Task Scheduler's own copy: what `schtasks /query /xml` prints has other line ends in goetia's metadata.
    let stored = Path::new(&std::env::var("SystemRoot").expect("Windows sets SystemRoot"))
        .join(r"System32\Tasks\Goetia")
        .join(id.as_str());
    let dir = tempfile::tempdir().expect("make a scratch directory");
    let xml = dir.path().join("task.xml");
    std::fs::copy(&stored, &xml).unwrap_or_else(|e| panic!("copy {}: {e}", stored.display()));
    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall the task");
    mgr.install(&service_as(id, Protocol::Native), false)
        .expect("install the service");
    let xml = xml.to_str().expect("a scratch path is text");
    support::cmd::run("schtasks.exe", &["/create", "/tn", &name, "/xml", xml]).expect_ok();
    let kept = support::opened_elsewhere(id.as_str());

    let installed = mgr.install(&task, false);

    kept.query_status().expect("the handle keeps the record");
    let installed = installed.unwrap_or_else(|e| panic!("install the task: {}", e.report()));
    assert!(matches!(installed, Outcome::Update { .. }), "{installed:?}");
    let deleted = service_key(id.as_str(), KEY_READ).get_value::<u32, _>("DeleteFlag");
    assert!(matches!(deleted, Ok(1)), "the service was not deleted: {deleted:?}");
    let now = mgr.preview_install(&task).expect("preview the task");
    assert!(matches!(now, Outcome::UpToDate), "the task is not the new one: {now:?}");
}

/// A task goetia changed a service into, while another program has that service open: SCM keeps the deleted service, and
/// answers for it as for an installed one, for as long as `kept` is open.
struct Replacement {
    // Closed first, so that the guard finds no record to remove.
    kept: windows_service::service::Service,
    mgr: Scm,
    guard: TaskGuard,
    task: DaemonSpec,
}

impl Replacement {
    /// The task runs `command`.
    fn new(command: Vec<String>) -> Self {
        let mgr = support::stock_shim_manager();
        let guard = TaskGuard::new();
        let id = &guard.id;
        let task = task_spec(id, command, Some(SCHEDULE), User::Root, None);
        mgr.install(&service_as(id, Protocol::Native), false)
            .expect("install the service");
        let kept = support::opened_elsewhere(id.as_str());
        mgr.install(&task, false).expect("change it to a task");
        let replacement = Self { kept, mgr, guard, task };
        replacement.assert_service_kept();
        replacement
    }

    fn id(&self) -> &Id {
        &self.guard.id
    }

    /// Without the record a test of what hides behind it shows nothing.
    #[track_caller]
    fn assert_service_kept(&self) {
        let deleted = service_key(self.id().as_str(), KEY_READ).get_value::<u32, _>("DeleteFlag");
        assert!(matches!(deleted, Ok(1)), "the service was not deleted: {deleted:?}");
        self.kept.query_status().expect("the handle keeps the record");
    }
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn status_and_list_show_the_task_that_replaced_a_service_a_handle_keeps(#[fixture(scm_group)] _group: &Group) {
    let replacement = Replacement::new(vec![support::current_exe_str()]);
    let id = replacement.id();

    let listed = replacement.mgr.list().expect("list");
    let status = replacement.mgr.status(id).expect("status");

    let listed: Vec<_> = listed
        .iter()
        .filter(|entry| match entry {
            Installed::Ours { spec, .. } => spec.common().id == *id,
            Installed::OursUnusable { name, .. } => name.eq_ignore_ascii_case(id.as_str()),
            Installed::Undetermined { name, .. } => name.as_deref() == Some(id.as_str()),
        })
        .collect();
    assert!(
        matches!(
            listed.as_slice(),
            [Installed::Ours { spec, status: Status::Task(_) }] if *spec == replacement.task
        ),
        "{listed:?}"
    );
    assert!(matches!(status, Status::Task(_)), "{status:?}");
    replacement.assert_service_kept();
}

/// It says so because the task is there and equal: with the task gone, everything is still to be made.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn an_unchanged_task_is_up_to_date_beside_the_service_it_replaced(#[fixture(scm_group)] _group: &Group) {
    let replacement = Replacement::new(vec![support::current_exe_str()]);
    let (mgr, id) = (&replacement.mgr, replacement.id());

    let again = mgr.install(&replacement.task, false).expect("install again");

    assert!(matches!(again, Outcome::UpToDate), "{again:?}");
    assert!(task_exists(id), "the task was removed");
    support::cmd::run("schtasks.exe", &["/delete", "/tn", &format!(r"\Goetia\{id}"), "/f"]).expect_ok();
    let without = mgr.preview_install(&replacement.task).expect("preview with no task");
    assert!(matches!(without, Outcome::Create), "{without:?}");
    replacement.assert_service_kept();
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn enable_and_disable_arm_the_task_that_replaced_a_service_a_handle_keeps(#[fixture(scm_group)] _group: &Group) {
    let replacement = Replacement::new(vec![support::current_exe_str()]);
    let (mgr, id) = (&replacement.mgr, replacement.id());

    mgr.enable(id).unwrap_or_else(|e| panic!("enable: {}", e.report()));
    assert!(task_status(mgr, id).common.enabled, "after `enable`");
    mgr.disable(id).unwrap_or_else(|e| panic!("disable: {}", e.report()));
    assert!(!task_status(mgr, id).common.enabled, "after `disable`");
    replacement.assert_service_kept();
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn start_and_stop_run_the_task_that_replaced_a_service_a_handle_keeps(#[fixture(scm_group)] _group: &Group) {
    let listener = ConnectBack::listen();
    let replacement = Replacement::new(runs_until_ended(&listener));
    let (mgr, id) = (&replacement.mgr, replacement.id());

    mgr.start(id, Budget::DEFAULT)
        .unwrap_or_else(|e| panic!("start: {}", e.report()));
    listener.accept("the task's program to start");
    assert_eq!(task_status(mgr, id).common.state, State::Running);
    mgr.stop(id, Some(Budget::DEFAULT))
        .unwrap_or_else(|e| panic!("stop: {}", e.report()));

    assert_eq!(task_status(mgr, id).common.state, State::Idle);
    replacement.assert_service_kept();
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_removes_the_task_that_replaced_a_service_a_handle_keeps(#[fixture(scm_group)] _group: &Group) {
    for in_flight in [RunInFlight::Stop, RunInFlight::Leave] {
        let replacement = Replacement::new(vec![support::current_exe_str()]);
        let (mgr, id) = (&replacement.mgr, replacement.id());
        assert!(task_exists(id), "precondition: the task is installed");

        mgr.uninstall(id, in_flight)
            .unwrap_or_else(|e| panic!("uninstall, {in_flight:?}: {}", e.report()));

        assert!(
            !task_exists(id),
            "`uninstall` succeeded and left the task: {in_flight:?}"
        );
        assert!(!records_of(id).exists(), "its records went with it: {in_flight:?}");
        replacement.assert_service_kept();
    }
}

/// Uninstalls the task `id` with `--no-stop` while a file in its run records is held, which leaves the records and the
/// removal's marker. The file is returned, still held.
fn uninstall_leaving_records(mgr: &Scm, id: &Id) -> std::fs::File {
    let held = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(records_of(id).join("held"))
        .expect("hold a file in the records");
    mgr.uninstall(id, RunInFlight::Leave)
        .unwrap_or_else(|e| panic!("uninstall --no-stop: {}", e.report()));
    assert!(!task_exists(id), "precondition: the task is gone");
    assert!(
        records_of(id).is_dir() && marker_of(id).exists(),
        "precondition: the held records and the marker are left"
    );
    held
}

/// What `uninstall --no-stop` of the task left is removed by the next `uninstall`, which finds only the old service.
/// One with `--no-stop` waits for nothing: it leaves the records while they are held, and says so.
///
/// That one is a child process: one that waited instead would say so too, and then end once the file is released.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_removes_the_records_a_task_left_at_a_service_a_handle_keeps(#[fixture(scm_group)] _group: &Group) {
    let replacement = Replacement::new(vec![support::current_exe_str()]);
    let (mgr, id) = (&replacement.mgr, replacement.id());
    let _marker = support::cleanup::FileGuard::new(marker_of(id));
    let held = uninstall_leaving_records(mgr, id);
    replacement.assert_service_kept();

    let mut no_stop = ReadGoetia::spawn(&["daemon", "uninstall", "--no-stop", id.as_str()]);
    let said = no_stop.next_line();
    drop(held);
    let (code, after) = no_stop.end();

    assert!(
        said.contains("run records of") && said.contains("were left"),
        "`uninstall --no-stop` did not leave the held records; it said: {said:?}, then {after:?}"
    );
    assert_eq!(code, Some(0), "it said: {said:?}, then {after:?}");
    assert!(
        records_of(id).is_dir() && marker_of(id).exists(),
        "the records it said it left are gone"
    );
    replacement.assert_service_kept();

    mgr.uninstall(id, RunInFlight::Stop)
        .unwrap_or_else(|e| panic!("uninstall: {}", e.report()));

    assert!(
        !records_of(id).exists(),
        "`uninstall` succeeded and left the task's records"
    );
    assert!(!marker_of(id).exists(), "the removal's marker is left");
    replacement.assert_service_kept();
}

/// Only a dead service's `uninstall` removes what a task left at the id: a service that stands was installed over it.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_of_a_service_leaves_the_records_an_earlier_task_left(#[fixture(scm_group)] _group: &Group) {
    let mgr = support::stock_shim_manager();
    let guard = TaskGuard::new();
    let id = &guard.id;
    let _marker = support::cleanup::FileGuard::new(marker_of(id));
    mgr.install(&task_as(id, User::Root, None), false)
        .expect("install the task");
    drop(uninstall_leaving_records(&mgr, id));
    mgr.install(&service_as(id, Protocol::Native), false)
        .expect("install the service");

    mgr.uninstall(id, RunInFlight::Stop)
        .unwrap_or_else(|e| panic!("uninstall: {}", e.report()));

    assert!(
        records_of(id).is_dir() && marker_of(id).exists(),
        "the uninstall of a service removed a task's records"
    );
}

// Running =============================================================================================================

/// The task `id` whose program is `command` and whose output goes to `logs` where it has one. It has
/// no schedule: only a test starts it.
pub(crate) fn task_running(id: &Id, command: Vec<String>, logs: Option<&Path>) -> DaemonSpec {
    task_spec(id, command, None, User::Root, logs)
}

/// This binary, told to print a line and exit with `code`.
pub(crate) fn prints_and_exits(code: i32, text: &str) -> Vec<String> {
    vec![
        support::current_exe_str(),
        PRINT_AND_EXIT.to_owned(),
        code.to_string(),
        text.to_owned(),
    ]
}

/// This binary, told to connect to `listener` and then run until it is stopped or killed.
pub(crate) fn runs_until_ended(listener: &ConnectBack) -> Vec<String> {
    vec![
        support::current_exe_str(),
        RUN_UNTIL_KILLED.to_owned(),
        listener.port().to_string(),
    ]
}

/// A `run` of `id` on its own thread, started before the program is released: its result once it ends.
fn run_of(mgr: &Scm, id: &Id) -> Result<Exit, Error> {
    mgr.run(id, &mut Vec::new())
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn run_returns_the_programs_exit_and_its_lines(#[fixture(scm_group)] _group: &Group) {
    // Declared first, so it goes last: the task is removed before the directory its log is in. Protected, as an
    // install requires of the folder of a task's own `logs:`.
    let dir = support::protected_dir(None);
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    let spec = task_running(id, prints_and_exits(7, "hello"), Some(&dir.path().join("job.log")));
    mgr.install(&spec, false).expect("install");

    let mut out = Vec::new();
    let exit = mgr.run(id, &mut out).expect("run");

    assert_eq!(exit, Exit::Code(7), "the program's own exit");
    let out = String::from_utf8(out).expect("the program wrote text");
    assert!(
        out.lines().count() == 1 && out.starts_with("hello "),
        "the run's line, and no marker: {out:?}"
    );
    assert_eq!(task_status(&mgr, id).common.state, State::Idle);
    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_second_run_shows_none_of_the_first_runs_lines(#[fixture(scm_group)] _group: &Group) {
    let dir = support::protected_dir(None);
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    let spec = task_running(id, prints_and_exits(0, "run"), Some(&dir.path().join("job.log")));
    mgr.install(&spec, false).expect("install");

    let (mut first, mut second) = (Vec::new(), Vec::new());
    mgr.run(id, &mut first).expect("the first run");
    mgr.run(id, &mut second).expect("the second run");

    let (first, second) = (
        String::from_utf8(first).expect("text"),
        String::from_utf8(second).expect("text"),
    );
    assert_eq!(first.lines().count(), 1, "{first:?}");
    assert_eq!(second.lines().count(), 1, "only the second run's own line: {second:?}");
    assert_ne!(first, second, "each run prints its own process's id");
    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");
}

/// A stop ends the run through Task Scheduler, which gives the program its close event: the program ends
/// as a console process does, and the shim records it as a stop.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn stop_ends_a_run_and_run_reports_the_stopped_code(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    let listener = ConnectBack::listen();
    mgr.install(&task_running(id, runs_until_ended(&listener), None), false)
        .expect("install");

    std::thread::scope(|scope| {
        let run = scope.spawn(|| run_of(&mgr, id));
        let ends_the_run = EndsTheRunOnPanic::new(id);
        listener.accept("the task's program to start");

        mgr.stop(id, Some(Budget::DEFAULT)).expect("stop");
        ends_the_run.defuse();

        let exit = run.join().expect("the run thread").expect("run");
        assert_eq!(exit, Exit::Code(0xC000_013A_u32 as i32), "a stopped run's code");
    });
    assert_eq!(task_status(&mgr, id).common.state, State::Idle);
    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");
}

/// A kill ends the shim's process, which writes no record: the run's exit is unknown.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn kill_ends_a_run_and_run_reports_unrecorded(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    let listener = ConnectBack::listen();
    mgr.install(&task_running(id, runs_until_ended(&listener), None), false)
        .expect("install");

    std::thread::scope(|scope| {
        let run = scope.spawn(|| run_of(&mgr, id));
        let ends_the_run = EndsTheRunOnPanic::new(id);
        listener.accept("the task's program to start");

        mgr.kill(id).expect("kill");
        ends_the_run.defuse();

        let failed = run
            .join()
            .expect("the run thread")
            .expect_err("a killed run has no exit");
        assert!(matches!(failed, Error::RunUnrecorded { .. }), "{failed:?}");
    });
    assert_eq!(task_status(&mgr, id).common.state, State::Idle);
    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn run_refuses_a_run_in_flight(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    let listener = ConnectBack::listen();
    mgr.install(&task_running(id, runs_until_ended(&listener), None), false)
        .expect("install");
    mgr.start(id, Budget::DEFAULT).expect("start");
    listener.accept("the task's program to start");

    let refused = run_of(&mgr, id).expect_err("a run in flight is not run again");
    assert!(matches!(refused, Error::AlreadyRunning { .. }), "{refused:?}");
    assert_eq!(task_status(&mgr, id).common.state, State::Running);

    mgr.stop(id, Some(Budget::DEFAULT)).expect("stop");
    assert_eq!(task_status(&mgr, id).common.state, State::Idle);
    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn start_returns_before_the_run_ends(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    let listener = ConnectBack::listen();
    mgr.install(&task_running(id, runs_until_ended(&listener), None), false)
        .expect("install");

    // The program runs until it is stopped, so a `start` that waited for the run to end would never
    // return: it returns once Task Scheduler has accepted the run.
    mgr.start(id, Budget::DEFAULT).expect("start");

    listener.accept("the task's program to start");
    let status = task_status(&mgr, id);
    assert_eq!(status.common.state, State::Running);
    assert_eq!(status.last_result, None, "no run has ended");
    mgr.stop(id, Some(Budget::DEFAULT)).expect("stop");
    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");
}

/// `restart --timeout 0` sends the stop and asks for the start without waiting for the run to end. A
/// run still alive makes Task Scheduler accept the `Run` and begin nothing, so the start is refused
/// naming it. No stop is sent here, so the run is alive whatever the timing.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_start_after_an_unwaited_stop_is_refused_while_the_run_is_alive(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    let listener = ConnectBack::listen();
    mgr.install(&task_running(id, runs_until_ended(&listener), None), false)
        .expect("install");
    mgr.start(id, Budget::DEFAULT).expect("start");
    listener.accept("the task's program to start");
    let pid = task_status(&mgr, id).common.pid.expect("a running task has a pid");

    let refused = mgr
        .request_start_after_stop(id)
        .expect_err("a start over a run still alive is refused");

    assert!(matches!(refused, Error::StillRunning { .. }), "{refused:?}");
    let status = task_status(&mgr, id);
    assert_eq!(status.common.state, State::Running);
    assert_eq!(status.common.pid, Some(pid), "the run it refused to start over");
    mgr.stop(id, Some(Budget::DEFAULT)).expect("stop");
    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");
}

/// `run` of a task with no `logs` writes nothing to the output, not even why, and still returns the run's exit.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn run_of_a_task_without_logs_shows_no_output_and_returns_the_exit(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    mgr.install(&task_running(id, prints_and_exits(3, "hello"), None), false)
        .expect("install");

    let mut out = Vec::new();
    let exit = mgr.run(id, &mut out).expect("run");

    assert_eq!(exit, Exit::Code(3));
    assert_eq!(String::from_utf8_lossy(&out), "");
    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");
}

/// An ended run stays in Task Scheduler's listing for a few milliseconds, and a `run` straight after it
/// is neither refused as a run in flight nor made to wait for the listing.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn run_right_after_a_finished_run_is_not_refused_while_the_listing_lingers(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    mgr.install(&task_running(id, prints_and_exits(0, "run"), None), false)
        .expect("install");

    for which in ["first", "second", "third"] {
        let exit = mgr
            .run(id, &mut Vec::new())
            .unwrap_or_else(|e| panic!("the {which} run, straight after the one before: {}", e.report()));
        assert_eq!(exit, Exit::Code(0), "{which}");
    }
    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");
}

/// A task whose definition changes after it has run is rewritten, and its next run is the new one's.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn editing_a_task_after_it_ran_works(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    mgr.install(&task_running(id, prints_and_exits(1, "before"), None), false)
        .expect("install");
    assert_eq!(mgr.run(id, &mut Vec::new()).expect("the first run"), Exit::Code(1));

    let edited = mgr
        .install(&task_running(id, prints_and_exits(2, "after"), None), false)
        .expect("the edit");

    assert!(matches!(edited, Outcome::Update { .. }), "{edited:?}");
    assert_eq!(
        mgr.run(id, &mut Vec::new()).expect("a run of the edited task"),
        Exit::Code(2)
    );
    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");
}

/// An uninstall of a task that is armed and running disarms it, ends the run and waits for the shim to
/// exit, then removes the task.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_of_a_running_armed_task_ends_it(#[fixture(scm_group)] _group: &Group) {
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    let listener = ConnectBack::listen();
    let spec = task_spec(id, runs_until_ended(&listener), Some(SCHEDULE), User::Root, None);
    mgr.install(&spec, false).expect("install");
    mgr.enable(id).expect("enable");
    mgr.start(id, Budget::DEFAULT).expect("start");
    listener.accept("the task's program to start");
    let pid = task_status(&mgr, id).common.pid.expect("a running task has a pid");
    let shim = ProcessHandle::open(pid);

    mgr.uninstall(id, RunInFlight::Stop)
        .expect("uninstall of a running, armed task");

    let gone = mgr.status(id).expect_err("the task is gone");
    assert!(matches!(gone.cause(), Error::NotInstalled { .. }), "{gone:?}");
    assert!(
        shim.has_exited(),
        "the uninstall returned while the shim (pid {pid}) was still running"
    );
    assert!(!records_of(id).exists(), "its records go with it");
}

/// The tasks Task Scheduler lists under `\Goetia`, by the names `schtasks` gives them.
fn goetia_folder_tasks() -> Vec<String> {
    let listing = support::cmd::run("schtasks.exe", &["/query", "/fo", "csv", "/nh"]).expect_ok();
    listing
        .stdout
        .lines()
        .filter_map(|line| line.split(',').next())
        .map(|name| name.trim_matches('"'))
        .filter(|name| name.to_ascii_lowercase().starts_with(r"\goetia\"))
        .map(str::to_owned)
        .collect()
}

/// Whether Task Scheduler has the folder `\Goetia`.
pub(crate) fn goetia_folder_exists() -> bool {
    support::cmd::run("schtasks.exe", &["/query", "/tn", r"\Goetia\"]).ok()
}

/// Whether Task Scheduler has the task `\Goetia\<id>`.
pub(crate) fn task_exists(id: &Id) -> bool {
    support::cmd::run("schtasks.exe", &["/query", "/tn", &format!(r"\Goetia\{id}")]).ok()
}

/// Removes every task `\Goetia` holds, which an abrupt stop of an earlier run can have left, so that a test
/// whose subject is the folder's emptiness starts from an empty one. A task goetia can name is removed as a
/// guard removes it (its runs ended first); any other is deleted outright.
fn clear_goetia_folder() {
    for name in goetia_folder_tasks() {
        let id = name.rsplit('\\').next().and_then(|stem| Id::try_from(stem).ok());
        match id {
            Some(id) => {
                remove_task(&id);
                support::cleanup::remove_or_warn(&records_of(&id), true);
            }
            None => {
                let deleted = support::cmd::run("schtasks.exe", &["/delete", "/tn", &name, "/f"]);
                if !deleted.ok() {
                    eprintln!("warning: left behind: {deleted}");
                }
            }
        }
    }
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_removes_the_task_its_records_and_the_empty_folder(#[fixture(scm_group)] _group: &Group) {
    clear_goetia_folder();
    let guard = TaskGuard::new();
    let id = &guard.id;
    let mgr = support::stock_shim_manager();
    mgr.install(&task_running(id, prints_and_exits(0, "run"), None), false)
        .expect("install");
    mgr.run(id, &mut Vec::new()).expect("a run, which leaves a record");
    assert_eq!(
        goetia_folder_tasks(),
        [format!(r"\Goetia\{id}")],
        "precondition: this is the only task in the folder (leftovers were removed at the start), so its \
         removal empties it"
    );
    assert!(records_of(id).is_dir(), "precondition: the run left its records");

    mgr.uninstall(id, RunInFlight::Stop).expect("uninstall");

    assert!(!task_exists(id), "the task");
    assert!(!records_of(id).exists(), "its records");
    assert!(!goetia_folder_exists(), "the folder it was the last task of");
}

/// An id held by something goetia did not make is refused by an install of either kind, with or without
/// `--force`, and what holds it is left as it was. A foreign service and a foreign task each hold the id
/// against both a task and a service.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn an_id_held_by_a_foreign_service_or_task_is_refused_both_ways(#[fixture(scm_group)] _group: &Group) {
    let mgr = support::stock_shim_manager();
    let refused = |holder: &str, id: &Id| {
        let specs = [
            ("a task", task_as(id, User::Root, Some(SCHEDULE))),
            ("a service", service_as(id, Protocol::Native)),
        ];
        for (what, spec) in specs {
            for force in [false, true] {
                let outcome = mgr
                    .install(&spec, force)
                    .unwrap_or_else(|e| panic!("{holder}, {what}, force {force}: {}", e.report()));
                assert!(
                    matches!(outcome, Outcome::RefuseForeign { .. }),
                    "{holder} holds the id against {what} (force {force}): {outcome:?}"
                );
            }
        }
    };

    let service = TaskGuard::new();
    support::cmd::run(
        "sc.exe",
        &[
            "create",
            service.id.as_str(),
            "binPath=",
            &support::current_exe_str(),
            "start=",
            "demand",
        ],
    )
    .expect_ok();
    refused("a foreign service", &service.id);
    assert!(
        support::cmd::run("sc.exe", &["query", service.id.as_str()]).ok(),
        "the foreign service is still there"
    );
    assert!(!task_exists(&service.id), "and no task was made beside it");

    let task = TaskGuard::new();
    support::cmd::run(
        "schtasks.exe",
        &[
            "/create",
            "/tn",
            &format!(r"\Goetia\{}", task.id),
            "/tr",
            "cmd.exe /c exit 0",
            "/sc",
            "onstart",
            "/ru",
            "SYSTEM",
            "/f",
        ],
    )
    .expect_ok();
    refused("a foreign task", &task.id);
    assert!(task_exists(&task.id), "the foreign task is still there");
    assert!(
        !support::cmd::run("sc.exe", &["query", task.id.as_str()]).ok(),
        "and no service was made beside it"
    );
    assert!(!records_of(&task.id).exists(), "nor any records");
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn windows_passes_task_conformance(#[fixture(scm_group)] _group: &Group) {
    let mgr = support::stock_shim_manager();
    // Every task `run_tasks` makes, with a schedule and without, runs until it is stopped.
    let listener = ConnectBack::listen();
    conformance::run_tasks(&mgr, &|id, schedule| {
        let id = Id::try_from(id).expect("a conformance id is an id");
        task_spec(&id, runs_until_ended(&listener), schedule, User::Root, None)
    });
}
