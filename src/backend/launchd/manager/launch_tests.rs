//! Launches stood in for by real child processes, over a real kqueue and the kernel's own account of them;
//! `launchctl procinfo` is scripted. Nothing here needs root or launchd.

use std::sync::{Arc, Mutex};

use super::super::manager_tests::{procinfo_naming, procinfo_not_naming};
use super::super::watch::Watch;
use super::super::watch::watch_tests::{Held, launched, xpcproxy_in};
use super::*;
use crate::backend::client::fake::{Entry, Fake};
use crate::manager::Budget;

const LABEL: &str = "goetia-reaper-probe-never-installed";

/// [`then_of`] of `pid` for the job [`LABEL`], over a `launchctl` that answers `entries` and whose `xpcproxy` is the
/// stand-in in `dir`. Every entry is used.
fn followed(
    dir: &std::path::Path,
    pid: u32,
    entries: impl IntoIterator<Item = Entry>,
    budget: Budget,
) -> FollowOutcome {
    let fake = Fake::new(entries);
    let mut launchctl = Launchctl::new(Box::new(fake.clone()));
    launchctl.xpcproxy = xpcproxy_in(dir);
    let watch = Watch::new().expect("a kqueue");
    let registered = launched(&watch, pid);
    let outcome = then_of(
        &launchctl,
        &Id::try_from(LABEL).expect("an id"),
        pid,
        &registered,
        budget.start(),
        &mut Reservation::make(0, 2).expect("a call's files"),
    )
    .expect("then_of");
    fake.assert_spent("what procinfo was scripted to answer");
    outcome
}

fn then(outcome: FollowOutcome) -> Then {
    match outcome {
        FollowOutcome::Then(then) => then,
        other => panic!("the wait was to end on the launch, got {other:?}"),
    }
}

/// A launch that cannot run its program is over before `procinfo` answers, so one that names its job is not asked
/// for: with no answer scripted, a call would fail the test. It is waited for until it execs.
#[skuld::test]
fn a_launch_at_xpcproxy_is_known_by_its_arguments_and_waited_for() {
    let dir = tempfile::tempdir().expect("tempdir");
    let child = Held::at_xpcproxy(dir.path(), LABEL, "read _");

    let outcome = followed(dir.path(), child.pid(), [], Budget::Immediate);

    assert!(matches!(outcome, FollowOutcome::Expired), "{outcome:?}");
}

/// An `xpcproxy` that does not name the job is another job's, or one whose arguments could not be read: `procinfo`
/// says which.
#[skuld::test]
fn an_xpcproxy_that_does_not_name_the_job_is_asked_of_procinfo() {
    let dir = tempfile::tempdir().expect("tempdir");
    let child = Held::at_xpcproxy(dir.path(), "another-job", "read _; exec /bin/cat");
    let pid = child.pid();
    let child = Arc::new(Mutex::new(child));

    let stranger = followed(dir.path(), pid, [procinfo_not_naming(pid)], Budget::Unbounded);
    assert_eq!(then(stranger), Then::Stranger);

    let execing = Arc::clone(&child);
    let named = procinfo_naming(pid).then(move || execing.lock().unwrap().advance());
    let waited = followed(dir.path(), pid, [named], Budget::Unbounded);
    assert_eq!(then(waited), Then::Process { stopped: false });
}

/// The label is among a process's arguments, and the process is not `xpcproxy`: a program can be told the name of a
/// job. `procinfo` decides.
#[skuld::test]
fn a_process_that_is_not_xpcproxy_is_asked_of_procinfo_whatever_its_arguments() {
    let dir = tempfile::tempdir().expect("tempdir");
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let child = Held::at_xpcproxy(elsewhere.path(), LABEL, "read _");
    let pid = child.pid();

    let named = followed(dir.path(), pid, [procinfo_naming(pid)], Budget::Unbounded);
    assert_eq!(then(named), Then::Process { stopped: false });

    let stranger = followed(dir.path(), pid, [procinfo_not_naming(pid)], Budget::Unbounded);
    assert_eq!(then(stranger), Then::Stranger);
}

/// A process that ended while `procinfo` was asked was not seen to be the job's: the answer may be another
/// process's, and what its exit says of the program is not known.
#[skuld::test]
fn a_launch_gone_before_procinfo_answered_was_never_seen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut child = Held::new(3);
    let pid = child.pid();
    let answered = procinfo_naming(pid).then(move || {
        child.finish();
    });

    let outcome = followed(dir.path(), pid, [answered], Budget::Unbounded);

    assert_eq!(
        then(outcome),
        Then::Gone {
            status: Some(3 << 8),
            last_seen: LastSeen::Never
        }
    );
}

/// A launch that was gone by the first read, after its registration, is asked nothing about.
#[skuld::test]
fn a_launch_gone_before_the_first_read_was_never_seen() {
    let fake = Fake::new([]);
    let launchctl = Launchctl::new(Box::new(fake));
    let watch = Watch::new().expect("a kqueue");
    let mut child = Held::execing(0);
    let registered = launched(&watch, child.pid());
    child.finish();

    let outcome = then_of(
        &launchctl,
        &Id::try_from(LABEL).expect("an id"),
        child.pid(),
        &registered,
        Budget::Unbounded.start(),
        &mut Reservation::default(),
    )
    .expect("then_of");

    assert_eq!(
        then(outcome),
        Then::Gone {
            status: Some(0),
            last_seen: LastSeen::Never
        }
    );
}

/// What a launch read as `xpcproxy` comes to, over a child that has already ended: both its exec, where it made one,
/// and its exit are in the queue when the wait begins.
#[skuld::test]
fn a_launch_at_xpcproxy_that_ended_ran_its_program_iff_it_execed() {
    let cases = [
        (
            Held::new(78),
            Then::Gone {
                status: Some(78 << 8),
                last_seen: LastSeen::BeforeExec { status: Some(78 << 8) },
            },
        ),
        (
            Held::execing(78),
            Then::Gone {
                status: Some(78 << 8),
                last_seen: LastSeen::AfterExec,
            },
        ),
    ];
    for (mut child, expected) in cases {
        let watch = Watch::new().expect("a kqueue");
        let registered = launched(&watch, child.pid());
        child.finish();

        let outcome = until_exec(child.pid(), &registered, Budget::Unbounded.start()).expect("until_exec");

        assert_eq!(then(outcome), expected);
    }
}
