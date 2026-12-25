use std::sync::Arc;

use super::*;
use crate::backend::kill::kill_failed;
#[cfg(target_os = "macos")]
use crate::backend::launchd::manager::refused_reload;
#[cfg(windows)]
use crate::backend::scm::manager::unchecked_account;
use crate::backend::scm::shim::sweep::image_of;
#[cfg(target_os = "linux")]
use crate::backend::systemd::manager::unreadable_last_run;
use crate::cli::ExitCode;
use crate::error::error_tests::{exit_status, os};
use crate::error::{
    AccountKey, Finding, KillProgress, LaunchEnd, MissingLogFolder, RefusalCode, StartAccount, StartDoubt,
    kill_unconfirmed, within,
};
use crate::manager::{Excerpt, Exit, LogTail, NoLog};
use crate::message::Styling;
use crate::spec::Protocol;

fn printed(about: Option<About<'_>>, e: &Error) -> String {
    let mut out = Vec::new();
    print_error(&mut EscapedStream::new(&mut out, Styling::Plain), about, e);
    String::from_utf8(out).unwrap()
}

fn step(what: &str, source: Error) -> Error {
    Error::Step {
        what: what.to_string(),
        hints: Vec::new(),
        source: Box::new(source),
    }
}

fn in_doubt(request: &str) -> Error {
    Error::RequestInDoubt {
        request: request.to_string(),
        reached: false,
        note: None,
        hints: Vec::new(),
        source: "lost".into(),
    }
}

fn with_tail(failed: Error) -> Error {
    Error::WithLogTail {
        log: LogTail(vec![Excerpt::NoLog(NoLog::NativeService {
            id: "prometheus".to_string(),
        })]),
        failed: Box::new(failed),
    }
}

/// A start of the daemon `prometheus` that failed, how its line reads, and the exit code.
fn failed_starts() -> Vec<(Error, &'static str, ExitCode)> {
    let not_running = || Error::NotRunning {
        id: "prometheus".to_string(),
    };
    let judged_as = |judged_as| Error::StartJudgedWithoutBlob {
        id: "prometheus".to_string(),
        judged_as,
        blob: Arc::new(os("read", "/blob", "denied")),
        source: Box::new(os("read", "/p", "denied")),
    };
    vec![
        // Named by a variant.
        (
            not_running(),
            "`prometheus` is not running: there is no process to kill.",
            ExitCode::Error,
        ),
        (
            Error::NotStarted {
                id: "prometheus".to_string(),
                account: StartAccount::Manager(Box::new(os("read", "/p", "denied"))),
            },
            "`prometheus` did not start: failed to read /p: denied",
            ExitCode::Error,
        ),
        // The same variant about another daemon.
        (
            Error::NotRunning { id: "x".to_string() },
            "Failed to start `prometheus`: `x` is not running: there is no process to kill.",
            ExitCode::Error,
        ),
        // By free text.
        (
            Error::os("start `prometheus`", std::io::Error::other("denied")),
            "Failed to start `prometheus`: denied",
            ExitCode::Error,
        ),
        (
            Error::os("query the manager", std::io::Error::other("denied")),
            "Failed to start `prometheus`: failed to query the manager: denied",
            ExitCode::Error,
        ),
        (
            step("the start of `prometheus` was refused", os("read", "/p", "denied")),
            "The start of `prometheus` was refused: failed to read /p: denied",
            ExitCode::Error,
        ),
        (
            step("the start was refused", not_running()),
            "The start was refused: `prometheus` is not running: there is no process to kill.",
            ExitCode::Error,
        ),
        // In a context an OS failure is told in.
        (
            Error::os("wait", within("read `prometheus`", std::io::Error::other("denied"))),
            "Failed to wait: read `prometheus`: denied",
            ExitCode::Error,
        ),
        // Only as its unit.
        (
            Error::UnitNotLoaded {
                unit: "prometheus.service".to_string(),
            },
            "Failed to start `prometheus`: systemd has not loaded the unit file goetia finds installed for \
             `prometheus.service` (`LoadState=not-found`), so what it reports is not that unit's state.",
            ExitCode::Error,
        ),
        // Its account has the daemon's name, and is not the daemon.
        (
            Error::PromptFailed {
                account: "prometheus".to_string(),
                kind: crate::spec::DaemonKind::Service,
                source: "no console".into(),
            },
            "Failed to start `prometheus`: failed to ask for the password of service account `prometheus`: no console\n\
             Hint: Set GOETIA_SERVICE_PASSWORD and run the command again.",
            ExitCode::Error,
        ),
        // As an error that was kept.
        (
            Error::Kept(Arc::new(not_running())),
            "`prometheus` is not running: there is no process to kill.",
            ExitCode::Error,
        ),
        (
            Error::Kept(Arc::new(os("read", "/p", "denied"))),
            "Failed to start `prometheus`: failed to read /p: denied",
            ExitCode::Error,
        ),
        (
            Error::LogFolderMissing(Box::new(MissingLogFolder {
                daemon: "prometheus".to_string(),
                log: "/logs/p.log".into(),
                missing: "/logs".into(),
                account: "svc".to_string(),
                statements: vec!["mkdir /logs".to_string()],
            })),
            "`logs: /logs/p.log` of `prometheus` is in a folder that does not exist (/logs), and goetia does not make \
             it.\nHint: Make it so that only administrators and svc can change it. Run these lines in an elevated \
             Windows PowerShell, then install again:\n    mkdir /logs\nHint: Or remove `logs:` to use goetia's own log.",
            ExitCode::Error,
        ),
        // One of the two ways to judge it names the daemon.
        (
            judged_as(Protocol::Plain),
            "`prometheus`'s spec blob could not be read, so the start was judged as a goetia shim's, by the registered \
             image (failed to read /blob: denied): failed to read /p: denied",
            ExitCode::Error,
        ),
        (
            judged_as(Protocol::Native),
            "Failed to start `prometheus`: its spec blob could not be read, so the start was judged as a `protocol: \
             native` service's (failed to read /blob: denied): failed to read /p: denied",
            ExitCode::Error,
        ),
        // Not known to have failed.
        (
            in_doubt("systemctl start prometheus.service"),
            "`prometheus`: `systemctl start prometheus.service` may have started before it failed, so it may or may not \
             have reached the service manager: lost",
            ExitCode::Indeterminate,
        ),
        // Its note is free text.
        (
            in_doubt("systemctl daemon-reload").in_doubt_context(
                "`prometheus` is uninstalled, but the manager may not have reloaded".to_string(),
                Vec::new(),
            ),
            "`systemctl daemon-reload` may have started before it failed, so it may or may not have reached the service \
             manager: `prometheus` is uninstalled, but the manager may not have reloaded: lost",
            ExitCode::Indeterminate,
        ),
        (
            in_doubt("systemctl daemon-reload").in_doubt_context("`x` is uninstalled".to_string(), Vec::new()),
            "`prometheus`: `systemctl daemon-reload` may have started before it failed, so it may or may not have \
             reached the service manager: `x` is uninstalled: lost",
            ExitCode::Indeterminate,
        ),
        (
            Error::KillUnconfirmed {
                pid: 7,
                progress: KillProgress::Signalled,
                source: Box::new(Error::os("wait", std::io::Error::other("denied"))),
            },
            "`prometheus`: process 7 was signalled, but goetia could not establish that it exited: failed to wait: denied",
            ExitCode::Indeterminate,
        ),
        // The lead stands before the first half.
        (
            Error::Both {
                first: Box::new(os("read", "/p", "denied")),
                then: Box::new(not_running()),
            },
            "Failed to start `prometheus`: failed to read /p: denied; then: `prometheus` is not running: there is no \
             process to kill.",
            ExitCode::Error,
        ),
        (
            Error::Both {
                first: Box::new(not_running()),
                then: Box::new(os("read", "/p", "denied")),
            },
            "`prometheus` is not running: there is no process to kill; then: failed to read /p: denied",
            ExitCode::Error,
        ),
        // What is under the line does not name it in the line.
        (
            with_tail(os("read", "/p", "denied")),
            "Failed to start `prometheus`: failed to read /p: denied\n    Goetia keeps no log of `prometheus`",
            ExitCode::Error,
        ),
        (
            with_tail(not_running()),
            "`prometheus` is not running: there is no process to kill.\n    Goetia keeps no log of `prometheus`",
            ExitCode::Error,
        ),
    ]
}

/// The starts whose cause goetia found: one whole line for each backend, with the code its manager gave.
fn diagnosed_starts() -> Vec<(Error, &'static str)> {
    let diagnosed = |finding, code, refusal| {
        Box::new(Error::Diagnosed {
            finding,
            code,
            refusal: Box::new(refusal),
        })
    };
    let not_started = |said| Error::NotStarted {
        id: "prometheus".to_string(),
        account: StartAccount::Manager(said),
    };
    let exited = |code| RefusalCode::Exit(Exit::Code(code));
    let win32 = |code| Error::RawOs {
        os: std::io::Error::from_raw_os_error(code),
    };
    let job_failed = Error::command(
        "systemctl start prometheus.service",
        exit_status(1),
        b"Job for prometheus.service failed.\n",
    );
    vec![
        // systemd.
        (
            not_started(diagnosed(
                Finding::NotExecutable {
                    path: "/opt/prometheus/run".into(),
                },
                exited(203),
                job_failed,
            )),
            "`prometheus` did not start: /opt/prometheus/run is not executable. (exit code 203)",
        ),
        // goetia-shim, whose record is the refusal.
        (
            not_started(diagnosed(
                Finding::DirectoryMissing {
                    path: r"C:\srv\prometheus".into(),
                },
                exited(267),
                os("wait", "/p", "denied"),
            )),
            r"`prometheus` did not start: its `cwd` C:\srv\prometheus does not exist. (exit code 267)",
        ),
        // `StartServiceW`.
        (
            not_started(diagnosed(
                Finding::ProgramMissing {
                    path: r"C:\bin\prometheus.exe".into(),
                },
                RefusalCode::Os(2),
                win32(2),
            )),
            r"`prometheus` did not start: C:\bin\prometheus.exe does not exist. (os error 2)",
        ),
        // One goetia does not wait for.
        (
            Error::os(
                "start `prometheus`",
                diagnosed(
                    Finding::NotAProgram {
                        path: r"C:\bin\prometheus.exe".into(),
                    },
                    RefusalCode::Os(216),
                    win32(216),
                ),
            ),
            r"Failed to start `prometheus`: C:\bin\prometheus.exe is not a program this Windows can run. (os error 216)",
        ),
        (
            Error::ServiceLogonFailed {
                service: "prometheus".to_string(),
                source: diagnosed(
                    Finding::AccountNotFound {
                        account: AccountKey::Name(r".\metrics".to_string()),
                    },
                    RefusalCode::Os(1069),
                    win32(1069),
                ),
            },
            "Failed to start the service `prometheus`: user `.\\metrics` was not found on this machine. (os error 1069)\n\
             Hint: If the account was deleted, create it, then uninstall the daemon and install it again. Or give the daemon \
             another `user:` and install it.",
        ),
    ]
}

#[skuld::test]
fn a_start_whose_cause_was_found_says_it_with_the_managers_code() {
    for (e, message) in diagnosed_starts() {
        let about = About::new("prometheus", Verb::Start);
        assert_eq!(printed(Some(about), &e), format!("[ERROR] {message}\n"), "{e:?}");
        assert_eq!(ExitCode::of(&e), ExitCode::Error, "{e:?}");
    }
}

/// The starts launchd's record decides, as the daemon `prometheus`'s: how the whole message reads, and the exit code.
fn launchd_starts() -> Vec<(Error, &'static str, ExitCode)> {
    let unconfirmed = |id: &str, doubt| Error::StartUnconfirmed {
        id: id.to_string(),
        doubt,
    };
    let never_ran = |end| Error::WithLogTail {
        log: LogTail(vec![Excerpt::NoLog(NoLog::BeforeProgram)]),
        failed: Box::new(Error::NotStarted {
            id: "prometheus".to_string(),
            account: StartAccount::Launch(end),
        }),
    };
    vec![
        (
            unconfirmed("prometheus", StartDoubt::ExitCode78 { finding: None }),
            "`prometheus` may not have started: its launch ended with exit code 78, which launchd also leaves when it \
             cannot run the program (a missing interpreter or `cwd`)",
            ExitCode::Indeterminate,
        ),
        (
            unconfirmed(
                "prometheus",
                StartDoubt::ExitCode78 {
                    finding: Some(Finding::InterpreterMissing {
                        program: "/opt/prometheus/run".into(),
                        interpreter: "/opt/venv/bin/python".into(),
                    }),
                },
            ),
            "`prometheus` may not have started: /opt/prometheus/run names the interpreter /opt/venv/bin/python, which \
             does not exist. (exit code 78)",
            ExitCode::Indeterminate,
        ),
        (
            unconfirmed("prometheus", StartDoubt::NoState),
            "`prometheus` may not have started: its state is not established.",
            ExitCode::Indeterminate,
        ),
        (
            unconfirmed("prometheus", StartDoubt::Unloaded),
            "`prometheus` may not have started: it was unloaded from launchd during the start, by a `goetia daemon stop prometheus` for example.",
            ExitCode::Indeterminate,
        ),
        (
            unconfirmed("prometheus", StartDoubt::OtherEnd("OS_REASON_CODESIGNING".to_string())),
            "`prometheus` may not have started: launchd says its launch ended with `OS_REASON_CODESIGNING`, which does \
             not tell whether the program ran.",
            ExitCode::Indeterminate,
        ),
        (
            unconfirmed("prometheus", StartDoubt::HeldBack),
            "`prometheus` may not have started: launchd holds it back, for a reason goetia does not know.\n\
             Hint: Run `launchctl print system/prometheus` to see what launchd says of it.",
            ExitCode::Indeterminate,
        ),
        // About another daemon: a start that is open is not said to have failed.
        (
            unconfirmed("x", StartDoubt::ExitCode78 { finding: None }),
            "`prometheus`: `x` may not have started: its launch ended with exit code 78, which launchd also leaves when \
             it cannot run the program (a missing interpreter or `cwd`)",
            ExitCode::Indeterminate,
        ),
        // What a `run` could not establish.
        (
            step(
                "the launch was not seen",
                unconfirmed("prometheus", StartDoubt::NoState),
            ),
            "The launch was not seen: `prometheus` may not have started: its state is not established.",
            ExitCode::Indeterminate,
        ),
        // A line feed in the path is escaped.
        (
            never_ran(LaunchEnd::CannotExecute {
                path: "/opt/a\nb".into(),
            }),
            "`prometheus` did not start: launchd cannot run /opt/a\\u{a}b: it is missing, not executable, or not a \
             program this Mac can run.\n    \
             Launchd keeps no output of a launch whose program did not run\n\
             Hint: Check that the file is there, is executable and is built for this Mac, then run `goetia daemon start prometheus` again: launchd does not try again by itself.",
            ExitCode::Error,
        ),
        // The account has the daemon's name.
        (
            never_ran(LaunchEnd::NoAccount {
                name: "prometheus".to_string(),
            }),
            "`prometheus` did not start: the account `prometheus` does not exist.\n    \
             Launchd keeps no output of a launch whose program did not run",
            ExitCode::Error,
        ),
    ]
}

#[skuld::test]
fn a_launchd_start_names_the_daemon_once() {
    for (e, message, code) in launchd_starts() {
        let about = About::new("prometheus", Verb::Start);
        assert_eq!(printed(Some(about), &e), format!("[ERROR] {message}\n"), "{e:?}");
        assert_eq!(ExitCode::of(&e), code, "{e:?}");
    }
}

/// What launchctl said is under the line, as any child's words are.
#[skuld::test]
fn a_start_whose_state_cannot_be_read_shows_what_launchctl_said() {
    let status = exit_status(5);
    let e = Error::StartUnconfirmed {
        id: "prometheus".to_string(),
        doubt: StartDoubt::Unreadable(Box::new(Error::command(
            "launchctl print system/prometheus",
            status,
            b"Could not print domain\ntry again\n",
        ))),
    };
    assert_eq!(
        printed(Some(About::new("prometheus", Verb::Start)), &e),
        format!(
            "[ERROR] `prometheus` may not have started: its state cannot be read: `launchctl print system/prometheus` \
             failed ({status}): Could not print domain\n    try again\n"
        )
    );
    assert_eq!(ExitCode::of(&e), ExitCode::Indeterminate);
}

#[skuld::test]
fn the_daemon_is_named_once() {
    for (e, line, _) in failed_starts() {
        let about = About::new("prometheus", Verb::Start);
        assert_eq!(printed(Some(about), &e), format!("[ERROR] {line}\n"), "{e:?}");
    }
}

/// An error about no daemon has no lead.
#[skuld::test]
fn an_error_about_no_daemon_is_its_own_text() {
    assert_eq!(
        printed(None, &os("read", "/p", "denied")),
        "[ERROR] Failed to read /p: denied\n"
    );
}

#[cfg(unix)]
#[path = "messages_tests/commands.rs"]
mod commands;
#[path = "messages_tests/wording.rs"]
mod wording;

#[skuld::test]
fn exit_codes_are_those_of_the_error() {
    for (e, _, code) in failed_starts() {
        assert_eq!(ExitCode::of(&e), code, "{e:?}");
    }
}

/// The install went through, so the line says which of the steps after it did not.
#[skuld::test]
fn install_says_which_step_failed() {
    let changed = || Error::ConcurrentChange {
        id: "x".to_string(),
        path: None,
    };
    let unnamed = || os("read", "/p", "denied");
    let open = || in_doubt("launchctl enable x");
    let doubt = "`launchctl enable x` may have started before it failed, so it may or may not have reached the service \
                 manager: lost";
    let changed_text = "`x` changed after goetia read it, so goetia did nothing further.\nHint: Run the command again.";
    for (verb, flag, e, line) in [
        (
            Verb::Enable,
            "--enable",
            changed(),
            format!("`--enable`: {changed_text}"),
        ),
        (Verb::Start, "--start", changed(), format!("`--start`: {changed_text}")),
        (
            Verb::Enable,
            "--enable",
            unnamed(),
            "Failed to enable `x`: failed to read /p: denied".to_string(),
        ),
        (
            Verb::Start,
            "--start",
            unnamed(),
            "Failed to start `x`: failed to read /p: denied".to_string(),
        ),
        (Verb::Enable, "--enable", open(), format!("`--enable`: `x`: {doubt}")),
        (Verb::Start, "--start", open(), format!("`--start`: `x`: {doubt}")),
    ] {
        assert_eq!(
            printed(Some(About::step("x", verb, flag)), &e),
            format!("[ERROR] {line}\n")
        );
    }
}

#[skuld::test]
fn the_lead_says_what_was_being_done() {
    for (verb, what) in [
        (Verb::Install, "install"),
        (Verb::Uninstall, "uninstall"),
        (Verb::Start, "start"),
        (Verb::Stop, "stop"),
        (Verb::Restart, "restart"),
        (Verb::Kill, "kill"),
        (Verb::Enable, "enable"),
        (Verb::Disable, "disable"),
        (Verb::Run, "run"),
        (Verb::Status, "read the status of"),
        (Verb::Diff, "compare"),
    ] {
        assert_eq!(
            printed(Some(About::new("x", verb)), &os("read", "/p", "denied")),
            format!("[ERROR] Failed to {what} `x`: failed to read /p: denied\n")
        );
    }
}

/// A hint is under the chain, and under a log. The report keeps it in the line, for `--json` and for a library's caller.
#[skuld::test]
fn a_remedy_is_a_hint_and_report_keeps_it_inline() {
    let undetermined = || Error::Undetermined {
        id: "x".to_string(),
        reason: Box::new(os("read", "/p", "denied")),
        recovery: "Run the command as root".into(),
    };
    let text = "cannot tell whether `x` is installed: failed to read /p: denied";
    assert_eq!(
        undetermined().report().to_string(),
        format!("{text}. Run the command as root")
    );

    let about = About::new("x", Verb::Start);
    let line = "[ERROR] Cannot tell whether `x` is installed: failed to read /p: denied\n";
    assert_eq!(
        printed(Some(about), &undetermined()),
        format!("{line}Hint: Run the command as root.\n")
    );
    let twice = Error::Both {
        first: Box::new(with_tail(undetermined())),
        then: Box::new(undetermined()),
    };
    assert_eq!(
        printed(Some(about), &twice),
        format!(
            "[ERROR] C{0}; then: c{0}\n    Goetia keeps no log of `prometheus`\nHint: Run the command as root.\n",
            &text[1..]
        )
    );
}

/// The label is in colour, the message is not.
#[skuld::test]
fn a_label_is_styled_only_on_a_styled_stream() {
    for (styling, line) in [
        (Styling::Styled, "\x1b[1m\x1b[31m[ERROR]\x1b[0m `frpc`: a\\u{1b}b.\n"),
        (Styling::Plain, "[ERROR] `frpc`: a\\u{1b}b.\n"),
    ] {
        let mut err = Vec::new();
        print_labeled(
            &mut EscapedStream::new(&mut err, styling),
            Label::Error,
            Some("frpc"),
            |sink| sink.write_str("a\x1bb"),
        );
        assert_eq!(String::from_utf8(err).unwrap(), line, "{styling:?}");
    }
}

/// With no lead before it, the text of an error that names the daemon is a statement, not an order.
#[skuld::test]
fn an_error_that_names_the_daemon_reads_as_a_statement() {
    let unreadable = Error::InstalledUnreadable {
        id: "frpc".to_string(),
        source: Box::new(os("read", "/p", "denied")),
    };
    assert_eq!(
        printed(Some(About::new("frpc", Verb::Status)), &unreadable),
        "[ERROR] Could not read `frpc`'s installed host: failed to read /p: denied\n"
    );

    // A kill whose outcome is open claims no failure: the daemon's name leads what is known of the process.
    let open = kill_failed(
        "frpc",
        kill_unconfirmed(100, KillProgress::Signalled, std::io::Error::other("wait failed")),
    );
    assert_eq!(
        printed(Some(About::new("frpc", Verb::Kill)), &open),
        "[ERROR] `frpc`: process 100 was signalled, but goetia could not establish that it exited: wait failed\n"
    );
    assert_eq!(ExitCode::of(&open), ExitCode::Indeterminate);

    let denied = |what| Error::os(what, std::io::Error::other("denied"));
    let unread = image_of("frpc", Err(denied("open the key")), || Err(denied("query the service"))).unwrap_err();
    assert_eq!(
        printed(Some(About::new("frpc", Verb::Uninstall)), &unread),
        "[ERROR] Could not read which program the service `frpc` runs, from SCM or from its registry key: its \
         registry key: failed to open the key: denied; then: SCM: failed to query the service: denied\n\
         Hint: An administrator must make each named service's registry key readable, or let SCM query it \
         (`SERVICE_QUERY_CONFIG`).\n"
    );
}

#[cfg(target_os = "macos")]
#[skuld::test]
fn a_launchd_step_reads_as_a_statement() {
    let id = "goetia-reaper-probe-never-installed";
    let e = refused_reload(crate::spec::Restart::Always);
    let printed = printed(Some(About::new(id, Verb::Start)), &e);
    assert!(
        printed.starts_with(&format!(
            "[ERROR] `{id}` was unloaded to start it afresh, and is not known to be loaded again: `launchctl bootstrap "
        )),
        "{printed}"
    );
    assert!(
        printed.ends_with("Bootstrap failed: 5: Input/output error\n"),
        "{printed}"
    );
    assert_eq!(ExitCode::of(&e), ExitCode::Error);
}

#[cfg(target_os = "linux")]
#[skuld::test]
fn a_systemd_step_reads_as_a_statement() {
    let e = unreadable_last_run();
    let printed = printed(Some(About::new("x", Verb::Status)), &e);
    assert!(
        printed.starts_with("[ERROR] Could not read the last run of `x` from the system journal: "),
        "{printed}"
    );
}

#[cfg(windows)]
#[skuld::test]
fn an_scm_step_reads_as_a_statement() {
    assert_eq!(
        printed(Some(About::new("frpc", Verb::Install)), &unchecked_account()),
        "[ERROR] Could not check the account the service `frpc` is registered for: failed to reach a domain \
         controller: denied\n"
    );
}
