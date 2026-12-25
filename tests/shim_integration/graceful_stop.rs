//! A `protocol: plain` service's stop asks the daemon to exit first, through the real SCM and the real shim: the
//! shim sends the console event its `send-signal` names, waits for the daemon's whole tree up to `timeout`, and only
//! then ends what is left.
//!
//! The daemon is `fixture`'s `catch` mode: it records the events it receives in a file and exits 0 on the one
//! it is told to exit on. A record that shows the event *and* the daemon's own exit is what says the daemon was
//! asked and answered, which a stop that ended it at once never produces. For `wm-close` it is `window`'s, whose
//! record shows the `WM_CLOSE`s its window was posted.

use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use goetia::backend::scm::exit_status::{RecordedExit, SHIM_REFUSED};
use goetia::backend::scm::manager::Scm;
use goetia::backend::scm::wait::StopSeen;
use goetia::manager::{Budget, RunInFlight, ServiceManager as _};
use goetia::shim::{CheckPermissions, StandaloneShim};
use goetia::spec::{StopAction, StopSignal, User};
use windows_service::service::ServiceState;

use crate::common::{
    LogDir, ShimGuard, UNIT_DIR_EXCLUSIVE, embedded_manager, fixture_command_with_exe, manager, recorded_exit,
    scm_status, simple_spec,
};
use crate::fixture::{HOST, started_marker};
use crate::provision::default_folder;
use crate::support::windows_tasks::ProcessHandle;
use crate::support::{self, ConnectBack, Group, LocalUserGuard, RecordingPrompt, WorldReadableExe, scm_group};

/// How the stop is issued.
#[derive(Clone, Copy, Debug)]
enum StopBy {
    /// `goetia daemon stop`: the library call it makes, with the budget the spec gives it.
    Goetia,
    /// `sc stop`: SCM's own control, which is what the Services snap-in and `net stop` send.
    Sc,
}

/// The daemon's signal and timeout, and what `catch` does.
#[derive(Clone, Copy)]
struct Setup {
    signal: StopSignal,
    timeout: Option<Duration>,
    /// What the daemon exits on: `ctrl-c`, `ctrl-break` or `none`.
    exit_on: &'static str,
    launcher: bool,
    /// Stop as soon as `start` returns, without waiting for the daemon to report in.
    stop_at_once: bool,
}

impl Setup {
    /// A daemon that exits on the event `signal` sends, with the default `timeout`.
    fn asked_by(signal: StopSignal) -> Setup {
        Setup {
            signal,
            timeout: Some(Duration::from_secs(30)),
            exit_on: event_of(signal),
            launcher: false,
            stop_at_once: false,
        }
    }
}

/// The event `signal` sends on Windows, as `catch` names the one to exit on.
fn event_of(signal: StopSignal) -> &'static str {
    match signal {
        StopSignal::Terminate | StopSignal::Interrupt | StopSignal::CtrlC => "ctrl-c",
        StopSignal::Quit | StopSignal::CtrlBreak => "ctrl-break",
        other => panic!("`{other}` sends no console event"),
    }
}

/// The record's name for `exit_on`'s event.
fn event_line(exit_on: &str) -> &'static str {
    match exit_on {
        "ctrl-c" => "CTRL_C",
        "ctrl-break" => "CTRL_BREAK",
        other => panic!("`{other}` is not an event"),
    }
}

/// The shim's log's name for `exit_on`'s event.
fn event_name(exit_on: &str) -> &'static str {
    match exit_on {
        "ctrl-c" => "Ctrl+C",
        "ctrl-break" => "Ctrl+Break",
        other => panic!("`{other}` is not an event"),
    }
}

/// What the daemon runs.
enum Program {
    /// `catch` of this executable: the test binary, or a copy of it that an account can execute.
    Catcher(String),
    /// A `window` daemon of this executable, in this mode.
    Window(String, &'static str),
    /// This command, which reports nothing to the test: only for a [`Setup::stop_at_once`].
    Other(Vec<String>),
}

/// One service to install, start and stop.
struct Run<'a> {
    mgr: &'a Scm,
    how: StopBy,
    setup: Setup,
    logs: LogDir,
    id: String,
    program: Program,
    user: User,
}

/// A stopped service and what it left, held so that its cleanup runs after the test has read it: the guard
/// first, the directory it logs to after, which is the order they drop in.
struct Stopped {
    _guard: ShimGuard,
    logs: LogDir,
    id: String,
    /// The fixtures that reported in, opened before the stop was issued.
    daemons: Vec<ProcessHandle>,
    stop_took: Duration,
    /// When the stop was issued, to read the record's timestamps against.
    issued: SystemTime,
}

impl Stopped {
    fn record_path(&self) -> PathBuf {
        self.logs.path().join("record.txt")
    }

    /// The record, line by line: empty if the daemon never wrote one.
    fn record(&self) -> Vec<String> {
        match std::fs::read_to_string(self.record_path()) {
            Ok(text) => text.lines().map(str::to_string).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => panic!("read the record {}: {e}", self.record_path().display()),
        }
    }

    /// The milliseconds from the stop being issued to the first event a `catch` process received, if one did.
    fn stop_to_event(&self) -> Option<i128> {
        let issued = self
            .issued
            .duration_since(UNIX_EPOCH)
            .expect("the clock is after 1970")
            .as_micros() as i128;
        self.record().iter().find_map(|line| {
            let at = line.split_once("at_us=")?.1.trim().parse::<i128>().ok()?;
            Some((at - issued) / 1000)
        })
    }

    /// Logs the timing, and writes it to the probe results as `name`.
    fn log_timing(&self, name: &str) {
        let line = format!(
            "{name}: stop to event {} ms, stop returned after {} ms\n",
            self.stop_to_event().map_or("(none)".to_string(), |ms| ms.to_string()),
            self.stop_took.as_millis()
        );
        support::record_probe(&format!("graceful-stop-{name}"), &line);
    }

    /// The service stopped cleanly, which is the record SCM does not restart from, and the daemons exited. The
    /// teardown does not drain, so `STOPPED` can come before a daemon has finished exiting: each one's exit is
    /// waited for on the handle opened before the stop.
    fn assert_clean_and_gone(&self) {
        let status = scm_status(&self.id);
        assert_eq!(status.current_state, ServiceState::Stopped, "{status:?}");
        assert_eq!(
            recorded_exit(&self.id),
            RecordedExit { win32: 0, specific: 0 },
            "{status:?}"
        );
        for daemon in &self.daemons {
            daemon.wait_for_exit();
        }
    }
}

/// A `protocol: plain` service run by `run.mgr`, started and stopped as `run` says. Each wait here ends on a
/// real event: the daemon reporting in (a failure bound in `ConnectBack`'s message), the notification that
/// the service stopped.
fn run_to_stop(run: Run) -> Stopped {
    let Run {
        mgr,
        how,
        setup,
        logs,
        id,
        program,
        user,
    } = run;
    let guard = ShimGuard::new(&id);
    let reported = ConnectBack::listen();
    let record = logs.path().join("record.txt");
    let command = match program {
        Program::Catcher(exe) => {
            let port = reported.port().to_string();
            let mut args = vec![&port, record.to_str().expect("a UTF-8 path"), setup.exit_on];
            if setup.launcher {
                args.push("launcher");
            }
            fixture_command_with_exe(&exe, "catch", &args)
        }
        Program::Window(exe, mode) => {
            let port = reported.port().to_string();
            let mut args = vec![&port, record.to_str().expect("a UTF-8 path"), mode];
            if setup.launcher {
                args.push("launcher");
            }
            fixture_command_with_exe(&exe, "window", &args)
        }
        Program::Other(command) => {
            assert!(setup.stop_at_once, "{command:?} does not report in");
            command
        }
    };
    let spec = support::run_as(
        support::stopping_by(
            simple_spec(&id, command.clone(), &logs),
            command,
            StopAction {
                send_signal: setup.signal,
                timeout: setup.timeout,
            },
        ),
        user,
    );
    mgr.install(&spec, false)
        .unwrap_or_else(|e| panic!("install: {}", e.report()));
    let goetia_id = spec.common().id.clone();
    // Unbounded: a first logon under a new account builds a profile, which outruns any fixed number.
    mgr.start(&goetia_id, Budget::Unbounded)
        .unwrap_or_else(|e| panic!("start: {}", e.report()));
    let mut daemons = Vec::new();
    if !setup.stop_at_once {
        let pid = reported.accept_line("the daemon to install its handler and report in");
        daemons.push(ProcessHandle::open(
            pid.trim().parse().expect("the daemon reports its pid"),
        ));
    }

    let mut actor = match how {
        StopBy::Sc => Some(support::scm_wait::open(&id)),
        StopBy::Goetia => None,
    };
    let issued = SystemTime::now();
    let started = Instant::now();
    match how {
        StopBy::Goetia => mgr
            .stop(&goetia_id, None)
            .unwrap_or_else(|e| panic!("stop: {}", e.report())),
        StopBy::Sc => {
            support::cmd::run("sc.exe", &["stop", &id]).expect_ok();
            let actor = actor.as_mut().expect("opened above");
            support::scm_wait::wait_for_stopped(actor, &id, StopSeen::Requested);
        }
    }
    let stop_took = started.elapsed();
    Stopped {
        _guard: guard,
        logs,
        id,
        daemons,
        stop_took,
        issued,
    }
}

/// [`run_to_stop`] for a daemon the stock shim runs as LocalSystem, from this test binary.
fn stop_the_catcher(how: StopBy, setup: Setup) -> Stopped {
    run_to_stop(Run {
        mgr: &manager(),
        how,
        setup,
        logs: LogDir::new(),
        id: support::random_test_id(),
        program: Program::Catcher(support::current_exe_str()),
        user: User::Root,
    })
}

fn assert_asked_and_answered(stopped: &Stopped, exit_on: &str) {
    let record = stopped.record();
    let event = format!("daemon: event={}", event_line(exit_on));
    assert!(
        record.iter().any(|line| line.starts_with(&event)),
        "the daemon was not sent {}: {record:?}",
        event_line(exit_on)
    );
    assert_eq!(
        record.last().map(String::as_str),
        Some("daemon: exiting by the event"),
        "the daemon did not exit by the event: {record:?}"
    );
}

/// [`assert_asked_and_answered`] for a stop that may reach the daemon before its `main` has installed the handler,
/// which Windows' own handler then ends with no record. An empty record is possible for that reason, and only the
/// shim's own log tells a daemon that was asked from one that the teardown ended unasked. The lines it reads are
/// written by `ask_and_wait` (`stop_bus.rs`):
/// - "asking the daemon to exit with `event`" is written before the first ask, so by itself it proves nothing was
///   sent. With an empty record the stop must also have written a line that ends an asked stop: the tree exited within
///   the wait, the daemon exited before it could be asked, or the warning that the event may have been sent;
/// - the two lines that end a daemon unasked ("the stop could not ask", "without being asked") are never allowed.
fn assert_asked_not_killed(stopped: &Stopped, exit_on: &str) {
    let record_is_empty = stopped.record().is_empty();
    if !record_is_empty {
        assert_asked_and_answered(stopped, exit_on);
    }
    let log_path = stopped.logs.path_for(&stopped.id);
    let log = std::fs::read_to_string(&log_path)
        .unwrap_or_else(|e| panic!("read the daemon's log {}: {e}", log_path.display()));
    let prefix = format!("goetia-shim[{}]: ", stopped.id);
    let event = event_name(exit_on);
    let ours = || log.lines().filter(|line| line.starts_with(&prefix));
    let unasked = ours().any(|line| line.contains("the stop could not ask") || line.contains("without being asked"));
    assert!(
        !unasked,
        "the teardown ended the daemon without asking it:
{log}"
    );
    let asking = ours().any(|line| line.starts_with(&format!("{prefix}asking the daemon to exit with {event}")));
    let may_have_sent = ours().any(|line| line.starts_with(&format!("{prefix}the stop may have sent {event} ")));
    assert!(
        asking || may_have_sent,
        "the shim's log has no line for the ask of {event}:
{log}"
    );
    // Not "the daemon exited before it could be asked": that line says no ask was sent.
    let closed = ours().any(|line| line == format!("{prefix}the daemon and what it started exited within the wait"));
    assert!(
        !record_is_empty || closed || may_have_sent,
        "the record is empty and the shim's log has no line that ends an asked stop:
{log}"
    );
}

// The signals ---------------------------------------------------------------------------------------------------------

/// `goetia daemon stop` asks the daemon with the event its `send-signal` names: Ctrl+C for `terminate`,
/// `interrupt` and `ctrl-c`, Ctrl+Break for `quit` and `ctrl-break`. The daemon exits by itself, well before
/// its `timeout`, and the stop is the clean one SCM does not restart from.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_goetia_stop_asks_the_daemon_with_the_event_of_each_signal(#[fixture(scm_group)] _group: &Group) {
    for signal in [
        StopSignal::Terminate,
        StopSignal::Interrupt,
        StopSignal::CtrlC,
        StopSignal::Quit,
        StopSignal::CtrlBreak,
    ] {
        let setup = Setup::asked_by(signal);

        let stopped = stop_the_catcher(StopBy::Goetia, setup);

        assert_asked_and_answered(&stopped, setup.exit_on);
        assert!(
            stopped.stop_took < setup.timeout.expect("a timeout"),
            "{signal}: the stop took {:?}, which is its timeout: the daemon was ended, not asked",
            stopped.stop_took
        );
        stopped.assert_clean_and_gone();
        stopped.log_timing(&format!("goetia-stop-{signal}"));
    }
}

/// `sc stop` is the same stop: SCM's control reaches the shim as the same `STOP`.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn an_sc_stop_asks_the_daemon_with_ctrl_c_and_ctrl_break(#[fixture(scm_group)] _group: &Group) {
    for signal in [StopSignal::CtrlC, StopSignal::CtrlBreak] {
        let setup = Setup::asked_by(signal);

        let stopped = stop_the_catcher(StopBy::Sc, setup);

        assert_asked_and_answered(&stopped, setup.exit_on);
        stopped.assert_clean_and_gone();
        stopped.log_timing(&format!("sc-stop-{signal}"));
    }
}

/// A daemon that ignores the event is ended when its `timeout` is over, and not before.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_daemon_that_ignores_the_event_is_ended_when_its_timeout_is_over(#[fixture(scm_group)] _group: &Group) {
    let timeout = Duration::from_secs(3);
    let setup = Setup {
        timeout: Some(timeout),
        exit_on: "none",
        ..Setup::asked_by(StopSignal::CtrlC)
    };

    let stopped = stop_the_catcher(StopBy::Goetia, setup);

    let record = stopped.record();
    assert!(
        record.iter().any(|line| line.starts_with("daemon: event=CTRL_C")),
        "the daemon was not asked: {record:?}"
    );
    assert!(
        !record.iter().any(|line| line.contains("exiting")),
        "the daemon was to ignore the event: {record:?}"
    );
    assert!(
        stopped.stop_took >= timeout,
        "the daemon was ended after {:?}, before its timeout of {timeout:?}",
        stopped.stop_took
    );
    stopped.assert_clean_and_gone();
    stopped.log_timing("goetia-stop-ignored");
}

/// `send-signal: kill` asks nothing and waits for nothing: the daemon is sent no event.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn send_signal_kill_ends_the_daemon_at_once(#[fixture(scm_group)] _group: &Group) {
    let setup = Setup {
        signal: StopSignal::Kill,
        timeout: None,
        exit_on: "ctrl-c",
        launcher: false,
        stop_at_once: false,
    };

    let stopped = stop_the_catcher(StopBy::Goetia, setup);

    assert_eq!(
        stopped.record(),
        Vec::<String>::new(),
        "a `kill` sent the daemon an event"
    );
    stopped.assert_clean_and_gone();
}

/// A stop issued as soon as `start` returns reaches a daemon that has no console yet, so the first ask is
/// refused (nothing sent) and asked again: the daemon is still asked, and ends by itself, and not at its
/// `timeout`, which is what a stop that asked once would wait for. The event can reach the daemon before its
/// handler is installed, so the record is read by [`assert_asked_not_killed`].
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_stop_right_after_the_start_still_asks_the_daemon(#[fixture(scm_group)] _group: &Group) {
    let timeout = Duration::from_secs(20);
    let setup = Setup {
        timeout: Some(timeout),
        stop_at_once: true,
        ..Setup::asked_by(StopSignal::CtrlC)
    };

    let stopped = stop_the_catcher(StopBy::Goetia, setup);

    assert_asked_not_killed(&stopped, setup.exit_on);
    assert!(
        stopped.stop_took < timeout,
        "the stop took {:?}, which is its timeout: the daemon was never asked",
        stopped.stop_took
    );
    let status = scm_status(&stopped.id);
    assert_eq!(status.current_state, ServiceState::Stopped, "{status:?}");
    assert_eq!(recorded_exit(&stopped.id), RecordedExit { win32: 0, specific: 0 });
    stopped.log_timing("goetia-stop-right-after-start");
}

/// The same stop of a 32-bit daemon: cosca cannot read whether one has finished starting, so an ask before it has its
/// console is not told apart from one of a program that never has a console, and is made again all the same. `ping`
/// exits on Ctrl+C by itself. Which answer the first ask gets differs from run to run, and the daemon is asked either way.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_stop_right_after_the_start_still_asks_a_32_bit_daemon(#[fixture(scm_group)] _group: &Group) {
    let timeout = Duration::from_secs(20);
    let setup = Setup {
        timeout: Some(timeout),
        stop_at_once: true,
        ..Setup::asked_by(StopSignal::CtrlC)
    };
    let windows = std::env::var("SystemRoot").expect("SystemRoot");
    let ping = [&format!(r"{windows}\SysWOW64\PING.EXE"), "-t", "127.0.0.1"].map(str::to_string);

    let stopped = run_to_stop(Run {
        mgr: &manager(),
        how: StopBy::Goetia,
        setup,
        logs: LogDir::new(),
        id: support::random_test_id(),
        program: Program::Other(ping.to_vec()),
        user: User::Root,
    });

    assert_asked_not_killed(&stopped, setup.exit_on);
    assert!(
        stopped.stop_took < timeout,
        "the stop took {:?}, which is its timeout: the daemon was never asked",
        stopped.stop_took
    );
    stopped.assert_clean_and_gone();
    stopped.log_timing("goetia-stop-32-bit-right-after-start");
}

/// A GUI program has no console to be sent the event on: it is ended at once, not at its `timeout`, and the log says
/// that it was not asked.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_gui_program_is_ended_at_once_without_being_asked(#[fixture(scm_group)] _group: &Group) {
    let setup = Setup::asked_by(StopSignal::CtrlC);
    let id = support::random_test_id();
    // Held until the service has stopped: the service runs it.
    let exe = WorldReadableExe::new(&id);
    make_gui(Path::new(&exe.path_str()));

    let stopped = run_to_stop(Run {
        mgr: &manager(),
        how: StopBy::Goetia,
        setup,
        logs: LogDir::new(),
        program: Program::Catcher(exe.path_str()),
        user: User::Root,
        id,
    });

    assert_eq!(
        stopped.record(),
        Vec::<String>::new(),
        "a program with no console got an event"
    );
    let log = std::fs::read_to_string(stopped.logs.path_for(&stopped.id)).expect("read the daemon's log");
    let unasked = format!(
        "goetia-shim[{}]: the stop could not ask the daemon to exit: ",
        stopped.id
    );
    assert!(
        log.lines().any(|line| line.starts_with(&unasked)),
        "the log does not say that the daemon was not asked:\n{log}"
    );
    assert!(
        stopped.stop_took < setup.timeout.expect("a timeout"),
        "the stop took {:?}, which is its timeout",
        stopped.stop_took
    );
    stopped.assert_clean_and_gone();
    stopped.log_timing("goetia-stop-gui");
}

/// cosca cannot read whether a 32-bit program has finished starting, so one that never has a console is asked again
/// until its `timeout` is over. `ping` runs until it is ended.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_32_bit_program_with_no_console_is_asked_again_until_its_timeout_is_over(#[fixture(scm_group)] _group: &Group) {
    let timeout = Duration::from_secs(3);
    let setup = Setup {
        timeout: Some(timeout),
        stop_at_once: true,
        ..Setup::asked_by(StopSignal::CtrlC)
    };
    let id = support::random_test_id();
    let windows = std::env::var("SystemRoot").expect("SystemRoot");
    // Held until the service has stopped: the service runs it.
    let exe = WorldReadableExe::of(Path::new(&format!(r"{windows}\SysWOW64\PING.EXE")), &id);
    make_gui(Path::new(&exe.path_str()));

    let stopped = run_to_stop(Run {
        mgr: &manager(),
        how: StopBy::Goetia,
        setup,
        logs: LogDir::new(),
        program: Program::Other([&exe.path_str(), "-t", "127.0.0.1"].map(str::to_string).to_vec()),
        user: User::Root,
        id,
    });

    let log = std::fs::read_to_string(stopped.logs.path_for(&stopped.id)).expect("read the daemon's log");
    let told = |line: &str| {
        let line = format!("goetia-shim[{}]: {line}", stopped.id);
        log.lines().any(|l| l.starts_with(&line))
    };
    // An answer that is not worth asking again on: the daemon is ended at once.
    assert!(!told("the stop could not ask the daemon to exit: "), "{log}");
    // An ask that the end of the `timeout` cuts is told as one that may have been sent.
    assert!(
        told("the daemon was never asked to exit: ") || told("the stop may have sent Ctrl+C "),
        "{log}"
    );
    assert!(
        stopped.stop_took >= timeout,
        "the daemon was ended after {:?}, before its timeout of {timeout:?}",
        stopped.stop_took
    );
    stopped.assert_clean_and_gone();
    stopped.log_timing("goetia-stop-32-bit-gui");
}

/// Makes the program at `path` a GUI one: the `Subsystem` field of its PE header, which is all that tells the two apart.
fn make_gui(path: &Path) {
    const CONSOLE: u8 = 3;
    const GUI: u8 = 2;
    let mut image = std::fs::read(path).expect("read the program");
    let pe = u32::from_le_bytes(image[0x3c..0x40].try_into().expect("four bytes")) as usize;
    assert_eq!(&image[pe..pe + 4], b"PE\0\0", "{} has no PE header", path.display());
    // The signature (4 bytes), the file header (20), then 68 bytes into the optional header.
    let subsystem = &mut image[pe + 92];
    assert_eq!(*subsystem, CONSOLE);
    *subsystem = GUI;
    std::fs::write(path, image).expect("write the program");
}

/// A launcher exits at the event while its worker, which got the event too, takes 600 ms to shut down: the
/// stop waits for the worker, whose record shows it finished, and does not end it at the launcher's exit.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn the_worker_of_a_launcher_that_exits_late_is_given_the_timeout(#[fixture(scm_group)] _group: &Group) {
    let setup = Setup {
        launcher: true,
        ..Setup::asked_by(StopSignal::CtrlC)
    };

    let stopped = stop_the_catcher(StopBy::Goetia, setup);

    let record = stopped.record();
    assert!(
        record.iter().any(|line| line == "launcher: exiting by the event"),
        "the launcher did not exit by the event: {record:?}"
    );
    assert!(
        record.iter().any(|line| line == "worker: exiting by the event"),
        "the worker was ended before it finished its shutdown: {record:?}"
    );
    stopped.assert_clean_and_gone();
    stopped.log_timing("goetia-stop-launcher");
}

// `wm-close` ----------------------------------------------------------------------------------------------------------

/// Stops a daemon by `wm-close`, run as LocalSystem and as a local user, and hands `check` each stopped service with the
/// lines the shim logged for it, without their prefix. `name` names the timing it records. `program` is given a copy of
/// this binary that both can run.
fn stop_by_wm_close(
    name: &str,
    timeout: Duration,
    launcher: bool,
    program: impl Fn(String) -> Program,
    check: impl Fn(&Stopped, &[String]),
) {
    let (_folder, _folder_guard) = default_folder();
    let user = LocalUserGuard::create_random();
    let mgr = embedded_manager(None, CheckPermissions::Enable)
        .with_password_prompt(RecordingPrompt::new(&Default::default()));
    for (label, account) in [
        ("local-system", User::Root),
        ("local-user", User::Name(user.name().to_string())),
    ] {
        let id = support::random_test_id();
        // Held until the service has stopped: the account cannot run the build tree's binary.
        let exe = WorldReadableExe::new(&id);
        let stopped = run_to_stop(Run {
            mgr: &mgr,
            how: StopBy::Goetia,
            setup: Setup {
                signal: StopSignal::WmClose,
                timeout: Some(timeout),
                exit_on: "none",
                launcher,
                stop_at_once: false,
            },
            logs: match &account {
                User::Name(name) => LogDir::for_account(name),
                _ => LogDir::new(),
            },
            program: program(exe.path_str()),
            user: account.clone(),
            id,
        });
        let log = std::fs::read_to_string(stopped.logs.path_for(&stopped.id)).expect("read the daemon's log");
        let prefix = format!("goetia-shim[{}]: ", stopped.id);
        let lines: Vec<String> = log
            .lines()
            .filter_map(|line| line.strip_prefix(&prefix).map(str::to_string))
            .collect();
        println!("{label}: record {:?}, log {lines:#?}", stopped.record());

        check(&stopped, &lines);
        stopped.assert_clean_and_gone();
        stopped.log_timing(&format!("wm-close-{name}-{label}"));
    }
}

/// A GUI program of `exe`, which has a window in this mode.
fn gui(exe: String, mode: &'static str) -> Program {
    make_gui(Path::new(&exe));
    Program::Window(exe, mode)
}

const EXITED_WITHIN_THE_WAIT: &str = "the daemon and what it started exited within the wait";

fn assert_asked_by_wm_close(log: &[String]) {
    assert!(
        log.iter()
            .any(|line| line.starts_with("asking the daemon to exit with WM_CLOSE; ")),
        "{log:#?}"
    );
}

/// A GUI program that shows a window is posted `WM_CLOSE`, and exits by itself: nothing is ended.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn wm_close_asks_a_shown_window_and_its_program_exits_by_itself(#[fixture(scm_group)] _group: &Group) {
    stop_by_wm_close(
        "exits",
        Duration::from_secs(30),
        false,
        |exe| gui(exe, "exits"),
        |stopped, log| {
            let record = stopped.record();
            assert_eq!(record.len(), 2, "one WM_CLOSE, then the exit: {record:?}");
            assert!(record[0].starts_with("daemon: event=WM_CLOSE"), "{record:?}");
            assert_eq!(record[1], "daemon: exiting by the event");
            assert_asked_by_wm_close(log);
            assert_eq!(log.last().map(String::as_str), Some(EXITED_WITHIN_THE_WAIT), "{log:#?}");
        },
    );
}

/// A program that ignores `WM_CLOSE` is ended when its `timeout` is over, and not before.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_window_that_ignores_wm_close_is_ended_when_its_timeout_is_over(#[fixture(scm_group)] _group: &Group) {
    let timeout = Duration::from_secs(3);
    stop_by_wm_close(
        "ignored",
        timeout,
        false,
        |exe| gui(exe, "ignores"),
        |stopped, log| {
            let record = stopped.record();
            assert_eq!(record.len(), 1, "asked once: {record:?}");
            assert!(record[0].starts_with("daemon: event=WM_CLOSE"), "{record:?}");
            assert!(stopped.stop_took >= timeout, "ended after {:?}", stopped.stop_took);
            assert_asked_by_wm_close(log);
            assert!(
                log.iter()
                    .any(|line| line.contains("had not been seen to exit when its timeout of 3s was over")),
                "{log:#?}"
            );
        },
    );
}

/// The window can be a worker's: it is asked, and has the `timeout` to exit, though the launcher the shim started has
/// no window.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn wm_close_asks_the_window_of_a_launchers_worker(#[fixture(scm_group)] _group: &Group) {
    stop_by_wm_close(
        "launcher",
        Duration::from_secs(30),
        true,
        |exe| gui(exe, "exits"),
        |stopped, log| {
            let record = stopped.record();
            assert_eq!(record.len(), 3, "{record:?}");
            assert!(record[0].starts_with("worker: event=WM_CLOSE"), "{record:?}");
            assert_eq!(
                record[1..],
                [
                    "worker: exiting by the event",
                    "launcher: the worker ended with Some(0)"
                ]
            );
            assert_asked_by_wm_close(log);
            assert_eq!(log.last().map(String::as_str), Some(EXITED_WITHIN_THE_WAIT), "{log:#?}");
        },
    );
}

/// Nothing to ask: a window that is never shown is not posted to, and a console program has none of its own. The shim
/// looks again until the `timeout` is over and then ends the daemon, and the log says so.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn wm_close_looks_for_a_window_until_the_timeout_is_over(#[fixture(scm_group)] _group: &Group) {
    let timeout = Duration::from_secs(1);
    /// What a copy of this binary at this path is run as.
    type ProgramOf = fn(String) -> Program;
    let programs: [(&str, ProgramOf); 2] = [("hidden", |exe| gui(exe, "hidden")), ("console", Program::Catcher)];
    for (name, program) in programs {
        stop_by_wm_close(name, timeout, false, program, |stopped, log| {
            assert_eq!(stopped.record(), Vec::<String>::new(), "it was sent something");
            let told = |start: &str| log.iter().filter(|line| line.starts_with(start)).count();
            assert_eq!(
                told("the daemon was never asked to exit: it showed no window before its timeout was over"),
                1,
                "{log:#?}"
            );
            // Not told at all where the first look takes the whole `timeout`.
            assert!(
                told("the daemon shows no window to send WM_CLOSE to: ") <= 1,
                "{log:#?}"
            );
            assert!(stopped.stop_took >= timeout, "ended after {:?}", stopped.stop_took);
        });
    }
}

// Accounts and hosts --------------------------------------------------------------------------------------------------

/// The account a service runs as, from the service's id: a virtual account is named for it.
type AccountOf = fn(&str) -> User;

/// The proxy runs as the shim's own account: a service account that is not LocalSystem is asked as well, with
/// its output in a file the account can write.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_service_account_is_asked_through_the_proxy(#[fixture(scm_group)] _group: &Group) {
    let (_folder, _folder_guard) = default_folder();
    let mgr = embedded_manager(None, CheckPermissions::Enable);
    let accounts: [(&str, AccountOf); 2] = [
        ("local-service", |_| User::Name("LocalService".to_string())),
        ("virtual-account", |id| User::Name(format!(r"NT SERVICE\{id}"))),
    ];
    for (label, user) in accounts {
        for signal in [StopSignal::CtrlC, StopSignal::CtrlBreak] {
            let setup = Setup::asked_by(signal);
            let id = support::random_test_id();
            // Held until the service has stopped: the account cannot run the build tree's binary.
            let exe = WorldReadableExe::new(&id);

            let user = user(&id);
            let User::Name(account) = &user else {
                panic!("these accounts are named: {user:?}");
            };
            let logs = LogDir::for_account(account);

            let stopped = run_to_stop(Run {
                mgr: &mgr,
                how: StopBy::Goetia,
                setup,
                logs,
                program: Program::Catcher(exe.path_str()),
                user,
                id,
            });

            assert_asked_and_answered(&stopped, setup.exit_on);
            stopped.assert_clean_and_gone();
            stopped.log_timing(&format!("{label}-{signal}"));
        }
    }
}

/// A manager whose services run this test binary as their host, started with `mode` after the host argument:
/// a consumer's own program that calls `goetia::shim::main()`.
fn host_manager(mode: &[&str]) -> Scm {
    Scm::with_shim(
        StandaloneShim::new(
            PathBuf::from(support::current_exe_str()),
            [&[HOST], mode].concat().into_iter().map(str::to_string).collect(),
        ),
        CheckPermissions::Disable,
    )
}

/// A host that is not the stock shim, a consumer's program, asks as well: its `main` called
/// `goetia::shim::init_host()` first, so the copy of it that cosca starts as the proxy is the proxy.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_consumer_style_host_asks_the_daemon(#[fixture(scm_group)] _group: &Group) {
    let setup = Setup::asked_by(StopSignal::CtrlC);

    let stopped = run_to_stop(Run {
        mgr: &host_manager(&["init"]),
        how: StopBy::Goetia,
        setup,
        logs: LogDir::new(),
        id: support::random_test_id(),
        program: Program::Catcher(support::current_exe_str()),
        user: User::Root,
    });

    assert_asked_and_answered(&stopped, setup.exit_on);
    stopped.assert_clean_and_gone();
    stopped.log_timing("consumer-host");
}

/// A host that did not call `init_host` cannot be the proxy: a service whose stop asks is refused when it starts.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_host_that_did_not_initialise_is_refused_at_start(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let logs = LogDir::new();
    let _guard = ShimGuard::new(&id);
    let reported = ConnectBack::listen();
    let mgr = host_manager(&["no-init"]);
    let record = logs.path().join("record.txt");
    let spec = simple_spec(
        &id,
        fixture_command_with_exe(
            &support::current_exe_str(),
            "catch",
            &[
                &reported.port().to_string(),
                record.to_str().expect("a UTF-8 path"),
                "ctrl-c",
            ],
        ),
        &logs,
    );
    mgr.install(&spec, false).expect("install");

    let refused = mgr.start(&spec.common().id, Budget::DEFAULT);

    assert!(refused.is_err(), "a host that did not initialise was started");
    assert_eq!(
        recorded_exit(&id),
        RecordedExit {
            win32: 0,
            specific: SHIM_REFUSED
        },
        "{refused:?}"
    );
    let log = std::fs::read_to_string(logs.path_for(&id)).expect("the shim's log");
    assert!(
        log.lines().any(|line| {
            line.starts_with(&format!(
                "goetia-shim[{id}]: this host did not call `goetia::shim::init_host()` first"
            )) && line.contains("No daemon was started")
        }),
        "the log has no refusal that names the call:\n{log}"
    );
    // Read once the service is gone, so that no shim of it can still be starting a daemon.
    mgr.uninstall(&spec.common().id, RunInFlight::Stop).expect("uninstall");
    assert!(
        !started_marker(&record).exists(),
        "the daemon was started by a host that was refused"
    );
}

/// The same host runs a service whose stop asks nothing: `send-signal: kill` needs no proxy, so it is not refused.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_host_that_did_not_initialise_runs_a_service_that_is_killed(#[fixture(scm_group)] _group: &Group) {
    let setup = Setup {
        signal: StopSignal::Kill,
        timeout: None,
        exit_on: "ctrl-c",
        launcher: false,
        stop_at_once: false,
    };

    let stopped = run_to_stop(Run {
        mgr: &host_manager(&["no-init"]),
        how: StopBy::Goetia,
        setup,
        logs: LogDir::new(),
        id: support::random_test_id(),
        program: Program::Catcher(support::current_exe_str()),
        user: User::Root,
    });

    assert_eq!(stopped.record(), Vec::<String>::new());
    stopped.assert_clean_and_gone();
}

/// `goetia daemon kill` ends a service whose stop is stuck in its ask, whose proxy never answers, without waiting for
/// the ask to run out of its 20 s. The service can be started again.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn a_kill_ends_a_service_whose_ask_never_returns(#[fixture(scm_group)] _group: &Group) {
    /// Kills the service, so that the uninstall of a failed test does not wait for the stop that hangs.
    struct KillOnDrop<'a>(&'a Scm, &'a goetia::spec::Id);
    impl Drop for KillOnDrop<'_> {
        fn drop(&mut self) {
            // `NotRunning`, once the test has killed it.
            let _ = self.0.kill(self.1);
        }
    }

    let id = support::random_test_id();
    let logs = LogDir::new();
    let reported = ConnectBack::listen();
    let proxies = ConnectBack::listen();
    let mgr = host_manager(&["hung-proxy", &proxies.port().to_string()]);
    let record = logs.path().join("record.txt");
    let command = fixture_command_with_exe(
        &support::current_exe_str(),
        "catch",
        &[
            &reported.port().to_string(),
            record.to_str().expect("a UTF-8 path"),
            "ctrl-c",
        ],
    );
    let spec = support::stopping_by(
        simple_spec(&id, command.clone(), &logs),
        command,
        StopAction {
            send_signal: StopSignal::CtrlC,
            timeout: None,
        },
    );
    let goetia_id = spec.common().id.clone();
    let _guard = ShimGuard::new(&id);
    mgr.install(&spec, false).expect("install");
    let _kill = KillOnDrop(&mgr, &goetia_id);

    let run = || {
        mgr.start(&goetia_id, Budget::Unbounded).expect("start");
        let pid = reported.accept_line("the daemon to report in");
        ProcessHandle::open(pid.trim().parse().expect("the daemon reports its pid"))
    };
    let daemon = run();
    support::cmd::run("sc.exe", &["stop", &id]).expect_ok();
    // Held to the end of the test: closing it ends the proxy.
    let mut proxy = BufReader::new(proxies.accept_stream("the stop's proxy to start and hang"));
    let mut pid = String::new();
    proxy.read_line(&mut pid).expect("the proxy reports its pid");
    let proxy_process = ProcessHandle::open(pid.trim().parse().expect("a pid"));
    assert_eq!(scm_status(&id).current_state, ServiceState::StopPending);
    assert!(!daemon.has_exited(), "the daemon was not asked, so it runs");

    mgr.kill(&goetia_id).expect("kill");

    daemon.wait_for_exit();
    assert_eq!(scm_status(&id).current_state, ServiceState::Stopped);
    assert!(
        !record.exists(),
        "the daemon was sent an event, so the ask was not stuck: {:?}",
        std::fs::read_to_string(&record)
    );
    support::record_probe(
        "kill-of-a-stuck-ask",
        &format!("the proxy has exited with the kill: {}\n", proxy_process.has_exited()),
    );
    let again = run();
    mgr.kill(&goetia_id).expect("kill the second run");
    again.wait_for_exit();
}
