//! `uninstall --no-stop` of a task on the real Task Scheduler, and of a service on the real SCM: a run that uninstalls
//! its own id through the `goetia` binary is not ended by it, and goes on until the test releases it through its
//! connection.

use std::io::Read as _;
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

use goetia::backend::scm::manager::Scm;
use goetia::decide::Outcome;
use goetia::error::Error;
use goetia::manager::{Budget, Installed, RunInFlight, ServiceManager as _, State};
use goetia::spec::{DaemonSpec, Id, Protocol, Restart, ServiceFields, ServiceSpec, User};
use windows_sys::Win32::Foundation::ERROR_SERVICE_DISABLED;
use winreg::enums::KEY_READ;

use crate::common::fixture_command;
use crate::managed::{UNIT_DIR_EXCLUSIVE, assert_kept_by_the_service, install_native, reporting};
use crate::support::registry::service_key;
use crate::support::scm_wait::wait_for_record_gone;
use crate::support::sentinel::UNINSTALL_SELF_THEN_RELEASE;
use crate::support::windows_tasks::{ProcessHandle, task_spec};
use crate::support::{self, ConnectBack, Group, ServiceGuard, scm_group, wait};
use crate::tasks::{TaskGuard, records_of, service_as, task_exists};

/// This binary told to uninstall `id` with `--no-stop` and then go on until released, writing `after`.
fn uninstalling_itself(id: &Id, listener: &ConnectBack, after: &std::path::Path) -> Vec<String> {
    vec![
        support::current_exe_str(),
        UNINSTALL_SELF_THEN_RELEASE.to_owned(),
        env!("CARGO_BIN_EXE_goetia").to_owned(),
        id.to_string(),
        listener.port().to_string(),
        after.display().to_string(),
    ]
}

/// The task `id`, whose program is [`uninstalling_itself`].
fn self_uninstalling(id: &Id, listener: &ConnectBack, after: &std::path::Path) -> DaemonSpec {
    task_spec(id, uninstalling_itself(id, listener, after), None, User::Root, None)
}

/// The run that removed its own daemon and waits for the test: what it reported of its uninstall, and the two ends
/// of its life. Dropping it releases the run (the test's end of the connection closes).
struct LeftRun {
    uninstall_code: String,
    uninstall_output: String,
    process: ProcessHandle,
    stream: TcpStream,
}

impl LeftRun {
    /// Blocks until the run has uninstalled its own daemon and reported: the event the run causes, with no bound.
    fn accept(listener: &ConnectBack) -> Self {
        let mut stream = listener.accept_unbounded();
        let mut report = String::new();
        stream.read_to_string(&mut report).expect("the run's report");
        let mut parts = report.splitn(3, '\n');
        let pid = parts.next().and_then(|pid| pid.parse().ok());
        let (Some(pid), Some(code), Some(output)) = (pid, parts.next(), parts.next()) else {
            panic!("the run reported {report:?}, not `<pid>\\n<code>\\n<output>`");
        };
        Self {
            uninstall_code: code.to_owned(),
            uninstall_output: output.to_owned(),
            process: ProcessHandle::open(pid),
            stream,
        }
    }

    /// Lets the run go on, and returns once its process has exited by itself.
    fn release_and_wait_for_its_exit(self) {
        drop(self.stream);
        self.process.wait_for_exit();
    }
}

/// Where the removal's marker of `id` stands, beside the run records.
pub(crate) fn marker_of(id: &Id) -> PathBuf {
    records_of(id).with_file_name(format!("{id}~removing"))
}

/// A run that uninstalls its own task with `--no-stop` keeps its records while it lives (an `install` is refused);
/// once it exits, the id is clean and installs.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_run_that_uninstalls_its_own_task_with_no_stop_goes_on_until_it_exits(#[fixture(scm_group)] _group: &Group) {
    // Declared first, so they go last: the task and its records are removed before the directory the run writes in.
    let dir = tempfile::tempdir().expect("tempdir");
    let guard = TaskGuard::new();
    let id = &guard.id;
    let _marker = support::cleanup::FileGuard::new(marker_of(id));
    let mgr = support::stock_shim_manager();
    let listener = ConnectBack::listen();
    let after = dir.path().join("after");
    let spec = self_uninstalling(id, &listener, &after);
    mgr.install(&spec, false).expect("install");
    mgr.start(id, Budget::DEFAULT).expect("start");

    let run = LeftRun::accept(&listener);

    assert_eq!(
        run.uninstall_code, "0",
        "the run's own uninstall failed: {}",
        run.uninstall_output
    );
    let gone = mgr.status(id).expect_err("the task is not installed");
    assert!(matches!(gone.cause(), Error::NotInstalled { .. }), "{gone:?}");
    assert!(!task_exists(id), "Task Scheduler has no task of the id");
    assert!(!run.process.has_exited(), "the run was not ended");
    assert!(
        !after.exists(),
        "the run is held, so it has written nothing after its uninstall"
    );
    assert!(records_of(id).is_dir(), "the run's records stay");
    assert!(marker_of(id).exists(), "and so does the removal's marker");
    // Shows the run's shim file survives the uninstall, not that the sweep spares one it placed: this build-tree
    // shim is no file the provider placed, so the sweep never touches it.
    assert!(
        std::path::Path::new(env!("CARGO_BIN_EXE_goetia-shim")).exists(),
        "the shim file the run uses is still there after the uninstall's sweep"
    );

    let refused = mgr.install(&spec, false).expect_err("the run holds the records");
    assert!(
        matches!(refused.cause(), Error::RunRecordsHeld { .. }),
        "{}",
        refused.report()
    );
    assert!(marker_of(id).exists(), "the refused install changed nothing");
    assert!(!task_exists(id), "and registered nothing");
    // A service at the id is the same install over the same records.
    let refused = mgr
        .install(&service_as(id, Protocol::Native), false)
        .expect_err("the run holds the records");
    assert!(
        matches!(refused.cause(), Error::RunRecordsHeld { .. }),
        "{}",
        refused.report()
    );
    let absent = mgr.status(id).expect_err("no service was registered");
    assert!(matches!(absent.cause(), Error::NotInstalled { .. }), "{absent:?}");

    run.release_and_wait_for_its_exit();

    assert!(
        after.exists(),
        "the run went on after its uninstall returned, and wrote its file"
    );
    let gone = mgr.status(id).expect_err("the task is still not installed");
    assert!(matches!(gone.cause(), Error::NotInstalled { .. }), "{gone:?}");
    // The shim's pin outlives the program, so install is retried until it stops being refused.
    let mut created = None;
    wait::until_paced(Duration::from_millis(50), || match mgr.install(&spec, false) {
        Ok(outcome) => {
            created = Some(outcome);
            true
        }
        Err(e) if matches!(e.cause(), Error::RunRecordsHeld { .. }) => false,
        Err(e) => panic!("the next install: {}", e.report()),
    });
    assert!(matches!(created, Some(Outcome::Create)), "{created:?}");
    assert!(!marker_of(id).exists(), "no marker of the old removal is left");
    assert!(task_exists(id), "the task is installed again");
}

/// `uninstall --no-stop` of the id the run left does not wait for it: it returns at once with the records and the
/// marker as they were. Once the run has ended, an `uninstall` of the id removes them.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_no_stop_uninstall_of_the_id_a_run_left_does_not_wait_for_it(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().expect("tempdir");
    let guard = TaskGuard::new();
    let id = &guard.id;
    let _marker = support::cleanup::FileGuard::new(marker_of(id));
    let mgr = support::stock_shim_manager();
    let listener = ConnectBack::listen();
    let spec = self_uninstalling(id, &listener, &dir.path().join("after"));
    mgr.install(&spec, false).expect("install");
    mgr.start(id, Budget::DEFAULT).expect("start");
    let run = LeftRun::accept(&listener);
    assert_eq!(run.uninstall_code, "0", "{}", run.uninstall_output);

    let absent = mgr
        .uninstall(id, RunInFlight::Leave)
        .expect_err("nothing is installed at the id");

    assert!(matches!(absent.cause(), Error::NotInstalled { .. }), "{absent:?}");
    assert!(!run.process.has_exited(), "the run was not ended");
    assert!(
        records_of(id).is_dir() && marker_of(id).exists(),
        "the held records and the marker stay"
    );

    run.release_and_wait_for_its_exit();
    // Waits for the shim's pin, which the run's exit releases.
    let absent = mgr
        .uninstall(id, RunInFlight::Stop)
        .expect_err("nothing is installed at the id");

    assert!(matches!(absent.cause(), Error::NotInstalled { .. }), "{absent:?}");
    assert!(!records_of(id).exists(), "the records are removed");
    assert!(!marker_of(id).exists(), "and the marker");
}

// A service ===========================================================================================================

/// `SERVICE_DISABLED`.
const DISABLED: u32 = 4;

/// The start type the registry holds for the service `id`, and whether it is marked for deletion.
fn start_type_and_mark(id: &Id) -> (u32, bool) {
    let key = service_key(id.as_str(), KEY_READ);
    let marked = key.get_value::<u32, _>("DeleteFlag").is_ok_and(|flag| flag != 0);
    (key.get_value("Start").expect("read Start"), marked)
}

/// A `protocol: plain` service whose program uninstalls the service with `--no-stop` runs on to its own exit. Until
/// then SCM has it, running, disabled and marked for deletion; afterwards the id is clean and installs.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_service_that_uninstalls_itself_with_no_stop_goes_on_until_it_exits(#[fixture(scm_group)] _group: &Group) {
    // Declared first, so it goes last: the service is stopped before the directory its program writes in is removed.
    let dir = tempfile::tempdir().expect("tempdir");
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let mgr = support::stock_shim_manager();
    let listener = ConnectBack::listen();
    let after = dir.path().join("after");
    let name = Id::try_from(id.as_str()).expect("a test id is an id");
    let spec = ServiceSpec::new(ServiceFields {
        protocol: Protocol::Plain,
        ..support::base_fields(&id, uninstalling_itself(&name, &listener, &after))
    })
    .map(DaemonSpec::from)
    .expect("a valid service");
    let id = &name;
    mgr.install(&spec, false).expect("install");
    mgr.enable(id).expect("enable");
    mgr.start(id, Budget::DEFAULT).expect("start");
    let run = LeftRun::accept(&listener);

    assert_eq!(
        run.uninstall_code, "0",
        "the service's own uninstall failed: {}",
        run.uninstall_output
    );
    assert!(!run.process.has_exited(), "the run was not ended");
    assert!(
        !after.exists(),
        "the run is held, so it has written nothing after its uninstall"
    );
    let status = mgr.status(id).expect("SCM still has the service");
    assert_eq!(status.common().state, State::Running);
    assert!(!status.common().enabled, "nothing starts it again");
    let pid = status.common().pid.expect("a running service has a pid");
    let shim = ProcessHandle::open(pid);
    assert_eq!(start_type_and_mark(id), (DISABLED, true));
    let listed = mgr.list().expect("list");
    assert!(
        listed
            .iter()
            .any(|entry| matches!(entry, Installed::Ours { spec, .. } if spec.common().id == *id)),
        "`list` shows it until it stops"
    );

    // Already marked: there is nothing left to do, and the run is still left alone.
    mgr.uninstall(id, RunInFlight::Leave)
        .expect("uninstall --no-stop again");

    assert_kept_by_the_service("install", &mgr.install(&spec, false), id.as_str());
    let still = mgr.status(id).expect("SCM still has the service");
    assert_eq!(
        (still.common().state, still.common().pid),
        (State::Running, Some(pid)),
        "the same process runs"
    );
    assert!(!run.process.has_exited() && !shim.has_exited(), "the run goes on");

    run.release_and_wait_for_its_exit();
    // The shim reports `STOPPED` before it exits.
    shim.wait_for_exit();

    assert!(
        after.exists(),
        "the run went on after its uninstall returned, and wrote its file"
    );
    wait_for_record_gone(id.as_str());
    let gone = mgr.status(id).expect_err("the service is not installed");
    assert!(matches!(gone.cause(), Error::NotInstalled { .. }), "{gone:?}");
    let installed = mgr.install(&spec, false).expect("the next install");
    assert!(matches!(installed, Outcome::Create), "{installed:?}");
}

/// A `protocol: native` service that `uninstall --no-stop` left running, with its process held.
///
/// `start` registers a notification before the mark, so a later arm on this service can be silent about the current
/// state (SCM does that only after an earlier registration): the case these tests cover.
struct LeftService {
    mgr: Scm,
    spec: DaemonSpec,
    pid: u32,
    process: ProcessHandle,
    /// Where the program reports that it handled a STOP.
    stopped: ConnectBack,
    _guard: ServiceGuard,
}

impl LeftService {
    fn new() -> Self {
        let mgr = Scm::new();
        let id = support::random_test_id();
        let guard = ServiceGuard::new(&id);
        let (started, stopped) = (ConnectBack::listen(), ConnectBack::listen());
        let spec = reporting(&id, Restart::OnFailure, &started, &stopped);
        let id = &spec.common().id;
        mgr.install(&spec, false).expect("install");
        mgr.enable(id).expect("enable");
        mgr.start(id, Budget::DEFAULT).expect("start");
        started.accept("the fixture to report SERVICE_RUNNING");
        let pid = mgr.status(id).expect("status").common().pid.expect("a running pid");
        let process = ProcessHandle::open(pid);

        mgr.uninstall(id, RunInFlight::Leave).expect("uninstall --no-stop");

        assert_eq!(start_type_and_mark(id), (DISABLED, true));
        Self {
            mgr,
            spec,
            pid,
            process,
            stopped,
            _guard: guard,
        }
    }

    fn id(&self) -> &Id {
        &self.spec.common().id
    }

    /// Its process has ended and SCM has no service of the id.
    fn assert_gone(&self) {
        self.process.wait_for_exit();
        wait_for_record_gone(self.id().as_str());
        let gone = self.mgr.status(self.id()).expect_err("the service is not installed");
        assert!(matches!(gone.cause(), Error::NotInstalled { .. }), "{gone:?}");
    }
}

#[skuld::test]
fn a_no_stop_uninstall_leaves_a_running_native_service(#[fixture(scm_group)] _group: &Group) {
    let left = LeftService::new();

    let status = left.mgr.status(left.id()).expect("SCM still has the service");

    assert_eq!(
        (status.common().state, status.common().pid, status.common().enabled),
        (State::Running, Some(left.pid), false)
    );
    assert!(!left.process.has_exited(), "the run was not ended");
}

/// An `uninstall` without the flag finishes the removal of a service that was left running.
#[skuld::test]
fn a_plain_uninstall_of_a_service_left_running_stops_and_removes_it(#[fixture(scm_group)] _group: &Group) {
    let left = LeftService::new();

    left.mgr.uninstall(left.id(), RunInFlight::Stop).expect("uninstall");

    left.stopped.accept("the fixture to handle SERVICE_CONTROL_STOP");
    left.assert_gone();
}

/// SCM refuses to start a service that is disabled, also while it runs, and the run goes on.
#[skuld::test]
fn a_start_of_a_service_left_running_fails_and_leaves_the_run(#[fixture(scm_group)] _group: &Group) {
    let left = LeftService::new();

    let refused = left
        .mgr
        .start(left.id(), Budget::DEFAULT)
        .expect_err("the service is disabled");

    assert_eq!(
        refused.raw_os_error(),
        Some(ERROR_SERVICE_DISABLED as i32),
        "{}",
        refused.report()
    );
    let status = left.mgr.status(left.id()).expect("SCM still has the service");
    assert_eq!(
        (status.common().state, status.common().pid),
        (State::Running, Some(left.pid))
    );
}

/// `restart` ends the run, which finishes the removal, and has nothing to start.
#[skuld::test]
fn a_restart_of_a_service_left_running_stops_and_removes_it_and_fails(#[fixture(scm_group)] _group: &Group) {
    let left = LeftService::new();

    let restart = support::cmd::run(env!("CARGO_BIN_EXE_goetia"), &["daemon", "restart", left.id().as_str()]);

    // 4 when the start met the record as SCM removed it.
    assert!(matches!(restart.code, Some(1 | 4)), "{restart}");
    left.stopped.accept("the fixture to handle SERVICE_CONTROL_STOP");
    left.assert_gone();
}

/// The `protocol: native` service `id` that runs [`crate::fixture`] in `mode`, with `extra` after it.
fn native_in_mode(id: &str, started: &ConnectBack, stopped: &ConnectBack, mode: &str, extra: &[&str]) -> DaemonSpec {
    let mut command = fixture_command(id, started.port(), stopped.port(), mode);
    command.extend(extra.iter().map(|arg| arg.to_string()));
    ServiceSpec::new(support::base_fields(id, command))
        .map(DaemonSpec::from)
        .expect("a valid service")
}

/// A `protocol: native` service has no shim between it and SCM: it uninstalls itself with `--no-stop` from its run, is
/// sent no STOP, and goes on to its own exit, which finishes the removal.
#[skuld::test]
fn a_native_service_that_uninstalls_itself_with_no_stop_goes_on_until_it_exits(#[fixture(scm_group)] _group: &Group) {
    // Declared first, so it goes last: the service is stopped before the directory its program writes in is removed.
    let dir = tempfile::tempdir().expect("tempdir");
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let (listener, stopped) = (ConnectBack::listen(), ConnectBack::listen());
    let after = dir.path().join("after");
    let spec = native_in_mode(
        &id,
        &listener,
        &stopped,
        "uninstall-self",
        &[env!("CARGO_BIN_EXE_goetia"), &after.display().to_string()],
    );
    let id = &spec.common().id;
    mgr.install(&spec, false).expect("install");
    mgr.start(id, Budget::DEFAULT).expect("start");

    let run = LeftRun::accept(&listener);

    assert_eq!(
        run.uninstall_code, "0",
        "the service's own uninstall failed: {}",
        run.uninstall_output
    );
    assert!(!run.process.has_exited(), "the run was not ended");
    let status = mgr.status(id).expect("SCM still has the service");
    assert_eq!(status.common().state, State::Running);
    assert_eq!(start_type_and_mark(id), (DISABLED, true));

    run.release_and_wait_for_its_exit();

    assert!(after.exists(), "the run went on after its uninstall returned");
    wait_for_record_gone(id.as_str());
}

/// A `protocol: native` service that answers its STOP with `uninstall --no-stop` of itself is not held up by the
/// `uninstall` that stops it. Both end, and the service is gone.
#[skuld::test]
fn a_native_service_can_uninstall_itself_with_no_stop_while_an_uninstall_stops_it(
    #[fixture(scm_group)] _group: &Group,
) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let (started, stopped) = (ConnectBack::listen(), ConnectBack::listen());
    let spec = native_in_mode(
        &id,
        &started,
        &stopped,
        "uninstall-on-stop",
        &[env!("CARGO_BIN_EXE_goetia")],
    );
    let id = &spec.common().id;
    mgr.install(&spec, false).expect("install");
    mgr.start(id, Budget::DEFAULT).expect("start");
    started.accept("the fixture to report SERVICE_RUNNING");

    mgr.uninstall(id, RunInFlight::Stop)
        .expect("the uninstall that stopped the service");

    // The service has stopped, so its program has reported.
    let report = stopped.accept_value("what the service's own uninstall did");
    assert_eq!(
        report.split('\n').nth(1),
        Some("0"),
        "the service's own uninstall failed: {report}"
    );
    wait_for_record_gone(id.as_str());
}

/// `restart: on-failure` does not bring back a service left running once it is killed.
#[skuld::test]
fn a_kill_of_a_service_left_running_ends_and_removes_it(#[fixture(scm_group)] _group: &Group) {
    let left = LeftService::new();

    left.mgr.kill(left.id()).expect("kill");

    left.assert_gone();
}

/// With no run in flight `--no-stop` is a plain `uninstall`.
#[skuld::test]
fn a_no_stop_uninstall_of_a_stopped_service_removes_it(#[fixture(scm_group)] _group: &Group) {
    let mgr = Scm::new();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = install_native(&mgr, &id);

    mgr.uninstall(&spec.common().id, RunInFlight::Leave)
        .expect("uninstall --no-stop");

    wait_for_record_gone(&id);
}
