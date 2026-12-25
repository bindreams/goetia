//! A service's `start` over a scripted `launchctl`, which is asked exactly what each table states, in its order.
//! Nothing here touches the system's own directories or services.

use std::path::{Path, PathBuf};

use skuld::temp_dir;

use super::super::manager_tests::{
    Answer, BOXED, DONE, GONE, LAUNCHING, NOT_LOADED, NOT_RUNNING, REFUSED, RUNNING, SIGTERMED, SPAWN_SCHEDULED,
    UNREADABLE, answer, cut_print, launchd_over, marked_plist_of, marked_plist_restarting, never_installed, reserved,
};
use super::*;
use crate::backend::Backend as _;
use crate::backend::Identity;
use crate::backend::client::ClientError;
use crate::backend::client::fake::{Entry, Fake, exited, fail, reply};
use crate::backend::launchd::generate;
use crate::error::{LaunchEnd, StartDoubt};
use crate::spec::{DaemonSpec, ServiceSpec};

// Fixtures ============================================================================================================

const RESTARTS: [Restart; 3] = [Restart::Never, Restart::OnFailure, Restart::Always];

/// A budget that waits, and has run out by the time anything reads its deadline.
const SPENT: Budget = Budget::Bounded(Duration::from_nanos(1));

const BOXED_FOR_ACCOUNT: Answer = (
    0,
    include_str!("../testdata/goetia.probe.mm19.nouser.never.l0.1.print-after.txt"),
    "",
);
const BOXED_UNEXPLAINED: Answer = (
    0,
    "\tstate = spawn scheduled\n\truns = 1\n\tlast exit code = 78: EX_CONFIG\n\tproperties = penalty box | system service\n",
    "",
);
const EXITED_0: Answer = (0, "\tstate = not running\n\truns = 1\n\tlast exit code = 0\n", "");
const EXITED_3: Answer = (0, "\tstate = not running\n\truns = 1\n\tlast exit code = 3\n", "");
const KILLED: Answer = (
    0,
    "\tstate = not running\n\truns = 1\n\tlast terminating signal = Killed: 9\n",
    "",
);
const CANNOT_RUN: Answer = (
    0,
    "\tstate = not running\n\truns = 1\n\tlast exit code = 78: EX_CONFIG\n",
    "",
);
/// The recorded body of a job that exited 78, with an end that a macOS runner has not recorded.
fn ended_with(line: &str) -> Entry {
    let body = include_str!("../testdata/goetia.probe.lt.exit78.never.l0.early.1.print-after.txt");
    let recorded = "last exit code = 78: EX_CONFIG";
    assert!(body.contains(recorded));
    reply(&["print"], exited(0, &body.replacen(recorded, line, 1), ""))
}
/// A job that launchd is about to launch for the first time, and one it is about to launch again after a launch that
/// exited 3.
const SCHEDULED: Answer = (
    0,
    "\tstate = spawn scheduled\n\truns = 0\n\tlast exit code = (never exited)\n",
    "",
);
const SCHEDULED_AFTER_3: Answer = (0, "\tstate = spawn scheduled\n\truns = 1\n\tlast exit code = 3\n", "");
/// The ends of a second launch.
const EXITED_3_AGAIN: Answer = (0, "\tstate = spawn scheduled\n\truns = 2\n\tlast exit code = 3\n", "");
const CANNOT_RUN_AGAIN: Answer = (
    0,
    "\tstate = spawn scheduled\n\truns = 2\n\tlast exit code = 78: EX_CONFIG\n",
    "",
);
/// The next launch, not at its exec yet, after one that exited 3.
const LAUNCHING_AFTER_3: Answer = (
    0,
    "\tstate = xpcproxy\n\truns = 2\n\tpid = 4242\n\tlast exit code = 3\n",
    "",
);
const LAUNCHING_AFTER_78: Answer = (
    0,
    "\tstate = xpcproxy\n\truns = 2\n\tpid = 4242\n\tlast exit code = 78: EX_CONFIG\n",
    "",
);

/// `start` of the never-installed service over `calls`, each of which is made.
fn start(restart: Restart, budget: Budget, calls: impl IntoIterator<Item = Entry>) -> Result<()> {
    let fake = Fake::new(calls);
    let started = launchd_over(fake.clone()).start(
        marked_plist_restarting(&never_installed(), restart),
        budget,
        &mut reserved(&[Step::Start]),
    );
    fake.assert_spent(&format!("{restart:?}, {budget:?}, which ended {started:?}"));
    started
}

/// The calls of `parts`, in order.
fn calls<const N: usize>(parts: [Vec<Entry>; N]) -> Vec<Entry> {
    parts.into_iter().flatten().collect()
}

/// A `print` for each of `bodies`.
fn shows<const N: usize>(bodies: [Answer; N]) -> Vec<Entry> {
    bodies.map(|body| answer("print", body)).into()
}

/// The load of a job launchd does not have.
fn loads() -> Vec<Entry> {
    vec![answer("print", NOT_LOADED), answer("bootstrap", DONE)]
}

/// The reload, over a job that takes a while to go.
fn reloads() -> Vec<Entry> {
    vec![
        answer("bootout", DONE),
        answer("print", SIGTERMED),
        answer(GONE.0, GONE.1),
        answer("bootstrap", DONE),
    ]
}

/// The launch `restart` has once the job is loaded: the one of a `kickstart -p`, whose pid is not looked at, or
/// launchd's own.
fn launches(restart: Restart) -> Vec<Entry> {
    match restart {
        Restart::Never => {
            let kickstart = reply(&["kickstart", "-p"], exited(0, "4766\n", ""));
            calls([shows([NOT_RUNNING]), vec![kickstart]])
        }
        Restart::OnFailure | Restart::Always => vec![],
    }
}

/// The plain `kickstart`, whose second argument is the job.
fn requests_a_kick() -> Vec<Entry> {
    vec![reply(
        &["kickstart", "system/goetia-reaper-probe-never-installed"],
        exited(0, "", ""),
    )]
}

fn assert_ends(result: Result<()>, what: &str, expected: impl FnOnce(&Error) -> bool) {
    let e = result.expect_err(what);
    assert!(expected(e.cause()), "{what}: {e:?}");
}

fn no_program(e: &Error) -> bool {
    let expected = Path::new("/private/tmp/ltq/goetia.probe.ltq.q1a.missing.never.1/program");
    matches!(e, Error::NotStarted { account: StartAccount::Launch(LaunchEnd::CannotExecute { path }), .. }
        if path == expected)
}

fn no_account(e: &Error) -> bool {
    matches!(e, Error::NotStarted { account: StartAccount::Launch(LaunchEnd::NoAccount { name }), .. }
        if name == "mm19nouser1")
}

fn held_back(e: &Error) -> bool {
    matches!(
        e,
        Error::StartUnconfirmed {
            doubt: StartDoubt::HeldBack,
            ..
        }
    )
}

fn unconfirmed_78(e: &Error) -> bool {
    matches!(
        e,
        Error::StartUnconfirmed {
            doubt: StartDoubt::ExitCode78 { finding: None },
            ..
        }
    )
}

fn unloaded(e: &Error) -> bool {
    matches!(
        e,
        Error::StartUnconfirmed {
            doubt: StartDoubt::Unloaded,
            ..
        }
    )
}

fn timed_out(e: &Error) -> bool {
    matches!(e, Error::WaitTimeout { awaited: "running", .. })
}

/// A refused `bootstrap`, in a reload too, is a failure only of a job that is not shown to be loaded after it. The
/// refusal is then the error, whatever became of the reads.
#[skuld::test]
fn a_refused_load_goes_on_only_if_the_job_is_loaded() {
    let first_load = || shows([NOT_LOADED]);
    let reload = || calls([shows([EXITED_3]), vec![answer("bootout", DONE), answer(GONE.0, GONE.1)]]);
    let refusal = || vec![answer("bootstrap", REFUSED)];
    for restart in RESTARTS {
        for (load, what) in [(first_load as fn() -> _, "the first load"), (reload, "a reload")] {
            for reads in [shows([NOT_RUNNING]), shows([UNREADABLE, NOT_RUNNING])] {
                let what = format!("{restart:?}, {what}, {} reads", reads.len());
                let goes_on = calls([load(), refusal(), reads, launches(restart), shows([RUNNING])]);
                let started = start(restart, Budget::Unbounded, goes_on);
                assert!(started.is_ok(), "{what}: {started:?}");
            }
            for (reads, shown) in [
                (shows([NOT_LOADED]), "not loaded"),
                // The `bootstrap` can be refused because another program's `bootout` is not over.
                (shows([SIGTERMED]), "going away"),
                (shows([UNREADABLE, NOT_LOADED]), "a failure, then not loaded"),
                (shows([UNREADABLE, UNREADABLE]), "two failures"),
            ] {
                let what = format!("{restart:?}, {what}, {shown}");
                assert_ends(
                    start(restart, Budget::Unbounded, calls([load(), refusal(), reads])),
                    &what,
                    bootstrap_of,
                );
            }
        }
    }
}

/// The refusal of a `bootstrap` itself.
fn bootstrap_of(e: &Error) -> bool {
    matches!(e, Error::Command { command, .. } if command.starts_with("launchctl bootstrap"))
}

/// The failure of a `print` itself.
fn read_of(e: &Error) -> bool {
    matches!(e, Error::Command { command, .. } if command.starts_with("launchctl print"))
}

fn unreadable(e: &Error) -> bool {
    matches!(e, Error::StartUnconfirmed { doubt: StartDoubt::Unreadable(cause), .. } if read_of(cause))
}

// A job found loaded ==================================================================================================

#[skuld::test]
fn a_service_that_runs_already_is_asked_nothing() {
    for restart in RESTARTS {
        for budget in [Budget::Unbounded, SPENT] {
            let started = start(restart, budget, shows([RUNNING]));
            assert!(started.is_ok(), "{restart:?}, {budget:?}: {started:?}");
        }
    }
}

/// Whatever holds it back or stopped it, and whatever its last launch left: what `print` shows after the reload is of
/// a launch since this start.
#[skuld::test]
fn a_job_found_stopped_or_held_back_is_loaded_again() {
    for found in [
        BOXED,
        BOXED_FOR_ACCOUNT,
        BOXED_UNEXPLAINED,
        EXITED_0,
        KILLED,
        CANNOT_RUN,
        NOT_RUNNING,
    ] {
        for restart in RESTARTS {
            // Loading it is part of sending the request, so a spent budget changes nothing of it.
            for budget in [Budget::Unbounded, SPENT] {
                let started = start(
                    restart,
                    budget,
                    calls([shows([found]), reloads(), launches(restart), shows([RUNNING])]),
                );
                assert!(started.is_ok(), "{restart:?}, {budget:?} over {found:?}: {started:?}");
            }
        }
    }
}

/// The program ran and exited 3 once, and cannot run now. The 3 is still what `print` shows until the new launch
/// ends, so a start that read it as its own launch's end would be told as a success.
#[skuld::test]
fn the_end_of_a_launch_before_the_start_is_no_answer_to_it() {
    for restart in RESTARTS {
        let result = start(
            restart,
            Budget::Unbounded,
            calls([
                shows([EXITED_3]),
                reloads(),
                launches(restart),
                shows([LAUNCHING, CANNOT_RUN]),
            ]),
        );
        assert_ends(result, &format!("{restart:?}"), unconfirmed_78);
    }
}

/// launchd holds a start of the job already, so the start sends nothing: a `bootout` could end the daemon that launchd
/// has just launched. How that launch goes decides the start.
#[skuld::test]
fn a_job_that_launchd_is_about_to_launch_is_sent_nothing() {
    type Expected = Option<fn(&Error) -> bool>;
    let cases: [(&str, Answer, Answer, Expected); 7] = [
        ("runs", SCHEDULED_AFTER_3, RUNNING, None),
        ("runs, its first launch", SCHEDULED, RUNNING, None),
        ("ends with 3 again", SCHEDULED_AFTER_3, EXITED_3_AGAIN, None),
        (
            "ends with 78",
            SCHEDULED_AFTER_3,
            CANNOT_RUN_AGAIN,
            Some(unconfirmed_78),
        ),
        ("no program", SCHEDULED, BOXED, Some(no_program)),
        ("no account", SCHEDULED, BOXED_FOR_ACCOUNT, Some(no_account)),
        ("held back, unexplained", SCHEDULED, BOXED_UNEXPLAINED, Some(held_back)),
    ];
    for (what, found, shown, expected) in cases {
        for restart in RESTARTS {
            // The record of the launch before, as often as it is read, is no answer.
            let result = start(restart, Budget::Unbounded, shows([found, found, found, shown]));
            let what = format!("{restart:?}, {what}");
            match expected {
                None => assert!(result.is_ok(), "{what}: {result:?}"),
                Some(expected) => assert_ends(result, &what, expected),
            }
        }
    }
}

/// `print` shows the end of the launch before beside the process of the next, whose `runs` is one higher.
#[skuld::test]
fn the_end_of_the_launch_before_is_no_end_of_the_one_in_flight() {
    for restart in RESTARTS {
        let result = start(
            restart,
            Budget::Unbounded,
            shows([
                SCHEDULED_AFTER_3,
                LAUNCHING_AFTER_3,
                LAUNCHING_AFTER_3,
                CANNOT_RUN_AGAIN,
            ]),
        );
        assert_ends(result, &format!("{restart:?}"), unconfirmed_78);
    }
}

/// So is a launch found in flight: how it goes decides the start.
#[skuld::test]
fn a_launch_found_before_its_exec_is_waited_for() {
    for restart in RESTARTS {
        for shown in [RUNNING, EXITED_3_AGAIN] {
            let waited = shows([LAUNCHING_AFTER_3, LAUNCHING_AFTER_3, shown]);
            let started = start(restart, Budget::Unbounded, waited);
            assert!(started.is_ok(), "{restart:?}, {shown:?}: {started:?}");
        }
    }
}

/// launchd no longer holds a start, and made no launch: the job is as if it had been found stopped.
#[skuld::test]
fn a_job_that_launchd_did_not_launch_after_all_is_loaded_again() {
    for restart in RESTARTS {
        for shown in [EXITED_3, BOXED] {
            let started = start(
                restart,
                Budget::Unbounded,
                calls([
                    shows([SCHEDULED_AFTER_3, shown]),
                    reloads(),
                    launches(restart),
                    shows([RUNNING]),
                ]),
            );
            assert!(started.is_ok(), "{restart:?}, {shown:?}: {started:?}");
        }
    }
}

/// The start waits for the launch that launchd holds, and another command, a `goetia daemon stop` for example, unloads
/// the job meanwhile. The start sends nothing, so that stop stands.
#[skuld::test]
fn a_job_unloaded_while_the_start_waits_stays_unloaded() {
    for restart in RESTARTS {
        for budget in [Budget::Unbounded, SPENT] {
            for shown in [SIGTERMED, NOT_LOADED] {
                let result = start(restart, budget, shows([SCHEDULED_AFTER_3, shown]));
                assert_ends(result, &format!("{restart:?}, {budget:?}, {shown:?}"), unloaded);
            }
        }
    }
}

/// A `stop` that timed out leaves such a job, for example. The start after it waits until launchd has let go of the
/// job, whatever its budget, and loads it.
#[skuld::test]
fn a_job_found_going_away_is_waited_out_and_loaded() {
    for restart in RESTARTS {
        for budget in [Budget::Unbounded, SPENT] {
            let waited_out = calls([
                shows([SIGTERMED, SIGTERMED]),
                loads(),
                launches(restart),
                shows([RUNNING]),
            ]);
            let started = start(restart, budget, waited_out);
            assert!(started.is_ok(), "{restart:?}, {budget:?}: {started:?}");
        }
    }
}

// The cause of a 78 ===================================================================================================

/// The service `x`, which runs `program` in `cwd`.
fn service(program: &Path, cwd: Option<&Path>) -> Plist {
    let mut fields = crate::testing::base_fields("x", vec![program.display().to_string()]);
    fields.common.cwd = cwd.map(Path::to_path_buf);
    let spec = ServiceSpec::new(fields).map(DaemonSpec::from).unwrap();
    let user = "root".to_string();
    let text = generate::plists(&spec, &Identity { user }).unwrap().job;
    marked_plist_of(&spec.common().id, text)
}

/// What a start of `plist` ends with whose launch of `program` in `cwd` left 78.
#[track_caller]
fn ends_with_78(plist: Plist, program: &Path, cwd: Option<&Path>) -> Error {
    let cwd = cwd.map_or(String::new(), |cwd| {
        format!("\tworking directory = {}\n", cwd.display())
    });
    let shown = format!("{}\tprogram = {}\n{cwd}", CANNOT_RUN.1, program.display());
    let fake = Fake::new(calls([loads(), vec![reply(&["print"], exited(0, &shown, ""))]]));
    let e = launchd_over(fake.clone())
        .start(plist, Budget::Unbounded, &mut reserved(&[Step::Start]))
        .expect_err("78");
    fake.assert_spent(&shown);
    e
}

/// A program whose first line is `line`.
fn program_in(dir: &Path, line: &str) -> PathBuf {
    let path = dir.join("pro gram");
    std::fs::write(&path, format!("{line}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The cause is named, and the start stays unconfirmed: a program can exit with 78 itself.
#[skuld::test]
fn the_cause_of_a_78_is_named(#[fixture(temp_dir)] dir: &Path) {
    let bad = program_in(dir, "#!/nonexistent/sh");
    let gone = dir.join("gone");
    let interpreter = format!(
        "{} names the interpreter /nonexistent/sh, which does not exist",
        bad.display()
    );
    let no_cwd = format!("its `cwd` {} does not exist", gone.display());
    for (cwd, said) in [
        (None, &interpreter),
        (Some(dir), &interpreter),
        // launchd needs the directory first.
        (Some(gone.as_path()), &no_cwd),
    ] {
        let e = ends_with_78(service(&bad, cwd), &bad, cwd);
        assert_eq!(
            e.report().to_string(),
            format!("`x` may not have started: {said}. (exit code 78)")
        );
        assert!(e.is_indeterminate(), "{e:?}");
        assert!(e.log_tail().is_none(), "{e:?}");
    }
}

/// A program can exit with 78 itself, and launchd can hold another job than the file says.
#[skuld::test]
fn a_78_with_no_cause_in_sight_is_open(#[fixture(temp_dir)] dir: &Path) {
    let gone = dir.join("gone");
    let ends = |plist, program: &Path, cwd: Option<&Path>| {
        let e = ends_with_78(plist, program, cwd);
        assert!(unconfirmed_78(e.cause()), "{e:?}");
        assert!(e.is_indeterminate(), "{e:?}");
    };
    let good = program_in(dir, "#!/bin/sh");
    ends(service(&good, Some(dir)), &good, Some(dir));
    ends(service(&good, None), &good, None);

    ends(service(&gone, None), Path::new("/opt/other"), None);
    ends(service(&good, Some(&gone)), &good, Some(dir));
    ends(service(&good, Some(&gone)), &good, None);
    // It names an interpreter in the directory it starts in, which is not the spec's.
    let relative = program_in(dir, "#!nonexistent");
    ends(service(&relative, None), &relative, Some(dir));
}

// A job this start loaded =============================================================================================

/// Each row, for the launch of a job that launchd did not have and of one that was loaded again.
#[skuld::test]
fn a_launch_since_the_load_decides_the_start() {
    type Expected = Option<fn(&Error) -> bool>;
    let cases: [(Answer, Expected); 11] = [
        (RUNNING, None),
        (SIGTERMED, Some(unloaded)),
        (NOT_LOADED, Some(unloaded)),
        (BOXED, Some(no_program)),
        (BOXED_FOR_ACCOUNT, Some(no_account)),
        (BOXED_UNEXPLAINED, Some(held_back)),
        (EXITED_0, None),
        (KILLED, None),
        (LAUNCHING_AFTER_3, None),
        (CANNOT_RUN, Some(unconfirmed_78)),
        (LAUNCHING_AFTER_78, Some(unconfirmed_78)),
    ];
    for (shown, expected) in cases {
        for restart in RESTARTS {
            let found_loaded = || calls([shows([EXITED_3]), reloads()]);
            for (load, what) in [(loads(), "not loaded"), (found_loaded(), "loaded")] {
                let result = start(
                    restart,
                    Budget::Unbounded,
                    calls([load, launches(restart), shows([shown])]),
                );
                let what = format!("{restart:?}, {what}, then {shown:?}");
                match expected {
                    None => assert!(result.is_ok(), "{what}: {result:?}"),
                    Some(expected) => assert_ends(result, &what, expected),
                }
            }
        }
    }
}

/// launchd says neither a code nor a signal of a launch that the system ended, for a missing library or a bad signature
/// among others. No later read would show more, so it decides, under `--no-timeout` too: dyld's reason as a start, any
/// other as unconfirmed.
#[skuld::test]
fn a_launch_that_ended_with_no_code_or_signal_decides_the_start() {
    for restart in RESTARTS {
        let ended = |line| {
            let launched = calls([loads(), launches(restart), vec![ended_with(line)]]);
            start(restart, Budget::Unbounded, launched)
        };
        let started = ended("last exit reason = OS_REASON_DYLD");
        assert!(started.is_ok(), "{restart:?}: {started:?}");
        for (line, said) in [
            ("last exit reason = OS_REASON_EXEC", "OS_REASON_EXEC"),
            ("last exit reason = OS_REASON_CODESIGNING", "OS_REASON_CODESIGNING"),
            (
                "last exit reason = EXEC_EXIT_REASON_FAIRPLAY_DECRYPT",
                "EXEC_EXIT_REASON_FAIRPLAY_DECRYPT",
            ),
            ("last exit reason = (unknown)", "(unknown)"),
            ("last exit code = (abandoned)", "(abandoned)"),
            ("last exit code = (failed reap)", "(failed reap)"),
        ] {
            assert_ends(
                ended(line),
                &format!("{restart:?}, {line}"),
                |e| matches!(e, Error::StartUnconfirmed { doubt: StartDoubt::OtherEnd(words), .. } if words == said),
            );
        }
    }
}

/// Neither a launch before its exec nor one that launchd has yet to make decides anything, and no `kickstart` goes
/// out for either: launchd makes the launch of these policies at the load.
#[skuld::test]
fn a_launch_that_has_not_ended_is_read_again() {
    let undecided = [NOT_RUNNING, SPAWN_SCHEDULED, LAUNCHING, NOT_RUNNING, LAUNCHING];
    for restart in [Restart::OnFailure, Restart::Always] {
        let started = start(
            restart,
            Budget::Unbounded,
            calls([loads(), shows(undecided), shows([EXITED_0])]),
        );
        assert!(started.is_ok(), "{restart:?}: {started:?}");
    }
}

#[skuld::test]
fn a_never_job_is_kicked_once() {
    let started = start(
        Restart::Never,
        Budget::Unbounded,
        calls([
            loads(),
            launches(Restart::Never),
            shows([NOT_RUNNING, SPAWN_SCHEDULED, LAUNCHING, NOT_RUNNING, EXITED_0]),
        ]),
    );
    assert!(started.is_ok(), "{started:?}");
}

/// What `kickstart -p` prints is no part of the decision.
#[skuld::test]
fn a_kickstart_that_names_no_pid_is_judged_by_the_record() {
    let kicked = |shown| {
        calls([
            loads(),
            shows([NOT_RUNNING]),
            vec![answer("kickstart", DONE)],
            shows([shown]),
        ])
    };
    let started = start(Restart::Never, Budget::Unbounded, kicked(RUNNING));
    assert!(started.is_ok(), "{started:?}");
    let result = start(Restart::Never, Budget::Unbounded, kicked(CANNOT_RUN));
    assert_ends(result, "78", unconfirmed_78);
}

#[skuld::test]
fn a_kickstart_that_launchd_refuses_is_the_starts_failure() {
    let refusal = answer("kickstart", (113, "", "Could not find service\n"));
    let result = start(
        Restart::Never,
        Budget::Unbounded,
        calls([loads(), shows([NOT_RUNNING]), vec![refusal]]),
    );
    assert_ends(
        result,
        "refused",
        |e| matches!(e, Error::Command { stderr, .. } if stderr.contains("Could not find service")),
    );
}

/// The program wrote nothing, as it did not run, whatever `logs:` the service has.
#[skuld::test]
fn a_launchd_start_that_failed_says_there_is_no_log() {
    let e = start(Restart::OnFailure, Budget::Unbounded, calls([loads(), shows([BOXED])])).expect_err("held back");

    let log = e.log_tail().expect("a start that did not start has a log's place");
    assert!(
        matches!(log.0.as_slice(), [Excerpt::NoLog(NoLog::BeforeProgram)]),
        "{log:?}"
    );
}

/// A refused `bootstrap` of a job that is loaded after all was another program's load a moment before: launchd has
/// just taken the job up, so it is not loaded once more.
#[skuld::test]
fn a_job_that_another_program_loaded_first_is_not_loaded_again() {
    let result = start(
        Restart::Always,
        Budget::Unbounded,
        calls([
            vec![answer("print", NOT_LOADED), answer("bootstrap", REFUSED)],
            shows([NOT_RUNNING, BOXED]),
        ]),
    );
    assert_ends(result, "loaded by another program", no_program);
}

/// A `print` can fail and answer the next time. No table fails two reads in a row.
#[skuld::test]
fn a_read_that_fails_once_is_made_again() {
    for restart in RESTARTS {
        let paths = [
            ("the first of all", shows([UNREADABLE, RUNNING])),
            (
                "the first of all, not loaded",
                calls([shows([UNREADABLE]), loads(), launches(restart), shows([RUNNING])]),
            ),
            (
                "the wait for a job found going away",
                calls([
                    shows([SIGTERMED, UNREADABLE, SIGTERMED, UNREADABLE]),
                    loads(),
                    launches(restart),
                    shows([RUNNING]),
                ]),
            ),
            (
                "the wait for a launch that launchd holds",
                shows([SCHEDULED_AFTER_3, UNREADABLE, RUNNING]),
            ),
            (
                "after the request",
                calls([loads(), launches(restart), shows([UNREADABLE, RUNNING])]),
            ),
            (
                "not in a row",
                calls([
                    loads(),
                    launches(restart),
                    shows([UNREADABLE, LAUNCHING, UNREADABLE, LAUNCHING, UNREADABLE, RUNNING]),
                ]),
            ),
        ];
        for (what, calls) in paths {
            let started = start(restart, Budget::Unbounded, calls);
            assert!(started.is_ok(), "{restart:?}, {what}: {started:?}");
        }
    }
}

/// A failure after the reload's `bootout` says that the daemon is not known to be loaded, over the failure itself.
fn left_unloaded(e: &Error, cause: fn(&Error) -> bool) -> bool {
    matches!(e, Error::Step { what, source, .. } if cause(source)
        && what == "`goetia-reaper-probe-never-installed` was unloaded to start it afresh, and is not known to be \
                     loaded again")
}

/// A `start` whose reload booted the job out and was refused the `bootstrap`.
pub(crate) fn refused_reload(restart: Restart) -> Error {
    let refused = calls([
        shows([EXITED_3]),
        vec![answer("bootout", DONE)],
        shows([NOT_LOADED]),
        vec![answer("bootstrap", REFUSED)],
        shows([NOT_LOADED]),
    ]);
    start(restart, Budget::Unbounded, refused).expect_err("a refused bootstrap")
}

#[skuld::test]
fn a_read_that_fails_in_a_reload_is_made_again_once() {
    let boots_out = || vec![answer("bootout", DONE)];
    let found = || calls([shows([EXITED_3]), boots_out()]);
    for restart in RESTARTS {
        let goes_on = calls([
            found(),
            shows([UNREADABLE, SIGTERMED, UNREADABLE, NOT_LOADED]),
            vec![answer("bootstrap", DONE)],
            launches(restart),
            shows([RUNNING]),
        ]);
        let started = start(restart, Budget::Unbounded, goes_on);
        assert!(started.is_ok(), "{restart:?}: {started:?}");

        let ends = calls([found(), shows([UNREADABLE, UNREADABLE])]);
        let e = start(restart, Budget::Unbounded, ends).expect_err("two failed reads");
        assert!(left_unloaded(&e, read_of), "{restart:?}: {e:?}");
        assert!(!e.is_indeterminate(), "{restart:?}");

        let e = refused_reload(restart);
        assert!(left_unloaded(&e, bootstrap_of), "{restart:?}: {e:?}");

        // launchd may have taken this one, and nothing tells whether it did.
        let lost = ClientError::MayHaveRun(cosca::error::Error::Containment {
            detail: "forced".into(),
            source: None,
        });
        let in_doubt = calls([
            found(),
            shows([NOT_LOADED]),
            vec![fail(&["bootstrap"], lost)],
            shows([UNREADABLE, UNREADABLE]),
        ]);
        let e = start(restart, Budget::Unbounded, in_doubt).expect_err("a bootstrap in doubt");
        assert!(left_unloaded(&e, bootstrap_in_doubt), "{restart:?}: {e:?}");
        assert!(e.is_indeterminate(), "{restart:?}: {e:?}");
    }
}

/// A `bootstrap` that may have run.
fn bootstrap_in_doubt(e: &Error) -> bool {
    matches!(e, Error::RequestInDoubt { request, .. } if request.starts_with("launchctl bootstrap"))
}

/// The job is still what it was, so nothing says that it was unloaded.
#[skuld::test]
fn a_refused_bootout_is_the_starts_failure_alone() {
    let refused = calls([shows([EXITED_3]), vec![answer("bootout", REFUSED)]]);
    let e = start(Restart::Always, Budget::Unbounded, refused).expect_err("a refused bootout");
    assert!(matches!(&e, Error::Command { .. }), "{e:?}");
}

/// `--no-timeout` too: nothing else would end it. It leaves the start open once a read has shown a launch, or launchd
/// may have made one. The load of a `never` job launches nothing.
#[skuld::test]
fn two_reads_in_a_row_that_fail_end_the_start() {
    for budget in [Budget::Unbounded, Budget::DEFAULT] {
        for restart in RESTARTS {
            for (what, found) in [("the first of all", vec![]), ("found going away", shows([SIGTERMED]))] {
                let calls = calls([found, shows([UNREADABLE, UNREADABLE])]);
                assert_ends(start(restart, budget, calls), &format!("{restart:?}, {what}"), read_of);
            }

            let loaded = calls([loads(), shows([UNREADABLE, UNREADABLE])]);
            let result = start(restart, budget, loaded);
            let what = format!("{restart:?}, loaded");
            match restart {
                Restart::Never => assert_ends(result, &what, read_of),
                Restart::OnFailure | Restart::Always => assert_ends(result, &what, unreadable),
            }

            for (what, asked) in [
                ("waiting for a launch that launchd holds", shows([SCHEDULED_AFTER_3])),
                ("waiting for a launch in flight", shows([LAUNCHING_AFTER_3])),
                ("launched by another program", calls([loads(), shows([LAUNCHING])])),
                ("asked for", calls([loads(), launches(restart)])),
                ("launching", calls([loads(), launches(restart), shows([LAUNCHING])])),
            ] {
                let calls = calls([asked, shows([UNREADABLE, UNREADABLE])]);
                assert_ends(
                    start(restart, budget, calls),
                    &format!("{restart:?}, {what}"),
                    unreadable,
                );
            }
        }
    }
}

/// The box, which says why the program did not run, comes after the end in a body.
#[skuld::test]
fn a_print_that_is_not_whole_decides_nothing() {
    for restart in RESTARTS {
        for cut in [RUNNING, EXITED_0, CANNOT_RUN] {
            let read_again = calls([
                loads(),
                launches(restart),
                shows([LAUNCHING]),
                vec![cut_print(cut.1)],
                shows([BOXED]),
            ]);
            let result = start(restart, Budget::DEFAULT, read_again);
            assert_ends(result, &format!("{restart:?}, cut after {cut:?}"), no_program);
        }
    }
}

// The deadline ========================================================================================================

/// Under the start's deadline, a slow `print` after the load would end the start with its request unsent.
#[skuld::test]
fn the_reads_that_say_what_to_send_are_under_no_deadline() {
    for restart in RESTARTS {
        for (found, what) in [
            (loads(), "loaded"),
            (calls([shows([EXITED_3]), reloads()]), "loaded again"),
        ] {
            let sends = found.len() + 1;
            let fake = Fake::new(calls([found, launches(restart), shows([RUNNING])]));
            let started = launchd_over(fake.clone()).start(
                marked_plist_restarting(&never_installed(), restart),
                SPENT,
                &mut reserved(&[Step::Start]),
            );
            assert!(started.is_ok(), "{restart:?}, {what}: {started:?}");
            fake.assert_spent(what);
            let bounded: Vec<bool> = fake.waits()[..sends].iter().map(|wait| wait.bounded).collect();
            assert_eq!(bounded, vec![false; sends], "{restart:?}, {what}");
        }
    }
}

/// Of the `kickstart`'s own wait: `manager_tests`' `a_kickstart_that_outlasts_*`.
#[skuld::test]
fn a_start_past_its_deadline_is_a_wait_timeout() {
    for restart in RESTARTS {
        let first = || match restart {
            Restart::Never => calls([loads(), launches(restart)]),
            // Read under no deadline, as the read that says what to send.
            Restart::OnFailure | Restart::Always => calls([loads(), shows([SPAWN_SCHEDULED])]),
        };
        let undecided = calls([first(), shows([LAUNCHING])]);
        assert_ends(start(restart, SPENT, undecided), &format!("{restart:?}"), timed_out);

        let cut_short = calls([first(), vec![reply(&["print"], Finished::Expired)]]);
        let what = format!("{restart:?}, no read");
        assert_ends(start(restart, SPENT, cut_short), &what, timed_out);

        // The failed read is made once more here too.
        let failed = |then| calls([first(), shows([UNREADABLE, then])]);
        let what = format!("{restart:?}, one read that failed");
        assert_ends(start(restart, SPENT, failed(LAUNCHING)), &what, timed_out);
        let started = start(restart, SPENT, failed(RUNNING));
        assert!(started.is_ok(), "{what}, then running: {started:?}");
        let what = format!("{restart:?}, two reads that failed");
        assert_ends(start(restart, SPENT, failed(UNREADABLE)), &what, unreadable);
    }
    for restart in RESTARTS {
        for found in [LAUNCHING, SCHEDULED_AFTER_3] {
            let waited = shows([found, found]);
            assert_ends(
                start(restart, SPENT, waited),
                &format!("{restart:?}, {found:?}"),
                timed_out,
            );
        }
    }
}

/// Under `--timeout 0`: the request goes out, launchd's answer to it is success, and nothing is waited for.
#[skuld::test]
fn a_start_that_does_not_wait_only_requests() {
    let requested = |restart, calls: Vec<Entry>, what: &str| {
        let started = start(restart, Budget::Immediate, calls);
        assert!(started.is_ok(), "{restart:?}, {what}: {started:?}");
    };
    for restart in RESTARTS {
        for (found, what) in [
            (NOT_RUNNING, "stopped"),
            (EXITED_3, "ended"),
            (SPAWN_SCHEDULED, "scheduled"),
        ] {
            requested(restart, calls([shows([found]), requests_a_kick()]), what);
        }
        for found in [RUNNING, LAUNCHING_AFTER_3] {
            requested(restart, shows([found]), "has a process");
        }
        requested(restart, calls([loads(), shows([BOXED])]), "held back after its load");
        for shown in [SIGTERMED, NOT_LOADED] {
            let result = start(restart, Budget::Immediate, calls([loads(), shows([shown])]));
            assert_ends(result, &format!("{restart:?}, {shown:?} after its load"), unloaded);
        }

        // launchd starts the others at the load.
        let launch = || match restart {
            Restart::Never => calls([shows([NOT_RUNNING]), requests_a_kick()]),
            Restart::OnFailure | Restart::Always => shows([NOT_RUNNING]),
        };
        requested(restart, calls([loads(), launch()]), "loaded");
        requested(
            restart,
            calls([shows([SIGTERMED, SIGTERMED]), loads(), launch()]),
            "found going away",
        );
        requested(restart, calls([shows([BOXED]), reloads(), launch()]), "loaded again");
    }
}
