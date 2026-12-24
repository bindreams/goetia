//! A service's `start` over a scripted `launchctl`, which is asked exactly what each table states, in its order.
//! The launches launchd names are real child processes of the test, over a real kqueue and the kernel's account of
//! them. Nothing here touches the system's own directories or services.

use std::path::Path;
use std::sync::{Arc, Mutex};

use super::super::manager_tests::{
    Answer, BOXED, BOXED_FOR_ACCOUNT, DONE, GONE, NOT_LOADED, NOT_RUNNING, REFUSED, RUNNING, SIGTERMED,
    SPAWN_SCHEDULED, SPENT, UNREADABLE, UNRECOGNISED, answer, launchd_over, marked_plist_restarting, never_installed,
    printed_running, procinfo_naming, procinfo_not_naming, reserved,
};
use super::super::watch::test_hook;
use super::super::watch::watch_tests::{Held, xpcproxy_in};
use super::*;
use crate::backend::Backend as _;
use crate::backend::bounded::Fate;
use crate::backend::client::fake::{Ended, Entry, Fake, exited, lingering, reply};
use crate::backend::launchd::state::Then;
use crate::error::LaunchEnd;

// Fixtures ============================================================================================================

/// A pid no process has: macOS gives none above 99999.
const NO_SUCH: u32 = 100_001;

const RESTARTS: [Restart; 3] = [Restart::Never, Restart::OnFailure, Restart::Always];

/// `start` of the never-installed service over `calls`, each of which is made.
fn start(restart: Restart, budget: Budget, calls: impl IntoIterator<Item = Entry>) -> Result<()> {
    start_over(launchd_over, restart, budget, calls)
}

fn start_over(
    launchd: impl FnOnce(Fake) -> Launchd,
    restart: Restart,
    budget: Budget,
    calls: impl IntoIterator<Item = Entry>,
) -> Result<()> {
    let fake = Fake::new(calls);
    let started = launchd(fake.clone()).start(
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

fn shows(body: Answer) -> Vec<Entry> {
    vec![answer("print", body)]
}

fn shows_body(body: &str) -> Vec<Entry> {
    vec![reply(&["print"], exited(0, body, ""))]
}

/// The load of a job launchd does not have.
fn loads() -> Vec<Entry> {
    vec![answer("print", NOT_LOADED), answer("bootstrap", DONE)]
}

/// The load that finds the job loaded.
fn finds_it_loaded() -> Vec<Entry> {
    shows(NOT_RUNNING)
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

/// The `kickstart -p` that names `pid`.
fn kicks(pid: u32) -> Vec<Entry> {
    vec![reply(&["kickstart", "-p"], exited(0, &format!("{pid}\n"), ""))]
}

/// The plain `kickstart`, whose second argument is the job.
fn requests_a_kick() -> Vec<Entry> {
    vec![reply(
        &["kickstart", "system/goetia-reaper-probe-never-installed"],
        exited(0, "", ""),
    )]
}

/// `print` showing the job running as `pid`, which `procinfo` then names as its launch.
fn runs(pid: u32) -> Vec<Entry> {
    vec![printed_running(pid), procinfo_naming(pid)]
}

/// The launch `restart` has once the job is loaded: launchd's own, or the one of a `kickstart`.
fn launches(restart: Restart, pid: u32) -> Vec<Entry> {
    match restart {
        Restart::Never => calls([shows(NOT_RUNNING), kicks(pid), vec![procinfo_naming(pid)]]),
        Restart::OnFailure | Restart::Always => runs(pid),
    }
}

fn assert_awaits_program(result: Result<()>, what: &str) {
    let e = result.expect_err(what);
    let expected = "/private/tmp/ltq/goetia.probe.ltq.q1a.missing.never.1/program";
    assert!(
        matches!(
            e.cause(),
            Error::NotStarted { account: StartAccount::Launch(LaunchEnd::AwaitsProgram { path }), .. }
                if path == Path::new(expected)
        ),
        "{what}: {e:?}"
    );
}

fn assert_unconfirmed(result: Result<()>, what: &str) {
    let e = result.expect_err(what);
    assert!(matches!(e, Error::StartUnconfirmed { .. }), "{what}: {e:?}");
}

fn assert_timed_out(result: Result<()>, what: &str) {
    let e = result.expect_err(what);
    assert!(
        matches!(e, Error::WaitTimeout { awaited: "running", .. }),
        "{what}: {e:?}"
    );
}

// The program runs ====================================================================================================

#[skuld::test]
fn a_launch_that_runs_its_program_is_started() {
    let program = Held::new(0);
    for restart in RESTARTS {
        let started = start(
            restart,
            Budget::Unbounded,
            calls([loads(), launches(restart, program.pid())]),
        );
        assert!(started.is_ok(), "{restart:?}: {started:?}");
    }
}

#[skuld::test]
fn a_service_that_runs_already_is_asked_nothing() {
    let program = Held::new(0);
    for restart in RESTARTS {
        let started = start(
            restart,
            Budget::Unbounded,
            calls([finds_it_loaded(), runs(program.pid())]),
        );
        assert!(started.is_ok(), "{restart:?}: {started:?}");
    }
}

/// `print` shows the pid of `xpcproxy` as that of a running job. It is followed to its exec, which is not certain
/// to come: under a spent deadline the start is a timeout, and never a success.
#[skuld::test]
fn an_xpcproxy_pid_in_the_first_read_is_followed_to_its_exec() {
    let at = |dir: &Path| {
        let xpcproxy = xpcproxy_in(dir);
        move |fake| {
            let mut launchd = launchd_over(fake);
            launchd.launchctl.xpcproxy = xpcproxy;
            launchd
        }
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let launch = Held::at_xpcproxy(dir.path(), never_installed().as_str(), "read _");
    let not_yet = calls([loads(), vec![printed_running(launch.pid())]]);
    assert_timed_out(
        start_over(at(dir.path()), Restart::OnFailure, SPENT, not_yet),
        "no exec by the deadline",
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let launch = Held::at_xpcproxy(dir.path(), "another-job", "read _; exec /bin/cat");
    let pid = launch.pid();
    let launch = Arc::new(Mutex::new(launch));
    let execs = Arc::clone(&launch);
    let named = procinfo_naming(pid).then(move || execs.lock().unwrap().advance());
    let started = start_over(
        at(dir.path()),
        Restart::OnFailure,
        Budget::Unbounded,
        calls([loads(), vec![printed_running(pid), named]]),
    );
    assert!(started.is_ok(), "{started:?}");
}

/// The box is of a launch before: a live process is never booted out for it.
#[skuld::test]
fn a_box_beside_a_live_process_boots_nothing_out() {
    let program = Held::new(0);
    let pid = program.pid();
    let both = BOXED.replace("\truns = 1\n", &format!("\truns = 1\n\tpid = {pid}\n"));

    let started = start(
        Restart::OnFailure,
        Budget::Unbounded,
        calls([finds_it_loaded(), shows_body(&both), vec![procinfo_naming(pid)]]),
    );

    assert!(started.is_ok(), "{started:?}");
}

// The program does not run ============================================================================================

/// What a launch that is over makes of the start, from the read after it on. Whether its program ran is
/// `launch_tests`' to show: which side of `start`'s reads a real launch ends on cannot be held still here.
#[skuld::test]
fn a_launch_that_is_over_is_judged_by_whether_its_program_ran() {
    let after = |last_seen, body| {
        let fake = Fake::new(shows(body));
        let launchctl = Launchctl::new(Box::new(fake.clone()));
        let start = Start {
            launchctl: &launchctl,
            id: &never_installed(),
            path: Path::new("/nonexistent/goetia-start.plist"),
            restart: Restart::Never,
            budget: Budget::Unbounded,
            deadline: Budget::Unbounded.start(),
            watch: None,
        };
        let step = followed(
            NO_SUCH,
            Then::Gone {
                status: None,
                last_seen,
            },
        );
        let verdict = start.go_on(step, LastRequest::Kickstart, &mut reserved(&[Step::Start]));
        fake.assert_spent("the read after the launch");
        verdict.expect("a verdict")
    };
    let status = Some(78 << 8);

    assert_eq!(after(LastSeen::AfterExec, NOT_RUNNING), StartVerdict::Started);
    assert_eq!(
        after(LastSeen::BeforeExec { status }, NOT_RUNNING),
        StartVerdict::NotStarted(LaunchEnd::BeforeExec {
            status: Some(crate::manager::Exit::Code(78))
        })
    );
    assert_eq!(after(LastSeen::Never, NOT_RUNNING), StartVerdict::Unconfirmed);
}

/// launchd tried the program at the load, and tries it no more: a `kickstart` would never return.
#[skuld::test]
fn a_job_held_back_after_its_load_is_not_started_and_not_kicked() {
    for restart in [Restart::OnFailure, Restart::Always] {
        let result = start(restart, Budget::Unbounded, calls([loads(), shows_body(BOXED)]));
        assert_awaits_program(result, &format!("{restart:?}"));
    }
}

/// The box comes with the launch of the `kickstart`: beside its pid, while it waits, or in place of a pid.
#[skuld::test]
fn a_job_held_back_after_its_kickstart_is_not_started() {
    let first = || calls([loads(), shows(NOT_RUNNING)]);

    let named = calls([first(), kicks(NO_SUCH), shows_body(BOXED)]);
    assert_awaits_program(start(Restart::Never, Budget::Unbounded, named), "a launch that is gone");

    let (kickstart, ended) = lingering(&["kickstart", "-p"], []);
    let waiting = calls([first(), vec![kickstart], shows_body(BOXED)]);
    assert_awaits_program(
        start(Restart::Never, Budget::Unbounded, waiting),
        "a kickstart that waits",
    );
    assert_eq!(ended.fate(), Some(Fate::Kill));

    let no_pid = calls([first(), vec![answer("kickstart", DONE)], shows_body(BOXED)]);
    assert_awaits_program(
        start(Restart::Never, Budget::Unbounded, no_pid),
        "a kickstart that names no pid",
    );
}

#[skuld::test]
fn a_job_held_back_for_its_account_is_not_started() {
    let kicked = calls([
        loads(),
        shows(NOT_RUNNING),
        kicks(NO_SUCH),
        shows_body(BOXED_FOR_ACCOUNT),
    ]);
    let loaded = calls([loads(), shows_body(BOXED_FOR_ACCOUNT)]);
    for (restart, calls) in [(Restart::Never, kicked), (Restart::OnFailure, loaded)] {
        let e = start(restart, Budget::Unbounded, calls).expect_err("no account");
        assert!(
            matches!(
                e.cause(),
                Error::NotStarted { account: StartAccount::Launch(LaunchEnd::AwaitsAccount { name }), .. }
                    if name == "mm19nouser1"
            ),
            "{restart:?}: {e:?}"
        );
    }
}

/// The program wrote nothing, as it did not run, whatever `logs:` the service has.
#[skuld::test]
fn a_launchd_start_that_failed_says_there_is_no_log() {
    let e = start(
        Restart::OnFailure,
        Budget::Unbounded,
        calls([loads(), shows_body(BOXED)]),
    )
    .expect_err("held back");

    let log = e.log_tail().expect("a start that did not start has a log's place");
    assert!(
        matches!(log.0.as_slice(), [Excerpt::NoLog(NoLog::BeforeProgram)]),
        "{log:?}"
    );
}

// The job is loaded again =============================================================================================

/// launchd does not try a program again when it is made executable, so the box says only what was wrong then.
#[skuld::test]
fn a_job_found_held_back_is_loaded_again_and_judged_once_more() {
    let program = Held::new(0);
    for restart in RESTARTS {
        let found = || calls([finds_it_loaded(), shows_body(BOXED), reloads()]);

        let fixed = calls([found(), launches(restart, program.pid())]);
        let started = start(restart, Budget::Unbounded, fixed);
        assert!(started.is_ok(), "{restart:?}, fixed: {started:?}");

        let still_bad = match restart {
            Restart::Never => calls([found(), shows(NOT_RUNNING), kicks(NO_SUCH), shows_body(BOXED)]),
            Restart::OnFailure | Restart::Always => calls([found(), shows_body(BOXED)]),
        };
        assert_awaits_program(
            start(restart, Budget::Unbounded, still_bad),
            &format!("{restart:?}, still bad"),
        );
    }
}

/// A job that another program boots out as `start` looks at it. Its process ends, so to take it for a running
/// service would leave the daemon down after an `Ok`.
#[skuld::test]
fn a_job_going_away_at_the_first_read_is_loaded_again() {
    let program = Held::new(0);
    for going in [SIGTERMED, NOT_LOADED] {
        for restart in RESTARTS {
            let begins = || calls([finds_it_loaded(), shows(going), reloads()]);

            let waited = calls([begins(), launches(restart, program.pid())]);
            let started = start(restart, Budget::Unbounded, waited);
            assert!(started.is_ok(), "{restart:?} over {going:?}: {started:?}");

            let requested = match restart {
                Restart::Never => calls([begins(), shows(NOT_RUNNING), requests_a_kick()]),
                Restart::OnFailure | Restart::Always => calls([begins(), shows(SPAWN_SCHEDULED)]),
            };
            let started = start(restart, Budget::Immediate, requested);
            assert!(started.is_ok(), "{restart:?} over {going:?}, not waiting: {started:?}");
        }
    }
}

/// Taken down after this start loaded it, it is someone else's decision, and `start` does not fight it.
#[skuld::test]
fn a_job_going_away_after_its_load_is_unconfirmed() {
    let result = start(Restart::Never, Budget::Unbounded, calls([loads(), shows(SIGTERMED)]));
    assert_unconfirmed(result, "going away");
}

#[skuld::test]
fn a_job_not_loaded_after_its_load_reports_launchds_refusal() {
    let refusal = answer("kickstart", (113, "", "Could not find service\n"));
    let e = start(
        Restart::Never,
        Budget::Unbounded,
        calls([loads(), shows(NOT_LOADED), vec![refusal]]),
    )
    .expect_err("no such job");
    assert!(
        matches!(&e, Error::Command { stderr, .. } if stderr.contains("Could not find service")),
        "{e:?}"
    );
}

/// An `always` job that launchd holds with no process, which it throttles or has given up on.
#[skuld::test]
fn a_stale_always_job_with_no_process_is_loaded_again() {
    let program = Held::new(0);
    for stale in [NOT_RUNNING, SPAWN_SCHEDULED] {
        let started = start(
            Restart::Always,
            Budget::Unbounded,
            calls([finds_it_loaded(), shows(stale), reloads(), runs(program.pid())]),
        );
        assert!(started.is_ok(), "{stale:?}: {started:?}");
    }
}

/// The process was there when `start` looked, and is gone before anything was asked: the service is down, so it is
/// started, as it would have been a moment later.
#[skuld::test]
fn a_process_that_ends_before_anything_was_asked_is_started_again() {
    let program = Held::new(0);
    let pid = program.pid();
    for restart in RESTARTS {
        let ended = calls([finds_it_loaded(), vec![printed_running(NO_SUCH)], shows(NOT_RUNNING)]);
        let again = match restart {
            Restart::Never | Restart::OnFailure => calls([kicks(pid), vec![procinfo_naming(pid)]]),
            Restart::Always => calls([reloads(), runs(pid)]),
        };
        let started = start(restart, Budget::Unbounded, calls([ended, again]));
        assert!(started.is_ok(), "{restart:?}: {started:?}");
    }
}

// Not known ===========================================================================================================

/// launchd's own launch was over before `start` looked, and so was the next, which `start` asked for. It asks once:
/// a second `kickstart` would be an unstated call.
#[skuld::test]
fn a_relaunch_is_followed_once() {
    let result = start(
        Restart::OnFailure,
        Budget::Unbounded,
        calls([loads(), shows(SPAWN_SCHEDULED), kicks(NO_SUCH), shows(SPAWN_SCHEDULED)]),
    );
    assert_unconfirmed(result, "two launches nobody saw");
}

/// `procinfo` does not name the pid: the launch is gone and another process has its number.
#[skuld::test]
fn a_launch_whose_number_is_another_process_is_unconfirmed() {
    let stranger = Held::new(0);
    let pid = stranger.pid();
    let result = start(
        Restart::Never,
        Budget::Unbounded,
        calls([
            loads(),
            shows(NOT_RUNNING),
            kicks(pid),
            vec![procinfo_not_naming(pid)],
            shows(NOT_RUNNING),
        ]),
    );
    assert_unconfirmed(result, "a stranger");
}

#[skuld::test]
fn a_kickstart_that_names_no_pid_is_judged_by_one_read() {
    for shown in [NOT_RUNNING, SPAWN_SCHEDULED, RUNNING, UNRECOGNISED, NOT_LOADED] {
        let result = start(
            Restart::Never,
            Budget::Unbounded,
            calls([
                loads(),
                shows(NOT_RUNNING),
                vec![answer("kickstart", DONE)],
                shows(shown),
            ]),
        );
        assert_unconfirmed(result, &format!("{shown:?}"));
    }
}

#[skuld::test]
fn a_read_that_fails_is_the_starts_failure() {
    let failed = |calls| {
        let e = start(Restart::Never, Budget::Unbounded, calls).expect_err("an unreadable print");
        assert!(
            matches!(&e, Error::Command { command, .. } if command.starts_with("launchctl print")),
            "{e:?}"
        );
    };
    failed(calls([finds_it_loaded(), shows(UNREADABLE)]));
    failed(calls([loads(), shows(NOT_RUNNING), kicks(NO_SUCH), shows(UNREADABLE)]));
}

/// What `start` cannot do without is made before anything is sent.
#[skuld::test]
fn a_kqueue_that_cannot_be_made_sends_nothing() {
    let _none = test_hook::queues(0);
    let result = start(Restart::Never, Budget::Unbounded, []);
    assert!(result.is_err());
}

// The deadline ========================================================================================================

/// A start of a loaded `never` job that reads `before`, whose `kickstart` is still waiting at the deadline, then
/// `at_the_deadline`; and what became of the `kickstart`.
fn kickstart_past_its_deadline(before: Answer, at_the_deadline: Entry) -> Option<Fate> {
    let (kickstart, ended): (Entry, Ended) = lingering(&["kickstart", "-p"], []);
    let result = start(
        Restart::Never,
        SPENT,
        calls([finds_it_loaded(), shows(before), vec![kickstart, at_the_deadline]]),
    );
    assert_timed_out(result, &format!("after {before:?}"));
    ended.fate()
}

/// Ended before launchd has the request, the start is lost, so only a read that shows launchd has it ends the
/// `kickstart`. After a read that is not cleanly "not running", a `running` may be an older instance.
#[skuld::test]
fn a_kickstart_past_its_deadline_is_ended_only_on_evidence() {
    let cases = [
        (NOT_RUNNING, RUNNING, Fate::Kill),
        (NOT_RUNNING, SPAWN_SCHEDULED, Fate::Kill),
        (NOT_RUNNING, NOT_RUNNING, Fate::Release),
        (NOT_RUNNING, UNRECOGNISED, Fate::Release),
        (NOT_RUNNING, UNREADABLE, Fate::Release),
        (SPAWN_SCHEDULED, RUNNING, Fate::Release),
        (SPAWN_SCHEDULED, SPAWN_SCHEDULED, Fate::Kill),
        (UNRECOGNISED, RUNNING, Fate::Release),
        (UNRECOGNISED, SPAWN_SCHEDULED, Fate::Kill),
    ];
    for (before, shown, fate) in cases {
        let became = kickstart_past_its_deadline(before, answer("print", shown));
        assert_eq!(became, Some(fate), "{before:?}, then {shown:?}");
    }
    let cut_short = kickstart_past_its_deadline(NOT_RUNNING, reply(&["print"], Finished::Expired));
    assert_eq!(cut_short, Some(Fate::Release));
}

/// In the exec's wait: `an_xpcproxy_pid_in_the_first_read_is_followed_to_its_exec`.
#[skuld::test]
fn a_start_past_its_deadline_is_a_wait_timeout() {
    let first = || calls([loads(), shows(NOT_RUNNING)]);

    let unrecorded = calls([first(), kicks(NO_SUCH), vec![printed_running(NO_SUCH)]]);
    assert_timed_out(
        start(Restart::Never, SPENT, unrecorded),
        "launchd has not recorded the end",
    );

    let no_pid = vec![answer("kickstart", DONE), reply(&["print"], Finished::Expired)];
    assert_timed_out(
        start(Restart::Never, SPENT, calls([first(), no_pid])),
        "no pid, and no read",
    );
}

/// Waiting out a job that is being torn down, and loading ours, is part of sending the request: no budget cuts it
/// short, as the daemon would be left unloaded.
#[skuld::test]
fn a_start_over_a_label_being_torn_down_waits_for_it_under_every_budget() {
    let program = Held::new(0);
    let budgets = [
        Budget::Immediate,
        Budget::Bounded(Duration::ZERO),
        SPENT,
        Budget::DEFAULT,
        Budget::Unbounded,
    ];
    for budget in budgets {
        let torn_down = [SIGTERMED, SIGTERMED, SIGTERMED, NOT_LOADED].map(|shown| answer("print", shown));
        let kick = if budget.waits() {
            calls([kicks(program.pid()), vec![procinfo_naming(program.pid())]])
        } else {
            requests_a_kick()
        };
        let started = start(
            Restart::Never,
            budget,
            calls([
                torn_down.into(),
                vec![answer("bootstrap", DONE)],
                shows(NOT_RUNNING),
                kick,
            ]),
        );
        assert!(started.is_ok(), "{budget:?}: {started:?}");
    }
}

/// Under `--timeout 0`: the request goes out, launchd's answer to it is success, and nothing is followed.
#[skuld::test]
fn a_start_that_does_not_wait_follows_nothing() {
    let _none = test_hook::queues(0);
    let requested = |restart, calls: Vec<Entry>, what: &str| {
        let started = start(restart, Budget::Immediate, calls);
        assert!(started.is_ok(), "{restart:?}, {what}: {started:?}");
    };
    for restart in RESTARTS {
        requested(
            restart,
            calls([finds_it_loaded(), shows(NOT_RUNNING), requests_a_kick()]),
            "stopped",
        );
        requested(
            restart,
            calls([finds_it_loaded(), vec![printed_running(NO_SUCH)]]),
            "running",
        );
        requested(restart, calls([loads(), shows_body(BOXED)]), "held back after its load");
    }
    // launchd starts these at the load.
    for restart in [Restart::OnFailure, Restart::Always] {
        requested(restart, calls([loads(), shows(NOT_RUNNING)]), "loaded");
    }
    requested(
        Restart::Never,
        calls([loads(), shows(NOT_RUNNING), requests_a_kick()]),
        "loaded",
    );
    requested(
        Restart::Never,
        calls([
            finds_it_loaded(),
            shows_body(BOXED),
            reloads(),
            shows(NOT_RUNNING),
            requests_a_kick(),
        ]),
        "found held back",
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
            shows(NOT_RUNNING),
            shows_body(BOXED),
        ]),
    );
    assert_awaits_program(result, "loaded by another program");
}
