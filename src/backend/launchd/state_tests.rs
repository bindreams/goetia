//! Unit coverage for the pure launchd state classification in
//! `state.rs` — the whole reason this module is not `#[cfg]`-gated: these
//! tests run on every host this crate builds on, not only macOS.

use std::path::PathBuf;

use super::*;
use crate::error::LaunchEnd;
use crate::manager::{Exit, State};
use crate::spec::{Id, Restart};

/// A `launchctl print` body shaped like the real thing: tab-indented
/// `key = value` lines, with header fields (`active count`, `path`, `type`)
/// ahead of `state`, and `pid` further down still — [`classify`]'s two
/// fields of interest are not adjacent in the real output.
fn print_body(state: &str, pid: Option<u32>) -> String {
    let pid_line = match pid {
        Some(pid) => format!("\tpid = {pid}\n"),
        None => String::new(),
    };
    format!(
        "system/com.example.daemon = {{\n\
         \tactive count = 1\n\
         \tpath = /Library/LaunchDaemons/com.example.daemon.plist\n\
         \ttype = LaunchDaemon\n\
         \tstate = {state}\n\
         \n\
         \tprogram = /usr/local/bin/example-daemon\n\
         {pid_line}\
         }}\n"
    )
}

// classify ============================================================================================================

#[skuld::test]
fn running_is_running() {
    assert_eq!(classify(&print_body("running", Some(4242))).0, State::Running);
}

#[skuld::test]
fn xpcproxy_with_a_pid_is_running() {
    // The exact shape all 10 observed CI failures had.
    let body = print_body("xpcproxy", Some(39459));
    assert!(body.contains("active count = 1"));
    assert!(body.contains("state = xpcproxy"));
    assert!(body.contains("pid = 39459"));
    assert_eq!(classify(&body).0, State::Running);
}

#[skuld::test]
fn trampoline_with_a_pid_is_running() {
    assert_eq!(classify(&print_body("trampoline", Some(9001))).0, State::Running);
}

#[skuld::test]
fn xpcproxy_without_a_pid_is_unknown() {
    // Never observed in the 580-iteration sample, so `Running` would claim
    // more than was measured.
    assert_eq!(classify(&print_body("xpcproxy", None)).0, State::Unknown);
}

#[skuld::test]
fn not_running_is_stopped() {
    assert_eq!(classify(&print_body("not running", None)).0, State::Stopped);
}

#[skuld::test]
fn exited_is_stopped() {
    assert_eq!(classify(&print_body("exited", None)).0, State::Stopped);
}

#[skuld::test]
fn spawn_scheduled_is_unknown() {
    assert_eq!(classify(&print_body("spawn scheduled", None)).0, State::Unknown);
}

#[skuld::test]
fn an_unrecognised_state_is_unknown_not_stopped() {
    // A future macOS growing a new `state = ` value must only make goetia
    // vaguer, never wrong.
    assert_eq!(classify(&print_body("someday-new-apple-state", None)).0, State::Unknown);
}

#[skuld::test]
fn a_body_with_no_state_line_is_unknown() {
    let body = "system/com.example.daemon = {\n\tactive count = 1\n}\n";
    assert_eq!(classify(body).0, State::Unknown);
}

#[skuld::test]
fn the_pid_is_returned_alongside_every_state() {
    assert_eq!(classify(&print_body("not running", Some(4242))).1, Some(4242));
    assert_eq!(
        classify(&print_body("someday-new-apple-state", Some(4242))).1,
        Some(4242)
    );
}

// Evidence ============================================================================================================

#[skuld::test]
fn queued_or_running_accepts_a_queued_start_and_a_running_job() {
    let shown = |body: &str| Evidence::QueuedOrRunning.shown_by(body);
    assert!(shown(&print_body("spawn scheduled", None)));
    assert!(shown(&print_body("running", Some(4242))));
    assert!(shown(&print_body("xpcproxy", Some(39459))));
}

#[skuld::test]
fn no_evidence_accepts_any_other_reading() {
    for evidence in [Evidence::Queued, Evidence::QueuedOrRunning] {
        let shown = |body: &str| evidence.shown_by(body);
        assert!(!shown(&print_body("not running", None)), "{evidence:?}");
        assert!(!shown(&print_body("exited", None)), "{evidence:?}");
        assert!(!shown(&print_body("xpcproxy", None)), "{evidence:?}");
        assert!(!shown(&print_body("someday-new-apple-state", None)), "{evidence:?}");
        assert!(
            !shown("system/com.example.daemon = {\n\tactive count = 1\n}\n"),
            "{evidence:?}"
        );
        assert!(!shown(""), "{evidence:?}");
    }
}

#[skuld::test]
fn queued_accepts_only_a_queued_start() {
    assert!(Evidence::Queued.shown_by(&print_body("spawn scheduled", None)));
    assert!(!Evidence::Queued.shown_by(&print_body("running", Some(4242))));
    assert!(!Evidence::Queued.shown_by(&print_body("xpcproxy", Some(39459))));
}

// find_field ==========================================================================================================

#[skuld::test]
fn find_field_extracts_a_launchctl_print_style_line() {
    let text = "system/foo = {\n\tstate = running\n\tpid = 4242\n}\n";
    assert_eq!(find_field(text, "state"), Some("running"));
    assert_eq!(find_field(text, "pid"), Some("4242"));
}

#[skuld::test]
fn find_field_returns_none_for_a_missing_key() {
    let text = "system/foo = {\n\tstate = running\n}\n";
    assert_eq!(find_field(text, "pid"), None);
}

/// Neither a job's argument, which can hold any one line of text, nor a field of a block (`resource coalition` has a
/// `state` of its own) is a field of the job.
#[skuld::test]
fn find_field_reads_only_the_jobs_own_lines() {
    let body = "system/foo = {\n\
                \targuments = {\n\
                \t\t/bin/sh\n\
                \t\t-c\n\
                \t\tpid = 5\n\
                \t\tstate = running\n\
                \t\tlast exit code = 9\n\
                \t}\n\
                \n\
                \tstate = not running\n\
                \tlast exit code = 3\n\
                \n\
                \tresource coalition = {\n\
                \t\tstate = active\n\
                \t\tID = 7\n\
                \t}\n\
                }\n";
    assert_eq!(find_field(body, "pid"), None);
    assert_eq!(find_field(body, "state"), Some("not running"));
    assert_eq!(find_field(body, "last exit code"), Some("3"));
    assert_eq!(find_field(body, "ID"), None);
    assert_eq!(classify(body), (State::Stopped, None));
}

// kickstart_pid =======================================================================================================

/// The measured shape: `kickstart -p` writes the bare decimal pid and a
/// newline, and nothing else.
#[skuld::test]
fn kickstart_pid_reads_the_bare_decimal_form() {
    assert_eq!(kickstart_pid("4766\n"), Some(4766));
}

#[skuld::test]
fn kickstart_pid_rejects_empty_and_non_numeric_output() {
    assert_eq!(kickstart_pid(""), None);
    assert_eq!(kickstart_pid("\n"), None);
    assert_eq!(kickstart_pid("not a pid\n"), None);
    assert_eq!(kickstart_pid("4766 spawned\n"), None);
}

/// The rule the whole guard exists for. A prefix of a pid parses as a
/// *different* pid, and quite possibly a live one: `"4766\n"` cut mid-write
/// to `"47"` reads as `47`, and nothing about that number looks wrong. So the
/// whole `<digits>\n` line has to be present, or there is no confirmation —
/// otherwise the clock picks which process `start` claims it launched.
#[skuld::test]
fn kickstart_pid_rejects_a_truncated_line() {
    assert_eq!(kickstart_pid("47"), None);
    assert_eq!(kickstart_pid("4766"), None);
}

// tearing_down ========================================================================================================

/// The measured shape of a job whose `bootout` has returned and whose process has not exited.
#[skuld::test]
fn a_sigtermed_job_is_being_torn_down() {
    assert!(tearing_down(&print_body("SIGTERMed", Some(4242))));
    assert!(tearing_down(&print_body("SIGTERMed", None)));
}

/// Any other state, one this code does not recognise included, is a loaded job: a `start` does not
/// wait on something it cannot identify.
#[skuld::test]
fn any_other_state_is_not_a_job_being_torn_down() {
    for state in [
        "running",
        "not running",
        "exited",
        "spawn scheduled",
        "xpcproxy",
        "someday-new-apple-state",
    ] {
        assert!(!tearing_down(&print_body(state, Some(4242))), "{state}");
    }
    assert!(!tearing_down("no state line at all\n"));
}

// A task's `print` ====================================================================================================

/// A `print` body of a task's job: the header, the `state` and, where the job holds a process, its
/// `pid`, then `runs`, the result line (`result` is the whole line without its tab and newline) and
/// `started suspended`. The result line and the pid sit well apart, as in the real output.
fn task_print(state: &str, pid: Option<u32>, result: &str, suspended: Option<bool>) -> String {
    let pid_line = pid.map(|pid| format!("\tpid = {pid}\n")).unwrap_or_default();
    let suspended_line = suspended
        .map(|held| format!("\tstarted suspended = {}\n", u8::from(held)))
        .unwrap_or_default();
    format!(
        "system/com.example.task = {{\n\
         \tactive count = 1\n\
         \tpath = /Library/LaunchDaemons/com.example.task.plist\n\
         \ttype = LaunchDaemon\n\
         \tstate = {state}\n\
         \n\
         \tprogram = /usr/local/bin/example-task\n\
         \truns = 3\n\
         {pid_line}\
         \t{result}\n\
         {suspended_line}\
         }}\n"
    )
}

// classify_task -------------------------------------------------------------------------------------------------------

#[skuld::test]
fn classify_task_reads_spawn_scheduled_as_running_and_exited_as_stopped() {
    let queued = task_print("spawn scheduled", None, "last exit code = 0", None);
    // A start launchd has accepted and not yet forked: no pid, and a task is `Running` for it.
    assert_eq!(classify_task(&queued), (State::Running, None));
    // A service reads the same body as `Unknown`; it is the task's reading that differs.
    assert_eq!(classify(&queued), (State::Unknown, None));

    for state in ["exited", "not running"] {
        let body = task_print(state, None, "last exit code = 0", None);
        assert_eq!(classify_task(&body), (State::Idle, None), "{state}");
        assert_eq!(classify(&body), (State::Stopped, None), "{state}");
    }
}

#[skuld::test]
fn classify_task_keeps_every_other_reading_of_classify() {
    let running = task_print("running", Some(4242), "last exit code = 0", None);
    assert_eq!(classify_task(&running), (State::Running, Some(4242)));
    let starting = task_print("xpcproxy", Some(39459), "last exit code = 0", None);
    assert_eq!(classify_task(&starting), (State::Running, Some(39459)));
    for body in [
        task_print("xpcproxy", None, "last exit code = 0", None),
        task_print("someday-new-apple-state", None, "last exit code = 0", None),
        "system/com.example.task = {\n\tactive count = 1\n}\n".to_string(),
    ] {
        assert_eq!(classify_task(&body), classify(&body), "{body}");
        assert_eq!(classify_task(&body).0, State::Unknown, "{body}");
    }
}

// last_result ---------------------------------------------------------------------------------------------------------

/// The result line in each form P4 measured, read from a body as `print` gives it.
#[skuld::test]
fn last_result_reads_each_form_from_a_real_print() {
    let cases = [
        ("last exit code = 0", Some(Exit::Code(0))),
        ("last exit code = 3", Some(Exit::Code(3))),
        ("last exit code = 78: EX_CONFIG", Some(Exit::Code(78))),
        ("last terminating signal = Terminated: 15", Some(Exit::Signal(15))),
        ("last terminating signal = Killed: 9", Some(Exit::Signal(9))),
        ("last exit code = (never exited)", None),
    ];
    for (line, expected) in cases {
        let body = task_print("not running", None, line, None);
        assert_eq!(last_result(&body), expected, "{line}");
    }
}

/// While a run is in flight (a `pid` line) the result line is the run before's, and that is what is read.
#[skuld::test]
fn last_result_of_a_running_job_is_the_previous_runs() {
    let body = task_print("running", Some(4242), "last terminating signal = Killed: 9", None);
    assert_eq!(last_result(&body), Some(Exit::Signal(9)));
    let first = task_print("running", Some(4242), "last exit code = (never exited)", None);
    assert_eq!(last_result(&first), None);
}

#[skuld::test]
fn a_body_with_no_result_line_has_no_result() {
    assert_eq!(last_result("system/com.example.task = {\n\tstate = running\n}\n"), None);
    assert_eq!(last_result(""), None);
}

// has_process ---------------------------------------------------------------------------------------------------------

#[skuld::test]
fn has_process_reads_the_pid_for_every_state() {
    for state in [
        "running",
        "xpcproxy",
        "trampoline",
        "SIGTERMed",
        "someday-new-apple-state",
    ] {
        let body = task_print(state, Some(4242), "last exit code = 0", None);
        assert_eq!(has_process(&body), Some(4242), "{state}");
    }
    for state in ["spawn scheduled", "not running", "exited"] {
        let body = task_print(state, None, "last exit code = 0", None);
        assert_eq!(has_process(&body), None, "{state}");
    }
    assert_eq!(has_process(""), None);
}

// spawn_scheduled -----------------------------------------------------------------------------------------------------

#[skuld::test]
fn spawn_scheduled_is_the_state_line_alone() {
    assert!(spawn_scheduled(&task_print(
        "spawn scheduled",
        None,
        "last exit code = 0",
        None
    )));
    for state in [
        "running",
        "not running",
        "exited",
        "xpcproxy",
        "someday-new-apple-state",
    ] {
        assert!(
            !spawn_scheduled(&task_print(state, None, "last exit code = 0", None)),
            "{state}"
        );
    }
    assert!(!spawn_scheduled(""));
}

// exit_of -------------------------------------------------------------------------------------------------------------

/// A kqueue `NOTE_EXITSTATUS` event's data is a `wait(2)` status: the exit code is its second byte, and a
/// signal the low seven bits, with bit 7 for a core dump.
#[skuld::test]
fn exit_of_decodes_exited_and_signalled() {
    assert_eq!(exit_of(768), Exit::Code(3));
    assert_eq!(exit_of(0), Exit::Code(0));
    assert_eq!(exit_of(255 << 8), Exit::Code(255));
    assert_eq!(exit_of(15), Exit::Signal(15));
    assert_eq!(
        exit_of(9 | 0x80),
        Exit::Signal(9),
        "a core dump is the signal that caused it"
    );
}

// launch_of -----------------------------------------------------------------------------------------------------------

const TA: u64 = 1_000;
const PID: u32 = 4242;

fn id() -> Id {
    Id::try_from("frpc").expect("an id")
}

/// `launch_of` of a process that started at `started` and then stood as `then`.
fn launch(then: Then, started: u64) -> std::result::Result<Launch, Error> {
    launch_of(started, then, TA, &id(), PID)
}

/// The error a launch that ends the run carries.
fn ends(launch: std::result::Result<Launch, Error>) -> Error {
    match launch {
        Err(error) => error,
        Ok(other) => panic!("the run was to end, got {other:?}"),
    }
}

/// Whether `error` is the stranded hold, which says a hold is pending.
fn is_stranded(error: &Error) -> bool {
    matches!(error, Error::Step { what, .. } if what.starts_with("`launchctl debug` held the next launch of `frpc`"))
}

/// A process that is alive after its exec is told by two kernel facts: whether it is stopped, and whether
/// it started after `ta`, the time read after our `debug` returned. Stopped is a held launch, and one that
/// started after `ta` began after our `debug` too.
#[skuld::test]
fn launch_of_tells_our_held_launch_from_an_older_one_taking_a_hold_or_not() {
    let alive = |stopped| Then::Process { stopped };
    assert!(matches!(launch(alive(true), TA + 1), Ok(Launch::Held)));
    assert!(
        matches!(launch(alive(true), TA), Ok(Launch::TookHold)),
        "a start at ta is not after it"
    );
    assert!(matches!(launch(alive(true), TA - 1), Ok(Launch::TookHold)));
    assert!(matches!(launch(alive(false), TA), Ok(Launch::InFlight)));
    assert!(matches!(launch(alive(false), 1), Ok(Launch::InFlight)));
}

/// Our own launch that is running and not held was started by our `kickstart` with no hold on it: not
/// followed, and no hold is pending, so nothing is stranded.
#[skuld::test]
fn our_launch_that_is_running_is_unfollowed_and_strands_nothing() {
    let e = ends(launch(Then::Process { stopped: false }, TA + 1));

    assert!(!is_stranded(&e), "{e:?}");
    assert!(
        matches!(&e, Error::RunUnrecorded { id, reason, .. }
            if id == "frpc" && reason.contains(&format!("launched process {PID} with no hold on it"))),
        "{e:?}"
    );
    assert!(e.is_indeterminate(), "exit 4: {e:?}");
}

/// A launch that started at or before `ta` is not this run's, so however it ended, `run` makes another
/// pass: it never ends the run.
#[skuld::test]
fn an_older_launch_that_is_gone_starts_another_pass() {
    for started in [1, TA - 1, TA] {
        for status in [None, Some(3 << 8)] {
            assert!(
                matches!(launch(Then::Gone(status), started), Ok(Launch::Ended)),
                "gone with {status:?}, started at {started}"
            );
        }
    }
}

/// A launch that started after `ta` is `run`'s own: gone at the path read, exited before its first exec
/// or gone at the stopped read, it ended before goetia could follow it. It is one error whichever it was,
/// with the status of the process where the watch kept one, and not the stranded hold: a launch that ends
/// in `xpcproxy` consumes the hold it took (KB, "macOS - A held launch killed in xpcproxy consumes its hold,
/// and the next launch is not held").
#[skuld::test]
fn our_launch_that_is_gone_ended_before_goetia_could_follow_it() {
    for (status, said) in [
        (None, ""),
        (Some(3 << 8), " (the process's status: exit code 3)"),
        (Some(9), " (the process's status: signal 9)"),
    ] {
        let e = ends(launch(Then::Gone(status), TA + 1));

        assert!(!is_stranded(&e), "{e:?}");
        let expected = format!("its launch ended before goetia could follow it{said}: ");
        assert!(
            matches!(&e, Error::RunUnrecorded { id, reason, .. } if id == "frpc" && reason.starts_with(&expected)),
            "{e:?}"
        );
        assert!(e.is_indeterminate(), "exit 4: {e:?}");
    }
}

/// No start time: the pid was gone when it was registered, or at the read of its start. Whose launch it was
/// is not known, so the run ends in doubt, in the stranded hold.
#[skuld::test]
fn a_launch_with_no_start_time_is_in_doubt_in_the_stranded_hold() {
    let e = launch_unknown(&id(), PID);

    assert!(is_stranded(&e), "{e:?}");
    assert!(
        matches!(&e, Error::Step { source, .. }
            if matches!(&**source, Error::RequestInDoubt { request, reached: true, .. }
                if request == "launchctl kickstart -p system/frpc")),
        "{e:?}"
    );
    assert!(e.is_indeterminate(), "exit 4: {e:?}");
}

/// A pid `launchctl procinfo` does not name as the job's launch is another process's: the same end as a
/// pid that was gone, whenever it started and whether or not it is stopped.
#[skuld::test]
fn a_pid_that_is_another_process_is_in_doubt_in_the_stranded_hold() {
    for started in [1, TA, TA + 1] {
        let e = ends(launch(Then::Stranger, started));

        assert!(is_stranded(&e), "started at {started}: {e:?}");
        assert!(
            matches!(&e, Error::Step { source, .. } if matches!(**source, Error::RequestInDoubt { .. })),
            "{e:?}"
        );
        assert!(e.is_indeterminate(), "exit 4: {e:?}");
    }
}

// printed_job =========================================================================================================

/// A body recorded by a probe on a GitHub macOS runner, under the name the probe gave it.
macro_rules! recorded {
    ($name:literal) => {
        include_str!(concat!("testdata/goetia.probe.", $name, ".txt"))
    };
}

fn awaits_program(label: &str) -> PrintedJob {
    PrintedJob::HeldBack {
        by: PenaltyBox::Program(the_program(label).into()),
        past: past_of(&the_program(label), 1, ended_78()),
    }
}

fn the_program(label: &str) -> String {
    format!("/private/tmp/ltq/goetia.probe.{label}/program")
}

fn ended_78() -> Option<End> {
    Some(End::Exit(Exit::Code(78)))
}

fn past(launches: u32, ended: Option<End>) -> Past {
    Past {
        launches: Some(launches),
        ended,
        launched: Launched::default(),
    }
}

/// [`past`] of a job that runs `program` in no `cwd` of its own.
fn past_of(program: &str, launches: u32, ended: Option<End>) -> Past {
    Past {
        launched: Launched {
            program: Some(program.into()),
            cwd: None,
        },
        ..past(launches, ended)
    }
}

#[skuld::test]
fn printed_job_reads_each_recorded_body() {
    let cases = [
        (
            "a missing program, always",
            recorded!("ltq.q1a.missing.always.1.print-boxed"),
            awaits_program("ltq.q1a.missing.always.1"),
        ),
        (
            "a missing program, on-failure",
            recorded!("ltq.q1a.missing.onfailure.1.print-boxed"),
            awaits_program("ltq.q1a.missing.onfailure.1"),
        ),
        (
            "a missing program, never",
            recorded!("ltq.q1a.missing.never.1.print-boxed"),
            awaits_program("ltq.q1a.missing.never.1"),
        ),
        (
            "an account that is gone",
            recorded!("mm19.nouser.never.l0.1.print-after"),
            PrintedJob::HeldBack {
                by: PenaltyBox::Account("mm19nouser1".to_string()),
                past: past_of("/bin/sleep", 1, ended_78()),
            },
        ),
        (
            "a missing interpreter, never",
            recorded!("lt.nointerp.never.l0.early.1.print-after"),
            PrintedJob::NoProcess {
                past: past_of(
                    "/private/tmp/ltp/goetia.probe.lt.nointerp.never.l0.early.1/nointerp-program",
                    1,
                    ended_78(),
                ),
                stopped: true,
            },
        ),
        (
            "a missing interpreter, on-failure",
            recorded!("lt.nointerp.onfailure.l1.early.1.print-after"),
            PrintedJob::NoProcess {
                past: past_of(
                    "/private/tmp/ltp/goetia.probe.lt.nointerp.onfailure.l1.early.1/nointerp-program",
                    2,
                    ended_78(),
                ),
                stopped: false,
            },
        ),
        (
            "a program that exited 78 itself",
            recorded!("lt.exit78.never.l0.early.1.print-after"),
            PrintedJob::NoProcess {
                past: past_of("/bin/sh", 1, ended_78()),
                stopped: true,
            },
        ),
        (
            "a missing library, never",
            recorded!("mo.dylib.never.1"),
            PrintedJob::NoProcess {
                past: past_of(
                    "/private/tmp/mo/goetia.probe.mo.dylib.never.1/program",
                    1,
                    Some(End::Other("OS_REASON_DYLD".to_string())),
                ),
                stopped: true,
            },
        ),
        (
            "a missing library, on-failure",
            recorded!("mo.dylib.onfailure.1"),
            PrintedJob::NoProcess {
                past: past_of(
                    "/private/tmp/mo/goetia.probe.mo.dylib.onfailure.1/program",
                    1,
                    Some(End::Other("OS_REASON_DYLD".to_string())),
                ),
                stopped: false,
            },
        ),
        (
            "loaded again",
            recorded!("ltq.q1a.missing.never.1.print-reload"),
            PrintedJob::NoProcess {
                past: past_of(&the_program("ltq.q1a.missing.never.1"), 0, None),
                stopped: true,
            },
        ),
        (
            "a launch before its exec",
            recorded!("ltq.q1a.missing.always.1.print-reload"),
            PrintedJob::Launching {
                past: past_of(&the_program("ltq.q1a.missing.always.1"), 0, None),
            },
        ),
        (
            "running, after a launch that could not",
            recorded!("ltq.q2.missing.never.1.print-unboxed"),
            PrintedJob::Running,
        ),
    ];
    for (what, body, expected) in cases {
        assert_eq!(printed_job(Some(body)), expected, "{what}");
    }
    assert_eq!(printed_job(None), PrintedJob::Absent);
}

/// Bodies nobody has recorded whole: a recorded one, edited.
#[skuld::test]
fn printed_job_reads_each_edited_body() {
    let boxed = recorded!("ltq.q1a.missing.never.1.print-boxed");
    let running = recorded!("ltq.q2.missing.never.1.print-unboxed");
    let edited = |body: &str, from: &str, to: &str| {
        assert!(body.contains(from), "{from:?} is in the recorded body");
        body.replacen(from, to, 1)
    };
    let exited_78 = recorded!("lt.exit78.never.l0.early.1.print-after");
    let with_end = |line: &str| edited(exited_78, "last exit code = 78: EX_CONFIG", line);
    let ended = |end| PrintedJob::NoProcess {
        past: past_of("/bin/sh", 1, end),
        stopped: true,
    };
    let cases = [
        (
            "an end with no code",
            with_end("last exit code = (abandoned)"),
            ended(Some(End::Other("(abandoned)".to_string()))),
        ),
        (
            "an end by a signal",
            with_end("last terminating signal = Killed: 9"),
            ended(Some(End::Exit(Exit::Signal(9)))),
        ),
        ("no end", with_end("last exit code = (never exited)"), ended(None)),
        (
            "a live launch beside the box, of which a probe kept only the summary",
            edited(boxed, "\truns = 1\n", "\truns = 1\n\tpid = 6300\n"),
            PrintedJob::Launching {
                past: past_of(&the_program("ltq.q1a.missing.never.1"), 0, ended_78()),
            },
        ),
        (
            "a box whose trigger goetia does not know",
            edited(boxed, "\"Executable\"", "\"SomeFutureKey\""),
            PrintedJob::HeldBack {
                by: PenaltyBox::Unexplained,
                past: past_of(&the_program("ltq.q1a.missing.never.1"), 1, ended_78()),
            },
        ),
        (
            "a box with no trigger",
            edited(boxed, "\tevent triggers = {", "\tevent whistles = {"),
            PrintedJob::HeldBack {
                by: PenaltyBox::Unexplained,
                past: past_of(&the_program("ltq.q1a.missing.never.1"), 1, ended_78()),
            },
        ),
        (
            "going away, and its process is there",
            edited(running, "state = running", "state = SIGTERMed"),
            PrintedJob::TearingDown,
        ),
        (
            "going away, and held back",
            edited(boxed, "state = spawn scheduled", "state = SIGTERMed"),
            PrintedJob::TearingDown,
        ),
    ];
    for (what, body, expected) in cases {
        assert_eq!(printed_job(Some(&body)), expected, "{what}");
    }
}

/// `print` lists the command's arguments, each on one line of any text.
#[skuld::test]
fn printed_job_reads_nothing_from_the_commands_arguments() {
    for argument in [
        "properties = penalty box",
        "\"Executable\" => \"/not/this\"",
        "pid = 7",
        "runs = 7",
        "last exit reason = OS_REASON_EXEC",
    ] {
        let with_argument = |body: &str| {
            let list = "\targuments = {\n";
            assert!(body.contains(list));
            body.replacen(list, &format!("{list}\t\t{argument}\n"), 1)
        };
        assert_eq!(
            printed_job(Some(&with_argument(recorded!("ltq.q1a.missing.never.1.print-reload")))),
            PrintedJob::NoProcess {
                past: past_of(&the_program("ltq.q1a.missing.never.1"), 0, None),
                stopped: true
            },
            "{argument}"
        );
        assert_eq!(
            printed_job(Some(&with_argument(recorded!("ltq.q1a.missing.never.1.print-boxed")))),
            awaits_program("ltq.q1a.missing.never.1"),
            "{argument}"
        );
    }
}

/// The directory is a line of its own, which only a job with a `cwd` has.
#[skuld::test]
fn printed_job_reads_what_was_launched() {
    let label = "mm19.nocwd.never.l0.1";
    let cases = [
        (
            recorded!("mm19.nocwd.never.l0.1.print-after"),
            "/bin/sleep",
            Some(format!("/private/tmp/mm19/goetia.probe.{label}/no-such-dir")),
        ),
        (recorded!("lt.exit78.never.l0.early.1.print-after"), "/bin/sh", None),
    ];
    for (body, program, cwd) in cases {
        let PrintedJob::NoProcess { past, .. } = printed_job(Some(body)) else {
            panic!("{body}");
        };
        let launched = Launched {
            program: Some(program.into()),
            cwd: cwd.map(PathBuf::from),
        };
        assert_eq!(past.launched, launched);
        let step = start_step(
            PrintedJob::NoProcess { past, stopped: true },
            LastRequest::Load,
            Restart::Never,
        );
        assert_eq!(step, StartStep::Done(StartVerdict::ExitCode78(launched)));
    }
}

// start_step ==========================================================================================================

const RESTARTS: [Restart; 3] = [Restart::Never, Restart::OnFailure, Restart::Always];

fn program() -> PenaltyBox {
    PenaltyBox::Program(PathBuf::from("/bin/x"))
}

fn account() -> PenaltyBox {
    PenaltyBox::Account("frp".to_string())
}

fn held_back() -> StartStep {
    StartStep::Done(StartVerdict::HeldBack)
}

fn unloaded() -> StartStep {
    StartStep::Done(StartVerdict::Unloaded)
}

/// The steps a start that waits can take, row by row: what `print` shows, the step while it is of launches before the
/// start, and the step once it is of a launch since, whether this start loaded the job or launchd launched it itself.
#[skuld::test]
fn a_start_that_waits_decides_from_what_print_shows() {
    use PrintedJob::{Absent, HeldBack, Launching, NoProcess, Running, TearingDown};
    use StartStep::{Done, ReadAgain, Reload};
    let started = || Done(StartVerdict::Started);
    let not_started = |end| Done(StartVerdict::NotStarted(end));
    let cannot_run = || Done(StartVerdict::ExitCode78(Launched::default()));

    let states = [(Running, started()), (TearingDown, unloaded()), (Absent, unloaded())];
    for (job, expected) in states {
        for restart in RESTARTS {
            for asked in [
                LastRequest::Nothing { past: Some(1) },
                LastRequest::Nothing { past: None },
                LastRequest::Load,
                LastRequest::Kickstart,
            ] {
                let step = start_step(job.clone(), asked, restart);
                assert_eq!(step, expected, "{job:?} after {asked:?}, {restart:?}");
            }
        }
    }

    type Shown = fn(Past) -> PrintedJob;
    let by_program: Shown = |past| HeldBack { by: program(), past };
    let by_account: Shown = |past| HeldBack { by: account(), past };
    let unexplained: Shown = |past| HeldBack {
        by: PenaltyBox::Unexplained,
        past,
    };
    let launching: Shown = |past| Launching { past };
    let stopped: Shown = |past| NoProcess { past, stopped: true };
    // launchd holds a start of it, or shows a state goetia does not know.
    let scheduled: Shown = |past| NoProcess { past, stopped: false };
    let code = |n| Some(End::Exit(Exit::Code(n)));
    let signal = |n| Some(End::Exit(Exit::Signal(n)));
    let words = |words: &str| Some(End::Other(words.to_string()));
    let other_end = |words: &str| Done(StartVerdict::OtherEnd(words.to_string()));

    let launches = [
        (
            by_program,
            code(78),
            Reload,
            not_started(LaunchEnd::CannotExecute { path: "/bin/x".into() }),
        ),
        (
            by_account,
            code(78),
            Reload,
            not_started(LaunchEnd::NoAccount { name: "frp".into() }),
        ),
        (unexplained, code(78), Reload, held_back()),
        (launching, None, ReadAgain, ReadAgain),
        (launching, code(0), ReadAgain, started()),
        (launching, code(3), ReadAgain, started()),
        (launching, signal(9), ReadAgain, started()),
        (launching, code(78), ReadAgain, cannot_run()),
        (launching, words("OS_REASON_DYLD"), ReadAgain, started()),
        (
            launching,
            words("OS_REASON_EXEC"),
            ReadAgain,
            other_end("OS_REASON_EXEC"),
        ),
        (stopped, code(0), Reload, started()),
        (stopped, signal(9), Reload, started()),
        // A signal of that number is no exit code.
        (stopped, signal(78), Reload, started()),
        (stopped, code(78), Reload, cannot_run()),
        (stopped, words("OS_REASON_DYLD"), Reload, started()),
        (
            stopped,
            words("OS_REASON_CODESIGNING"),
            Reload,
            other_end("OS_REASON_CODESIGNING"),
        ),
        (stopped, words("OS_REASON_EXEC"), Reload, other_end("OS_REASON_EXEC")),
        // launchd does not word every reason `OS_REASON_...`.
        (stopped, words("(unknown)"), Reload, other_end("(unknown)")),
        (
            stopped,
            words("EXEC_EXIT_REASON_FAIRPLAY_DECRYPT"),
            Reload,
            other_end("EXEC_EXIT_REASON_FAIRPLAY_DECRYPT"),
        ),
        (stopped, words("(abandoned)"), Reload, other_end("(abandoned)")),
        (scheduled, code(0), ReadAgain, started()),
        (scheduled, code(3), ReadAgain, started()),
        (scheduled, signal(9), ReadAgain, started()),
        (scheduled, code(78), ReadAgain, cannot_run()),
        (scheduled, words("OS_REASON_DYLD"), ReadAgain, started()),
        (scheduled, words("(abandoned)"), ReadAgain, other_end("(abandoned)")),
    ];
    for (shown, ended, before, since) in launches {
        for restart in RESTARTS {
            for (asked, launches, expected) in [
                (LastRequest::Nothing { past: Some(1) }, 1, &before),
                (LastRequest::Nothing { past: Some(1) }, 2, &since),
                (LastRequest::Load, 1, &since),
                (LastRequest::Kickstart, 1, &since),
            ] {
                let job = shown(past(launches, ended.clone()));
                let step = start_step(job.clone(), asked, restart);
                assert_eq!(&step, expected, "{job:?} after {asked:?}, {restart:?}");
            }
        }
    }
}

/// An end is dated only when both this body and the first read's have `runs`.
#[skuld::test]
fn an_end_without_a_date_decides_nothing() {
    use PrintedJob::{HeldBack, Launching, NoProcess};
    use StartStep::{ReadAgain, Reload};
    let ended = Some(End::Exit(Exit::Code(3)));
    let undated = Past {
        launches: None,
        ..past(0, ended.clone())
    };
    let nothing_asked = |past| LastRequest::Nothing { past };
    for (asked, past) in [
        (nothing_asked(Some(1)), undated.clone()),
        (nothing_asked(None), undated.clone()),
        (nothing_asked(None), past(2, ended)),
    ] {
        let no_process = |stopped| NoProcess {
            past: past.clone(),
            stopped,
        };
        let by = program();
        for (job, expected) in [
            (no_process(false), ReadAgain),
            (no_process(true), Reload),
            (Launching { past: past.clone() }, ReadAgain),
            (HeldBack { by, past: past.clone() }, Reload),
        ] {
            for restart in RESTARTS {
                let step = start_step(job.clone(), asked, restart);
                assert_eq!(step, expected, "{job:?} after {asked:?}, {restart:?}");
            }
        }
    }
    for stopped in [true, false] {
        let job = NoProcess {
            past: undated.clone(),
            stopped,
        };
        let step = start_step(job, LastRequest::Kickstart, Restart::Never);
        assert_eq!(step, ReadAgain, "stopped: {stopped}, after a kickstart");
    }
}

/// The rows of the table for a job with no launch yet. launchd makes the first launch of the others itself, and one
/// `kickstart` is enough for `never`.
#[skuld::test]
fn a_start_kicks_only_a_never_job_that_it_has_just_loaded() {
    use StartStep::{Kick, ReadAgain, Reload};
    for (stopped, evidence, found) in [
        (true, Evidence::QueuedOrRunning, Reload),
        (false, Evidence::Queued, ReadAgain),
    ] {
        for (restart, loaded) in [
            (Restart::Never, Kick(evidence)),
            (Restart::OnFailure, ReadAgain),
            (Restart::Always, ReadAgain),
        ] {
            for (asked, expected) in [
                (LastRequest::Nothing { past: Some(0) }, &found),
                (LastRequest::Load, &loaded),
                (LastRequest::Kickstart, &ReadAgain),
            ] {
                let job = PrintedJob::NoProcess {
                    past: past(0, None),
                    stopped,
                };
                let step = start_step(job, asked, restart);
                assert_eq!(&step, expected, "stopped: {stopped}, after {asked:?}, {restart:?}");
            }
        }
    }
}

/// `--timeout 0`: whatever ended before, launchd is asked once, and the job is loaded again only where a `kickstart`
/// could start nothing.
#[skuld::test]
fn a_start_that_does_not_wait_decides_from_what_print_shows() {
    use PrintedJob::{Absent, HeldBack, Launching, NoProcess, Running, TearingDown};
    use StartStep::{Done, Kick, Reload};
    let requested = || Done(StartVerdict::Requested);
    let any = &RESTARTS[..];
    let itself = &[Restart::OnFailure, Restart::Always][..];
    let past = || past(1, Some(End::Exit(Exit::Code(3))));
    let nothing = LastRequest::Nothing { past: Some(1) };
    let held_back = || HeldBack {
        by: program(),
        past: past(),
    };
    let stopped = |stopped| NoProcess { past: past(), stopped };

    let cases = [
        (Running, nothing, any, requested()),
        (Launching { past: past() }, nothing, any, requested()),
        (TearingDown, nothing, any, unloaded()),
        (Absent, nothing, any, unloaded()),
        (held_back(), nothing, any, Reload),
        (stopped(true), nothing, any, Kick(Evidence::QueuedOrRunning)),
        (stopped(false), nothing, any, Kick(Evidence::Queued)),
        (Running, LastRequest::Load, any, requested()),
        (Launching { past: past() }, LastRequest::Load, any, requested()),
        (TearingDown, LastRequest::Load, any, unloaded()),
        (Absent, LastRequest::Load, any, unloaded()),
        (held_back(), LastRequest::Load, any, requested()),
        (stopped(true), LastRequest::Load, itself, requested()),
        (
            stopped(true),
            LastRequest::Load,
            &[Restart::Never][..],
            Kick(Evidence::QueuedOrRunning),
        ),
    ];
    for (job, asked, restarts, expected) in cases {
        for &restart in restarts {
            let step = request_step(job.clone(), asked, restart);
            assert_eq!(step, expected, "{job:?} after {asked:?}, {restart:?}");
        }
    }
}
