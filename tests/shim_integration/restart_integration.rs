//! Restarts of `protocol: plain` daemons. The shim spawns the daemon once and reports its exit; SCM's
//! recovery actions (`restart-delay` is the action delay) start a new shim, which reads the
//! installed spec afresh. Every wait here is for a positive event: the daemon connecting back, or a
//! process exiting. Nothing proves that something did not happen by letting time pass.
//!
//! Not testable here: an incomplete stop (both kills refused). The refusal is a unit-test hook in
//! the shim, so `service_tests.rs` covers it.

use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use goetia::backend::scm::exit_status::{ERROR_SERVICE_SPECIFIC_ERROR, RecordedExit};
use goetia::decide::Outcome;
use goetia::manager::{Budget, Installed, RunInFlight, ServiceManager as _, Step};
use goetia::spec::{DaemonSpec, Restart, ServiceFields, ServiceSpec};
use goetia::testing::service_fields;
use windows_service::service::{ServiceExitCode, ServiceState};
use winreg::enums::{KEY_READ, KEY_WRITE};

use crate::common::{
    LogDir, ShimGuard, ShimProcess, UNIT_DIR_EXCLUSIVE, fixture_command, kill_process, manager, preshutdown_of,
    recorded_exit, scm_status, set_preshutdown, simple_spec,
};
use crate::simple::SCM_DENIAL;
use crate::support::registry::parameters_key;
use crate::support::{self, ConnectBack, Group, scm_group};

const ONE_SECOND: Option<Duration> = Some(Duration::from_secs(1));

/// A version no installed goetia will ever be, standing in for the one that registered a service
/// before this shim existed.
const EARLIER_VERSION: &str = "0.0.0";

fn on_failure(id: &str, command: Vec<String>, restart_delay: Option<Duration>, logs: &LogDir) -> DaemonSpec {
    ServiceSpec::new(ServiceFields {
        restart: Restart::OnFailure,
        restart_delay,
        ..service_fields(simple_spec(id, command, logs))
    })
    .map(DaemonSpec::from)
    .unwrap()
}

// SCM restarts ========================================================================================================

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_restart_after_an_update_runs_the_updated_spec(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);
    let old = ConnectBack::listen();
    let new = ConnectBack::listen();

    let before = on_failure(
        &id,
        fixture_command("report", &[&old.port().to_string()]),
        ONE_SECOND,
        &logs,
    );
    mgr.install(&before, false).expect("install");
    mgr.start(&before.common().id, Budget::DEFAULT).expect("start");
    let old_daemon = old.accept_line("the first daemon to report its pid");

    let after = on_failure(
        &id,
        fixture_command("report", &[&new.port().to_string()]),
        ONE_SECOND,
        &logs,
    );
    let outcome = mgr.install(&after, false).expect("re-install with a changed command");
    assert!(matches!(outcome, Outcome::Update { .. }), "{outcome:?}");

    // The old shim holds the old spec in memory. If it restarted the daemon itself, the daemon of
    // the old spec would come back and this connection would never arrive.
    kill_process(old_daemon.trim().parse().expect("the daemon reports its pid"));
    new.accept("the restarted daemon of the updated spec to report in");
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_killed_shim_is_restarted_by_scm(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);
    let reported = ConnectBack::listen();

    let spec = on_failure(
        &id,
        fixture_command("report", &[&reported.port().to_string()]),
        ONE_SECOND,
        &logs,
    );
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    reported.accept("the first daemon to report in");
    // Held for the rest of the test, so the new shim cannot be given the same pid.
    let first_shim = ShimProcess::attach(&id);

    // Killed from outside, so it reports nothing: SCM sees a crash.
    kill_process(first_shim.pid());
    reported.accept("a daemon restarted by SCM after its shim was killed");

    // Waits for the new shim's RUNNING: SCM reports a process id only then.
    let second_shim = ShimProcess::attach(&id);
    assert_ne!(second_shim.pid(), first_shim.pid());
}

/// A killed shim is a crash to SCM, which restarts the service whatever the shim reported. The
/// restarted service runs a new shim, so the daemon comes back as a different process.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_killed_on_failure_simple_daemon_comes_back_with_a_new_pid(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);
    let started = ConnectBack::listen();
    let spec = on_failure(
        &id,
        fixture_command("report", &[&started.port().to_string()]),
        ONE_SECOND,
        &logs,
    );
    mgr.install(&spec, false).expect("install");

    support::kill::a_killed_daemon_comes_back_with_a_new_pid(&mgr, &spec.common().id, &started);
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn on_failure_restarts_are_paced_new_shims(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);
    let reported = ConnectBack::listen();

    // No `restart-delay`: the end-to-end wiring of `generate::DEFAULT_RESTART_DELAY` (1s).
    let spec = on_failure(
        &id,
        fixture_command("exit-on-close", &[&reported.port().to_string(), "1"]),
        None,
        &logs,
    );
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");

    // Held until the end, so no shim can be given the pid of an earlier one.
    let mut shims: Vec<ShimProcess> = Vec::new();
    let mut released_at = None;
    let mut running = None;
    // The first run plus two restarts: a single recovery action repeats for every later failure.
    for _ in 0..3 {
        let stream = reported.accept_stream("the daemon to connect and wait for its release");
        if let Some(released_at) = released_at {
            let elapsed: Duration = Instant::now().duration_since(released_at);
            // A pacing floor with jitter allowed for (the delay is 1s), not a synchronization bound.
            assert!(
                elapsed >= Duration::from_millis(700),
                "restarted after only {elapsed:?}, faster than the 1s restart-delay default allows"
            );
        }
        let shim = ShimProcess::attach(&id);
        assert!(
            shims.iter().all(|earlier| earlier.pid() != shim.pid()),
            "shim {} hosted two runs; every restart must be a new shim process",
            shim.pid()
        );
        shims.push(shim);

        released_at = Some(Instant::now());
        // The last run stays up, so the test ends with a commanded stop rather than a pending restart.
        if shims.len() == 3 {
            running = Some(stream);
        }
    }

    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");
    drop(running);
}

/// A daemon that fails at once under `restart-delay: 0s` is `STOPPED`, `START_PENDING` or `RUNNING`
/// at any moment, so `uninstall` meets a restart SCM has queued or just begun. Whatever it meets, the
/// service must be `STOPPED` when it returns, and its record must go with nobody acting: a restart that
/// had begun must be stopped before the delete, or the delete would only mark it. SCM can remove the
/// record some milliseconds after the last handle closes (measured), so the test waits for that. It
/// holds no service handle across the `uninstall`, or the record would survive it.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn uninstall_leaves_no_restarted_daemon_behind(#[fixture(scm_group)] _group: &Group) {
    use windows_service::service::ServiceAccess;
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);
    let reported = ConnectBack::listen();

    let spec = on_failure(
        &id,
        fixture_command("exit", &[&reported.port().to_string(), "1"]),
        Some(Duration::ZERO),
        &logs,
    );
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    reported.accept("the daemon to have run");

    mgr.uninstall(&spec.common().id, RunInFlight::Stop).expect("uninstall");

    let scm = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).expect("connect to SCM");
    // Paced: each look opens a handle, which keeps the record while it is open.
    support::wait::until_paced(Duration::from_millis(50), || {
        let service = match scm.open_service(&id, ServiceAccess::QUERY_STATUS) {
            Ok(service) => service,
            Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => return true,
            Err(e) => panic!("opening the uninstalled service failed unexpectedly: {e:?}"),
        };
        let status = service.query_status().expect("query the service that is still there");
        assert_eq!(
            status.current_state,
            ServiceState::Stopped,
            "`uninstall` left the service running or starting: {status:?}"
        );
        false
    });
    // The record is gone, so no shim of this service (and no daemon under one) is running.
}

// What is reported ====================================================================================================

/// Runs `exit-on-close` under `restart: never` (so SCM does nothing after the report), lets the
/// daemon exit with `child_code`, and returns the exit codes SCM recorded once the shim is gone:
/// the `ServiceExitCode` view and both raw codes of `sc query`. The shim's process exit is checked
/// here for every caller: it is the daemon's code, which the shim also reported to SCM. The callers
/// pass 0, 3, 7, 0xC0000005 and 1003. The non-zero codes pin the shim's own exit path; the 0 caller
/// cannot tell a shim that reported Clean from one that recorded nothing, as both exit 0.
fn exit_records(child_code: i32) -> (ServiceExitCode, RecordedExit) {
    let reported = ConnectBack::listen();
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);

    let spec = simple_spec(
        &id,
        fixture_command(
            "exit-on-close",
            &[&reported.port().to_string(), &child_code.to_string()],
        ),
        &logs,
    );
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    let stream = reported.accept_stream("the fixture to connect and wait for the test to close its end");
    let shim = ShimProcess::attach(&id);

    drop(stream);
    let process_exit = shim.wait_for_exit();
    assert_eq!(
        process_exit, child_code as u32,
        "the shim's process exit code differs from the daemon's, which it reported to SCM"
    );

    let stopped = scm_status(&id);
    assert_eq!(stopped.current_state, ServiceState::Stopped, "{stopped:?}");
    (stopped.exit_code, recorded_exit(&id))
}

fn recorded_exit_code(child_code: i32) -> ServiceExitCode {
    exit_records(child_code).0
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_clean_daemon_exit_is_recorded_as_win32_zero(#[fixture(scm_group)] _group: &Group) {
    assert_eq!(recorded_exit_code(0), ServiceExitCode::Win32(0));
}

/// Any daemon exit code, including 3 and 7, is recorded as service-specific.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_daemon_exit_code_is_recorded_as_service_specific_whatever_its_value(#[fixture(scm_group)] _group: &Group) {
    assert_eq!(recorded_exit_code(3), ServiceExitCode::ServiceSpecific(3));
    assert_eq!(recorded_exit_code(7), ServiceExitCode::ServiceSpecific(7));
}

/// A daemon's code is service-specific whatever its value: an NTSTATUS with the high bit set round
/// trips, and 1003 from a daemon is `(1066, 1003)`, never the incomplete-stop pair `(0, 1003)`.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_daemon_exit_code_round_trips_through_the_recorded_pair(#[fixture(scm_group)] _group: &Group) {
    for code in [0xC000_0005_u32 as i32, 1003] {
        let (_, recorded) = exit_records(code);

        assert_eq!(
            recorded,
            RecordedExit {
                win32: ERROR_SERVICE_SPECIFIC_ERROR,
                specific: code as u32
            },
            "daemon exit {code}"
        );
    }
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_daemon_that_cannot_be_spawned_fails_start_under_every_policy(#[fixture(scm_group)] _group: &Group) {
    let missing = vec![r"C:\goetia-test-no-such-dir\no-such-binary.exe".to_string()];
    // A restart delay that cannot elapse during the test, so the record read below is the first
    // failure's and not a restarted run's.
    let hour = Some(Duration::from_secs(3600));
    let logs = LogDir::new();
    let mgr = manager();

    for (restart, restart_delay) in [(Restart::Never, None), (Restart::OnFailure, hour)] {
        let id = support::random_test_id();
        let _guard = ShimGuard::new(&id);
        let spec = ServiceSpec::new(ServiceFields {
            restart,
            restart_delay,
            ..service_fields(simple_spec(&id, missing.clone(), &logs))
        })
        .map(DaemonSpec::from)
        .unwrap();
        mgr.install(&spec, false).expect("install");

        let err = mgr
            .start(&spec.common().id, Budget::DEFAULT)
            .expect_err("a daemon that cannot be spawned must fail the start");
        assert!(err.report().to_string().contains("failed start"), "{restart:?}: {err}");

        let status = scm_status(&id);
        assert_eq!(status.current_state, ServiceState::Stopped, "{restart:?}: {status:?}");
        match status.exit_code {
            ServiceExitCode::Win32(code) => assert!(
                code != 0 && code != ERROR_SERVICE_SPECIFIC_ERROR,
                "{restart:?}: a failed spawn must be a non-zero Win32 code that is not 1066, got {code}: {status:?}"
            ),
            other => panic!("{restart:?}: a failed spawn is a shim failure, a Win32 code; got {other:?}"),
        }

        // The shim sets the daemon's log and `build_command` opens it before the spawn, so the
        // spawn failure is in it by the time SCM reports `STOPPED`. A restarting policy may add more.
        let log = std::fs::read_to_string(logs.path_for(&id)).expect("read the daemon's log");
        let line = format!("goetia-shim[{id}]: spawn ");
        assert!(
            log.lines().any(|l| l.starts_with(&line)),
            "{restart:?}: no spawn failure in:\n{log}"
        );
    }
}

/// `start` confirms that the shim launched the daemon, so a daemon that exits at once is a started
/// service whether the wait sees `RUNNING` or the `STOPPED` after it.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn start_confirms_the_launch_of_a_daemon_that_exits_at_once(#[fixture(scm_group)] _group: &Group) {
    // A delay that cannot elapse during the test, so `on-failure` does not restart the daemon.
    let hour = Some(Duration::from_secs(3600));
    let logs = LogDir::new();
    let mgr = manager();

    for (restart, code) in [(Restart::Never, 7), (Restart::OnFailure, 7), (Restart::Never, 0)] {
        let id = support::random_test_id();
        let _guard = ShimGuard::new(&id);
        let reported = ConnectBack::listen();
        let spec = ServiceSpec::new(ServiceFields {
            restart,
            restart_delay: hour,
            ..service_fields(simple_spec(
                &id,
                fixture_command("exit", &[&reported.port().to_string(), &code.to_string()]),
                &logs,
            ))
        })
        .map(DaemonSpec::from)
        .unwrap();
        mgr.install(&spec, false).expect("install");

        mgr.start(&spec.common().id, Budget::DEFAULT)
            .unwrap_or_else(|e| panic!("{restart:?}, exit {code}: a launched daemon must make start succeed: {e}"));
        reported.accept("the daemon to have run");
    }
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_commanded_stop_reports_win32_zero(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);
    let reported = ConnectBack::listen();

    // `on-failure`, so a stop wrongly reported as a failure would also queue a restart.
    let spec = on_failure(
        &id,
        fixture_command("report", &[&reported.port().to_string()]),
        ONE_SECOND,
        &logs,
    );
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    reported.accept("the daemon to report in");

    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");

    let stopped = scm_status(&id);
    assert_eq!(stopped.current_state, ServiceState::Stopped, "{stopped:?}");
    assert_eq!(stopped.exit_code, ServiceExitCode::Win32(0), "{stopped:?}");
    // Win32 0 alone would also be an incomplete stop, which adds service-specific 1003.
    assert_eq!(
        recorded_exit(&id),
        RecordedExit { win32: 0, specific: 0 },
        "{stopped:?}"
    );
}

// Services registered by an earlier version ===========================================================================

/// Replaces `from` with `to` in the blob JSON under `Parameters\Spec`, which must hold `from`.
fn replace_in_blob(id: &str, from: &str, to: &str) {
    let key = parameters_key(id, KEY_READ | KEY_WRITE);
    let encoded: String = key.get_value("Spec").expect("read Spec");
    let json = String::from_utf8(BASE64.decode(encoded).expect("Spec is base64")).expect("Spec is UTF-8 JSON");
    assert!(json.contains(from), "no {from} in the blob: {json}");
    key.set_value("Spec", &BASE64.encode(json.replace(from, to)))
        .expect("write Spec");
}

/// Makes the installed service look as an earlier goetia left it: that version in `Parameters` and
/// in the blob, and no recovery actions (the earlier shim did every restart itself).
fn register_as_earlier_version(id: &str, current_version: &str) {
    replace_in_blob(
        id,
        &format!(r#""version":"{current_version}""#),
        &format!(r#""version":"{EARLIER_VERSION}""#),
    );
    parameters_key(id, KEY_READ | KEY_WRITE)
        .set_value("Version", &EARLIER_VERSION.to_string())
        .expect("write Version");

    support::cmd::run("sc.exe", &["failureflag", id, "0"]).expect_ok();
    support::cmd::run("sc.exe", &["failure", id, "reset=", "0", "actions=", ""]).expect_ok();
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_new_shim_runs_a_service_registered_by_an_earlier_version(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);
    let reported = ConnectBack::listen();

    let spec = on_failure(
        &id,
        fixture_command("report", &[&reported.port().to_string()]),
        ONE_SECOND,
        &logs,
    );
    mgr.install(&spec, false).expect("install");
    register_as_earlier_version(&id, goetia::version());

    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    reported.accept("the daemon of a service registered by an earlier version to report in");

    // The shim logs the notice, once it has read the spec, into the daemon's log and before it
    // spawns the daemon, so it is there by now.
    let logged = std::fs::read_to_string(logs.path_for(&id)).expect("read the daemon's log");
    let prefix = format!("goetia-shim[{id}]: ");
    assert!(
        logged.lines().any(|line| {
            line.starts_with(&prefix)
                && line.contains(&format!("registered by goetia {EARLIER_VERSION}"))
                && line.contains("goetia daemon install")
        }),
        "the shim did not log the version-skew notice into the daemon's log:\n{logged}"
    );

    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");
}

/// A service whose blob says `restart: always` must stay operable, because the verbs that act on a
/// service do not regenerate from its blob and the scm generator refuses `always`: started,
/// restarted, stopped and uninstalled. What does regenerate (`install`, `status`, `list`) reports it
/// as unusable, since a service that cannot be regenerated cannot be compared or vouched for.
#[skuld::test(labels = [SCM_DENIAL, UNIT_DIR_EXCLUSIVE], serial = SCM_DENIAL)]
fn a_service_whose_blob_says_always_can_still_be_started_stopped_and_uninstalled(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);
    let reported = ConnectBack::listen();

    let spec = on_failure(
        &id,
        fixture_command("report", &[&reported.port().to_string()]),
        ONE_SECOND,
        &logs,
    );
    mgr.install(&spec, false).expect("install");
    replace_in_blob(&id, r#""restart":"on-failure""#, r#""restart":"always""#);

    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    reported.accept("the daemon of a service whose blob says always to report in");

    let status = mgr
        .status(&spec.common().id)
        .expect_err("status regenerates the spec, which scm refuses");
    assert!(
        matches!(&status, goetia::Error::Step { .. }) && status.report().to_string().contains("restart: always"),
        "{status:?}"
    );
    let listed = mgr.list().expect("list");
    let entry = listed.iter().find(|entry| match entry {
        Installed::Ours { spec: s, .. } => s.common().id == spec.common().id,
        Installed::OursUnusable { name, .. } => name == &id,
        Installed::Undetermined { name, .. } => name.as_deref() == Some(id.as_str()),
    });
    assert!(
        matches!(
            entry,
            Some(entry @ Installed::OursUnusable { .. })
                if entry.unusable_reason().is_some_and(|reason| {
                    reason.contains("cannot be regenerated") && reason.contains("restart: always")
                })
        ),
        "`list` must report the service as unusable, not vouch for it: {listed:?}"
    );

    // The same steps `daemon restart` runs.
    let mut sequence = mgr
        .prepare(&[Step::Stop, Step::Start], Budget::DEFAULT)
        .expect("prepare a restart");
    sequence
        .stop(&spec.common().id, Some(Budget::DEFAULT))
        .expect("stop for the restart");
    sequence
        .start(&spec.common().id, Budget::DEFAULT)
        .expect("start for the restart");
    reported.accept("the daemon of the restarted service to report in");

    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");
    mgr.uninstall(&spec.common().id, RunInFlight::Stop).expect("uninstall");

    let query = support::cmd::run("sc.exe", &["query", &id]);
    assert_eq!(query.code, Some(1060), "the service should no longer exist:\n{query}");
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn reinstalling_an_earlier_version_simple_service_applies_the_recovery_actions(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);

    let spec = on_failure(&id, fixture_command("report", &["1"]), ONE_SECOND, &logs);
    mgr.install(&spec, false).expect("install");
    register_as_earlier_version(&id, goetia::version());

    let outcome = mgr
        .install(&spec, false)
        .expect("re-install over the earlier registration");
    assert_eq!(
        outcome,
        Outcome::Stale {
            from_version: EARLIER_VERSION.to_string()
        },
        "the missing recovery actions must read as a version refresh, not as a hand-edit"
    );

    // `render` includes the recovery actions, so an `UpToDate` here is the read-back proving they
    // were written.
    let again = mgr.install(&spec, false).expect("install again");
    assert_eq!(again, Outcome::UpToDate);
}

/// A service installed before the pre-shutdown time was part of the registration reads Windows' default, 10 s: the
/// next `install` brings it up to date, as a version refresh and not as a hand-edit.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn reinstalling_an_earlier_version_simple_service_sets_its_preshutdown_time(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let mgr = manager();
    let _guard = ShimGuard::new(&id);

    let spec = on_failure(&id, fixture_command("report", &["1"]), ONE_SECOND, &logs);
    mgr.install(&spec, false).expect("install");
    set_preshutdown(&id, Duration::from_secs(10));
    register_as_earlier_version(&id, goetia::version());
    assert_eq!(preshutdown_of(&id), Duration::from_secs(10));

    let outcome = mgr
        .install(&spec, false)
        .expect("re-install over the earlier registration");
    assert_eq!(
        outcome,
        Outcome::Stale {
            from_version: EARLIER_VERSION.to_string()
        }
    );
    assert_eq!(
        preshutdown_of(&id),
        Duration::from_secs(40),
        "the default stop action's `timeout` and the teardown's 10 s"
    );
    assert_eq!(mgr.install(&spec, false).expect("install again"), Outcome::UpToDate);
}
