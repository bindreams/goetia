//! `Log`'s composition of the two channels, over the `Fake`'s stated replies, and the pure helpers
//! under it. What `Real` does to a file is `os_tests`'s; the Event Log half of production is covered
//! by the shim integration tests.

use super::*;
use crate::backend::scm::shim::run::os::fake::{ChannelCall, FakeGuard, HOLD_FAILED, HOLD_HINT};
use crate::backend::scm::shim::run::test_support::chained;
use crate::error::Error;

const LINE: &str = "goetia-shim[svc]: the line";

fn appended(path: &Path, kind: LogKind, ok: bool) -> ChannelCall {
    ChannelCall::Append {
        path: path.to_path_buf(),
        line: LINE.to_string(),
        kind,
        ok,
    }
}

/// The default log: the shim makes no folder for it.
fn appended_default(path: &Path, ok: bool) -> ChannelCall {
    appended(path, LogKind::Default, ok)
}

/// The daemon's own `logs` path, whose folder the user names and `install` judged: the shim makes the file only.
fn appended_own(path: &Path, ok: bool) -> ChannelCall {
    appended(path, LogKind::Own, ok)
}

fn reported() -> ChannelCall {
    ChannelCall::EventLog {
        severity: Severity::Error,
        line: LINE.to_string(),
    }
}

fn log_over(fake: &FakeGuard) -> Log {
    Log::new(fake.channels(), PathBuf::from("logs"))
}

#[skuld::test]
fn failure_line_is_the_id_in_brackets_then_the_message() {
    assert_eq!(failure_line("svc", "boom"), "goetia-shim[svc]: boom");
}

/// A text from elsewhere cannot start a line of its own, or command the terminal the log is read on.
#[skuld::test]
fn failure_line_escapes_esc_and_lf() {
    assert_eq!(
        failure_line("svc", "a\ngoetia-shim[other]: b\u{1b}[2J"),
        r"goetia-shim[svc]: a\u{a}goetia-shim[other]: b\u{1b}[2J"
    );
}

#[skuld::test]
fn a_failure_goes_to_the_default_file_first_then_the_event_log_gets_the_same_line() {
    let fake = FakeGuard::new();

    log_over(&fake).failure("svc", "the line");

    assert_eq!(
        fake.take_channel_calls(),
        vec![appended_default(&Path::new("logs").join("svc.log"), true), reported()],
        "the path must be derived from the id, with no folder made for it, and the Event Log must get the line the file got, after the file had it"
    );
}

/// An information line goes where a failure goes, the Event Log's as information.
#[skuld::test]
fn an_info_goes_to_the_file_then_to_the_event_log_as_information() {
    let fake = FakeGuard::new();

    log_over(&fake).info("svc", "the line");

    assert_eq!(
        fake.take_channel_calls(),
        vec![
            appended_default(&Path::new("logs").join("svc.log"), true),
            ChannelCall::EventLog {
                severity: Severity::Information,
                line: LINE.to_string()
            }
        ]
    );
}

#[skuld::test]
fn a_failure_still_reaches_the_event_log_when_the_file_cannot_be_opened() {
    let fake = FakeGuard::new();
    let default = Path::new("logs").join("svc.log");
    fake.will_fail_append(&default);

    log_over(&fake).failure("svc", "the line");

    assert_eq!(
        fake.take_channel_calls(),
        vec![appended_default(&default, false), reported()]
    );
}

#[skuld::test]
fn a_failure_goes_to_the_daemon_log_and_not_the_default_when_one_is_set() {
    let fake = FakeGuard::new();
    let log = log_over(&fake);
    let daemon = Path::new("daemon").join("svc.log");
    log.set_daemon_log(daemon.clone());

    log.failure("svc", "the line");

    assert_eq!(
        fake.take_channel_calls(),
        vec![appended_own(&daemon, true), reported()],
        "the line goes to the daemon's log, not the default, and still to the Event Log"
    );
}

#[skuld::test]
fn a_failure_goes_to_the_default_when_the_daemon_log_cannot_be_opened() {
    let fake = FakeGuard::new();
    let log = log_over(&fake);
    let daemon = Path::new("daemon").join("svc.log");
    let default = Path::new("logs").join("svc.log");
    log.set_daemon_log(daemon.clone());
    fake.will_fail_append(&daemon);

    log.failure("svc", "the line");

    assert_eq!(
        fake.take_channel_calls(),
        vec![
            appended_own(&daemon, false),
            appended_default(&default, true),
            reported()
        ]
    );
}

/// The shim compares no paths: a daemon with no `logs` writes its default log, which an install made and the
/// shim only opens; any `logs:` is the user's own, whose parents are made. An install refuses a `logs:` in the
/// folder of the default logs, so the two are never the same file.
#[skuld::test]
fn the_default_log_is_the_one_of_an_unset_logs_and_every_set_logs_is_the_users_own() {
    let fake = FakeGuard::new();
    let log = log_over(&fake);
    let set = Path::new(r"D:\logs\mine.log");

    assert_eq!(
        (log.daemon_log("svc", None), log.daemon_log("svc", Some(set))),
        (
            Some((Path::new("logs").join("svc.log"), LogKind::Default)),
            Some((set.to_path_buf(), LogKind::Own))
        )
    );
}

/// A `logs:` that an install of an earlier version allowed and that is the default log's path as written is
/// the default log: opened as the install's file, not as the user's own, which the file's permissions refuse.
#[skuld::test]
fn a_logs_equal_to_the_default_path_as_written_is_the_default_log() {
    let fake = FakeGuard::new();
    let log = log_over(&fake);
    let default = Path::new("logs").join("svc.log");

    assert_eq!(
        log.daemon_log("svc", Some(&default)),
        Some((default.clone(), LogKind::Default))
    );
    assert_eq!(
        log.daemon_log("other", Some(&default)),
        Some((default, LogKind::Own)),
        "another daemon's default log is not this one's"
    );
}

/// The shim opens its default log once, from its start, and holds it ([`Channels::hold_default`]).
#[skuld::test]
fn holding_the_default_log_asks_the_channels_to_hold_the_log_of_the_id() {
    let fake = FakeGuard::new();

    log_over(&fake).hold_default("svc");

    assert_eq!(
        fake.take_channel_calls(),
        vec![ChannelCall::HoldDefault {
            path: Path::new("logs").join("svc.log")
        }]
    );
}

/// A default log that cannot be held is told to the Event Log, once, with the error and the file: the
/// daemon's own open of it says the same only for the output, and the shim's lines would otherwise fail
/// without a word. The shim goes on: each line opens the file by its path.
#[skuld::test]
fn a_default_log_that_cannot_be_held_is_reported_to_the_event_log_once_and_lines_still_try_the_path() {
    let fake = FakeGuard::new();
    let log = log_over(&fake);
    let default = Path::new("logs").join("svc.log");
    fake.will_fail_hold(&default);

    log.hold_default("svc");

    let calls = fake.take_channel_calls();
    let [
        ChannelCall::HoldDefault { .. },
        ChannelCall::EventLog { severity, line },
    ] = calls.as_slice()
    else {
        panic!("a hold, then one line to the Event Log: {calls:?}");
    };
    assert_eq!(*severity, Severity::Error);
    assert!(line.starts_with("goetia-shim[svc]: "), "{line}");
    assert!(line.contains(&default.display().to_string()), "the file: {line}");
    assert!(line.contains(HOLD_FAILED), "the error: {line}");

    log.failure("svc", "the line");
    assert_eq!(
        fake.take_channel_calls(),
        vec![appended_default(&default, true), reported()],
        "the shim goes on with the path"
    );
}

/// What the shim says of a default log it could not hold is the hold's own and ends in what to do about it, and
/// promises nothing of what the opens that follow will meet.
#[skuld::test]
fn the_hold_of_the_default_log_says_what_it_met_and_nothing_of_what_follows() {
    let fake = FakeGuard::new();
    let log = log_over(&fake);
    let default = Path::new("logs").join("svc.log");
    fake.will_fail_hold(&default);

    log.hold_default("svc");

    assert_eq!(
        fake.take_failures(),
        vec![format!(
            "goetia-shim[svc]: hold the default log {}: {HOLD_FAILED}. {HOLD_HINT}",
            default.display()
        )]
    );
}

/// A fault the shim could not hold the file for does not silence the open that fails for it: that open says
/// what it costs (the output is not captured), which the hold's line does not.
#[skuld::test]
fn a_default_log_that_could_not_be_held_does_not_silence_the_open_that_fails_too() {
    let fake = FakeGuard::new();
    let log = log_over(&fake);
    let default = Path::new("logs").join("svc.log");
    fake.will_fail_hold(&default);

    log.hold_default("svc");
    log.open_failed("svc", &default, &std::io::Error::other("denied"));

    let told = fake.take_failures();
    let [held, opened] = told.as_slice() else {
        panic!("the hold's line and the open's: {told:?}");
    };
    assert!(held.contains("hold the default log"), "{held}");
    assert!(opened.contains("this daemon's output will not be captured"), "{opened}");
}

/// A fault is told once, however often it is met: the same open of the same file failing the same way is one line.
#[skuld::test]
fn an_open_that_fails_again_the_same_way_is_told_once() {
    let fake = FakeGuard::new();
    let log = log_over(&fake);
    let daemon = Path::new("elsewhere").join("daemon.log");
    let other = Path::new("elsewhere").join("other.log");
    let fault = std::io::Error::other("denied");

    log.open_failed("svc", &daemon, &fault);
    log.open_failed("svc", &daemon, &fault);
    log.open_failed("svc", &other, &fault);
    log.marker_open_failed("svc", &daemon, &fault);
    log.marker_open_failed("svc", &daemon, &fault);

    let told = fake.take_failures();
    let [first, second, marker] = told.as_slice() else {
        panic!("one line for each file's output, and the marker's: {told:?}");
    };
    assert!(first.contains(&daemon.display().to_string()), "{first}");
    assert!(second.contains(&other.display().to_string()), "{second}");
    assert!(marker.contains("the run marker could not be written"), "{marker}");
}

/// The marker's open and the output's open of one file, failing alike, are two facts with two consequences: a
/// marker not written, and an output not captured. A failed marker does not silence the output's failure.
#[skuld::test]
fn a_failed_marker_and_a_failed_output_of_one_file_are_both_told() {
    let fake = FakeGuard::new();
    let log = log_over(&fake);
    let daemon = Path::new("elsewhere").join("daemon.log");
    let fault = std::io::Error::other("denied");

    log.marker_open_failed("svc", &daemon, &fault);
    log.open_failed("svc", &daemon, &fault);

    let told = fake.take_failures();
    let [marker, output] = told.as_slice() else {
        panic!("the marker's line and the output's: {told:?}");
    };
    assert!(marker.contains("the run marker could not be written"), "{marker}");
    assert!(output.contains("this daemon's output will not be captured"), "{output}");
}

/// A different fault in the same file is another fact, told in its own right.
#[skuld::test]
fn a_fault_of_another_kind_in_the_same_file_is_told_too() {
    let fake = FakeGuard::new();
    let log = log_over(&fake);
    let daemon = Path::new("elsewhere").join("daemon.log");

    log.open_failed("svc", &daemon, &std::io::Error::from(std::io::ErrorKind::NotFound));
    log.open_failed(
        "svc",
        &daemon,
        &std::io::Error::from(std::io::ErrorKind::PermissionDenied),
    );

    assert_eq!(fake.take_failures().len(), 2);
}

/// The marker says what its own failure costs: the run cannot be found in the log. It does not say the output
/// is not captured, which the marker's open does not know.
#[skuld::test]
fn the_markers_failed_open_says_the_marker_could_not_be_written() {
    let fake = FakeGuard::new();
    let log = log_over(&fake);

    log.marker_open_failed("svc", Path::new("daemon.log"), &chained());

    assert_eq!(
        fake.take_failures(),
        vec![
            "goetia-shim[svc]: open log file daemon.log: the context: the cause (the run marker could not be written; the program is still run)"
                .to_string()
        ]
    );
}

#[skuld::test]
fn a_log_file_that_cannot_be_opened_prints_the_cause_of_the_failure() {
    assert_eq!(
        log_open_failed(
            Path::new("daemon.log"),
            &chained(),
            "this daemon's output will not be captured; it is still being run"
        ),
        "open log file daemon.log: the context: the cause (this daemon's output will not be captured; it is still being run)"
    );
}

/// A machine with no `%ProgramData%` has no default log to hold.
#[skuld::test]
fn a_log_with_no_default_file_holds_nothing() {
    let fake = FakeGuard::new();
    let log = Log::from_program_data(
        fake.channels(),
        &Err(Error::os("locate %ProgramData%", std::io::Error::other("x"))),
    );
    fake.take_channel_calls();

    log.hold_default("svc");

    assert_eq!(fake.take_channel_calls(), vec![]);
}

#[skuld::test]
fn a_machine_that_cannot_name_program_data_has_no_default_file_and_the_event_log_says_why_first() {
    let fake = FakeGuard::new();
    let cause = Error::os("locate %ProgramData%", std::io::Error::other("no such known folder"));
    let why = cause.report().to_string();

    let log = Log::from_program_data(fake.channels(), &Err(cause));

    let first = fake.take_channel_calls();
    let [ChannelCall::EventLog { severity, line }] = first.as_slice() else {
        panic!("the only call is the Event Log's, with nothing appended to a file: {first:?}");
    };
    assert_eq!(*severity, Severity::Error);
    assert!(line.contains(&why), "{line}");
    assert!(line.contains("no log file"), "{line}");
    let set = Path::new(r"D:\logs\mine.log");
    assert_eq!(
        (
            log.default_log_path("svc"),
            log.daemon_log("svc", None),
            log.daemon_log("svc", Some(set))
        ),
        (None, None, Some((set.to_path_buf(), LogKind::Own)))
    );
    log.failure("svc", "the line");
    assert_eq!(
        fake.take_channel_calls(),
        vec![reported()],
        "a failure goes to the Event Log alone"
    );
}

#[skuld::test]
fn a_log_with_no_default_file_still_writes_the_daemons_own() {
    let fake = FakeGuard::new();
    let log = Log::from_program_data(
        fake.channels(),
        &Err(Error::os("locate %ProgramData%", std::io::Error::other("x"))),
    );
    fake.take_channel_calls();
    let daemon = Path::new("daemon").join("svc.log");
    log.set_daemon_log(daemon.clone());

    log.failure("svc", "the line");

    assert_eq!(fake.take_channel_calls(), vec![appended_own(&daemon, true), reported()]);
}

#[skuld::test]
fn log_destinations_try_the_daemon_log_then_the_default() {
    let daemon = PathBuf::from("daemon.log");
    let default = PathBuf::from("default.log");

    assert_eq!(
        log_destinations(Some(&daemon), default.clone()),
        vec![(daemon, LogKind::Own), (default, LogKind::Default)]
    );
}

#[skuld::test]
fn log_destinations_try_the_default_once_when_there_is_no_daemon_log() {
    let default = PathBuf::from("default.log");

    assert_eq!(
        log_destinations(None, default.clone()),
        vec![(default, LogKind::Default)]
    );
}

#[skuld::test]
fn a_failure_still_reaches_the_event_log_when_neither_file_can_be_opened() {
    let fake = FakeGuard::new();
    let log = log_over(&fake);
    let daemon = Path::new("daemon").join("svc.log");
    let default = Path::new("logs").join("svc.log");
    log.set_daemon_log(daemon.clone());
    fake.will_fail_append(&daemon);
    fake.will_fail_append(&default);

    log.failure("svc", "the line");

    assert_eq!(
        fake.take_channel_calls(),
        vec![
            appended_own(&daemon, false),
            appended_default(&default, false),
            reported()
        ],
        "each file is tried once, and the Event Log still gets the line"
    );
}

#[skuld::test]
fn setting_the_daemon_log_again_to_the_same_path_is_accepted() {
    let fake = FakeGuard::new();
    let log = log_over(&fake);
    let daemon = Path::new("daemon").join("svc.log");
    log.set_daemon_log(daemon.clone());
    log.set_daemon_log(daemon.clone());

    log.failure("svc", "the line");

    assert_eq!(fake.take_channel_calls(), vec![appended_own(&daemon, true), reported()]);
}

#[skuld::test]
fn program_data_is_the_known_folder_and_logging_uses_it() {
    let program_data = crate::backend::scm::folder::program_data().unwrap();

    assert_eq!(
        program_data.to_str().map(str::to_lowercase),
        std::env::var("ProgramData").ok().map(|dir| dir.to_lowercase()),
        "the known folder is where the environment says it is, unless a process redirects the variable"
    );
    assert_eq!(
        Log::real(Arc::default()).default_log_path("svc"),
        Some(program_data.join("Goetia").join("logs").join("svc.log"))
    );
}

/// Task mode appends nothing to the default log before it is held.
#[skuld::test]
fn a_log_closed_until_held_tells_the_event_log_alone_until_the_default_log_is_held() {
    let fake = FakeGuard::new();
    let log = log_over(&fake).closed_until_held();
    let default = Path::new("logs").join("svc.log");

    log.failure("svc", "the line");
    log.warning("svc", "the line");

    assert_eq!(fake.default_log_opens(), 0, "a line opened the default log");
    let calls = fake.take_channel_calls();
    assert!(
        calls.iter().all(|call| matches!(call, ChannelCall::EventLog { .. })) && calls.len() == 2,
        "the Event Log alone, both lines: {calls:?}"
    );

    log.hold_default("svc");
    log.failure("svc", "the line");
    assert_eq!(
        fake.take_channel_calls(),
        vec![
            ChannelCall::HoldDefault { path: default.clone() },
            appended_default(&default, true),
            reported()
        ],
        "once held, a line goes to the file as in service mode"
    );
}

/// A log that could not be held is still open to the path afterwards: the hold ran, and the shim goes on.
#[skuld::test]
fn a_default_log_that_could_not_be_held_opens_the_closed_log_all_the_same() {
    let fake = FakeGuard::new();
    let log = log_over(&fake).closed_until_held();
    let default = Path::new("logs").join("svc.log");
    fake.will_fail_hold(&default);

    log.hold_default("svc");
    fake.take_channel_calls();
    log.failure("svc", "the line");

    assert_eq!(
        fake.take_channel_calls(),
        vec![appended_default(&default, true), reported()]
    );
}

/// A closed log still writes the daemon's own log once there is one: only the default is closed.
#[skuld::test]
fn a_log_closed_until_held_still_writes_the_daemons_own_log() {
    let fake = FakeGuard::new();
    let log = log_over(&fake).closed_until_held();
    let own = Path::new("own.log");
    log.set_daemon_log(own.to_path_buf());

    log.failure("svc", "the line");

    assert_eq!(fake.take_channel_calls(), vec![appended_own(own, true), reported()]);
}
