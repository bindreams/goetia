//! What the journal has of a failed start, over a scripted journal: the start is job 7 of `x.service`, and its run is
//! `ours`.

use std::time::{Duration, Instant};

use super::super::journal::fake::{Fake, Log};
use super::super::journal::{Journalctl, MAIN_PROCESS_EXITED, RESTART_SCHEDULED, RotationCheck, STARTING};
use super::super::systemctl::systemctl_tests::{gate_then, job_of_the_gate};
use super::super::task::task_tests::{fragment, manager, service_spec};
use super::*;
use crate::backend::Backend as _;
use crate::backend::bounded::test_hook;
use crate::backend::client::fake::{Fake as Client, exited, reply};
use crate::manager::{Budget, Step};

/// "Failed to start `<unit>`": how a start job of systemd's ends when the unit does not start.
const START_FAILED: &str = "be02cf6855d2428ba40df7e9d022f03d";
/// "Stopped `<unit>`": how the stop that a restart begins with ends, under the restart job's number.
const STOPPED: &str = "9d1aaa27d60140bd96365438aad20286";

fn no_journal() -> Fake {
    Fake::new(Vec::new())
}

fn unbounded() -> Deadline {
    Budget::Unbounded.start()
}

/// What `journal` has of the start.
fn found(journal: &Fake) -> Excerpt {
    failed_start(journal, "x", job_of_the_gate(7), unbounded()).log
}

/// An entry of systemd's own that says `message`, as the journal of 255 holds it.
fn of_the_manager(message: &str, fields: &[(&str, &str)]) -> Entry {
    let own = [
        ("SYSLOG_IDENTIFIER", "systemd"),
        ("_COMM", "systemd"),
        ("_PID", "1"),
        ("MESSAGE", message),
    ];
    Entry::of(&[&own, fields].concat())
}

/// systemd begins the run `run` for the job `job`. Its cursor is its message.
pub(in crate::backend::systemd::manager) fn starting(message: &str, job: &str, run: &str) -> Entry {
    of_the_manager(
        message,
        &[
            ("MESSAGE_ID", STARTING),
            ("JOB_ID", job),
            ("INVOCATION_ID", run),
            ("__CURSOR", message),
            ("__MONOTONIC_TIMESTAMP", "2000"),
        ],
    )
}

/// systemd ends a part of the job `job` as `result`.
fn ended(message: &str, id: &str, job: &str, result: &str) -> Entry {
    of_the_manager(
        message,
        &[
            ("MESSAGE_ID", id),
            ("JOB_ID", job),
            ("JOB_RESULT", result),
            ("__MONOTONIC_TIMESTAMP", "2000"),
        ],
    )
}

pub(in crate::backend::systemd::manager) fn failed(message: &str) -> Entry {
    ended(message, START_FAILED, "7", "failed")
}

/// A line of a process of the unit's, with the run journald found it to be of, where it did.
fn written(message: &str, run: Option<&str>) -> Entry {
    let run = run.map(|run| ("_SYSTEMD_INVOCATION_ID", run));
    let own = [
        ("SYSLOG_IDENTIFIER", "w"),
        ("_PID", "7"),
        ("_SYSTEMD_UNIT", "x.service"),
        ("MESSAGE", message),
    ];
    Entry::of(&own.into_iter().chain(run).collect::<Vec<_>>())
}

#[track_caller]
fn lines_of(excerpt: Excerpt) -> Vec<Line> {
    match excerpt {
        Excerpt::Journal { unit, lines } if unit == "x.service" => lines,
        other => panic!("expected lines of the unit's journal: {other:?}"),
    }
}

#[track_caller]
fn text_of(excerpt: Excerpt) -> Vec<String> {
    lines_of(excerpt)
        .into_iter()
        .map(|line| String::from_utf8(line.bytes).unwrap())
        .collect()
}

/// The lines shown for a start whose "Starting" entry is followed by `entries`.
#[track_caller]
fn after_the_start(entries: Vec<Entry>) -> Vec<Line> {
    let journal = no_journal()
        .follows(vec![starting("Starting", "7", "ours"), failed("Failed")])
        .then_reads(entries);
    lines_of(found(&journal))
}

/// The one line the entry of `fields` is shown as.
#[track_caller]
fn shown(fields: &[(&str, &str)]) -> String {
    let lines = after_the_start(vec![Entry::of(fields)]);
    assert_eq!(lines.len(), 2, "{lines:?}");
    String::from_utf8(lines[1].bytes.clone()).unwrap()
}

// The lines of a start ================================================================================================

/// systemd goes on trying under `Restart=`, before the start and after it, so the entries of a unit in the journal are
/// of many tries. The number of the start's job finds its own.
#[skuld::test]
fn the_lines_are_those_of_the_start_alone() {
    let scheduled = || of_the_manager("scheduled", &[("MESSAGE_ID", RESTART_SCHEDULED)]);
    let stopped = || ended("stopped", STOPPED, "7", "done");
    // `--unit=` also selects what another service wrote about the unit, which has the ids of that service.
    let about = |message, field| {
        Entry::of(&[
            ("SYSLOG_IDENTIFIER", "other"),
            ("_PID", "8"),
            ("_SYSTEMD_UNIT", "other.service"),
            ("_SYSTEMD_INVOCATION_ID", "of the other"),
            (field, "x.service"),
            ("MESSAGE", message),
        ])
    };
    // A process can write any field but those with a leading `_`.
    let forged = |message, id| {
        Entry::of(&[
            ("SYSLOG_IDENTIFIER", "w"),
            ("_PID", "7"),
            ("MESSAGE_ID", id),
            ("JOB_ID", "7"),
            ("JOB_RESULT", "failed"),
            ("MESSAGE", message),
        ])
    };
    for (what, of_the_job, after, expected) in [
        (
            "a try that systemd makes after it",
            vec![starting("starting", "7", "ours"), failed("failed")],
            vec![
                of_the_manager("exited", &[("INVOCATION_ID", "ours")]),
                failed("failed"),
                scheduled(),
                starting("starting again", "9", "next"),
            ],
            vec!["starting", "exited", "failed"],
        ),
        (
            "a try after it with no notice, and a line stored late",
            vec![starting("starting", "7", "ours"), failed("failed")],
            vec![
                failed("failed"),
                written("late", Some("ours")),
                starting("starting again", "9", "next"),
            ],
            vec!["starting", "failed", "late"],
        ),
        (
            "a restart that stopped an earlier try, under its own number",
            vec![
                starting("starting before", "7", "older"),
                stopped(),
                starting("starting", "7", "ours"),
                failed("failed"),
            ],
            vec![failed("failed"), scheduled()],
            vec!["starting", "failed"],
        ),
        (
            "the end of another job, which does not end this one's lines",
            vec![starting("starting", "7", "ours"), failed("failed")],
            vec![
                ended("failed before", START_FAILED, "6", "failed"),
                scheduled(),
                failed("failed"),
                scheduled(),
            ],
            vec!["starting", "failed before", "scheduled", "failed"],
        ),
        (
            "a line of another run, one of no known run, and one of this",
            vec![starting("starting", "7", "ours"), failed("failed")],
            vec![
                written("of another", Some("older")),
                written("of no known run", None),
                written("of this", Some("ours")),
                failed("failed"),
                scheduled(),
            ],
            vec!["starting", "of no known run", "of this", "failed"],
        ),
        (
            "what other services wrote about the unit",
            vec![starting("starting", "7", "ours"), failed("failed")],
            vec![
                about("dumped core", "COREDUMP_UNIT"),
                about("suppressed", "OBJECT_SYSTEMD_UNIT"),
                failed("failed"),
                scheduled(),
            ],
            vec!["starting", "dumped core", "suppressed", "failed"],
        ),
        (
            "a program that writes systemd's ids",
            vec![starting("starting", "7", "ours"), failed("failed")],
            vec![
                forged("forged end", START_FAILED),
                forged("forged start", STARTING),
                failed("failed"),
                forged("forged again", STARTING),
                scheduled(),
            ],
            vec!["starting", "forged end", "forged start", "failed", "forged again"],
        ),
    ] {
        // Nothing is read past the end: the failure after the entries is not met.
        let journal = no_journal().follows_then_fails(of_the_job).then_reads_then_fails(after);

        let shown: Vec<String> = text_of(found(&journal))
            .into_iter()
            .map(|line| line.split_once(": ").unwrap().1.to_string())
            .collect();

        assert_eq!(shown, expected, "{what}");
        assert_eq!(
            journal.read_after_calls(),
            [(vec!["--unit=x.service".to_string()], Some("starting".to_string()))],
            "{what}"
        );
    }
}

/// A container's manager starts again within one boot, and counts its jobs from the start again. A journal that outlives
/// the container then has jobs of the same number from before: one that failed, or one that never ended, where the
/// container was killed.
#[skuld::test]
fn a_job_of_an_older_manager_is_not_the_start() {
    let before = |entry: Entry| entry.stored_at(999);
    let older = || before(starting("starting before", "7", "older"));
    let older_failed = || before(failed("failed before"));
    let ours = || starting("starting", "7", "ours");
    for (what, of_the_job, expected) in [
        (
            "one that failed",
            vec![older(), older_failed(), ours(), failed("failed")],
            vec!["systemd[1]: starting", "systemd[1]: failed"],
        ),
        (
            "one that never ended",
            vec![older(), ours(), failed("failed")],
            vec!["systemd[1]: starting", "systemd[1]: failed"],
        ),
        (
            "one that failed, and this start has no Starting entry",
            vec![older(), older_failed(), failed("failed")],
            vec!["systemd[1]: failed"],
        ),
        (
            "one that never ended, and this start has no Starting entry",
            vec![older(), failed("failed")],
            vec!["systemd[1]: failed"],
        ),
    ] {
        let journal = no_journal()
            .follows_then_fails(of_the_job)
            .then_reads(vec![failed("failed")]);
        assert_eq!(text_of(found(&journal)), expected, "{what}");
    }
}

/// A start can join a start job that is already running, whose "Starting" entry is older than the request. It is of
/// this manager, from the moment the manager started.
#[skuld::test]
fn a_start_that_joined_a_running_job_shows_the_lines_of_that_job() {
    for micros in [1000, 1001] {
        let journal = no_journal()
            .follows(vec![
                starting("starting", "7", "ours").stored_at(micros),
                failed("failed"),
            ])
            .then_reads(vec![failed("failed")]);
        assert_eq!(
            text_of(found(&journal)),
            ["systemd[1]: starting", "systemd[1]: failed"],
            "{micros}"
        );
    }
}

/// Without a "Starting" entry of the start there is nothing to say which other lines are its own: the end alone is
/// shown, and never the lines of the try that a restart stopped.
#[skuld::test]
fn a_start_with_no_starting_entry_shows_its_end_alone() {
    let stopped = ended("stopped", STOPPED, "7", "done");
    for of_the_job in [
        vec![failed("failed")],
        vec![starting("starting before", "7", "older"), stopped, failed("failed")],
    ] {
        let journal = no_journal().follows_then_fails(of_the_job);

        assert_eq!(text_of(found(&journal)), ["systemd[1]: failed"]);

        assert!(journal.read_after_calls().is_empty());
    }
}

/// `journalctl --sync` need not return while units keep writing, so it is never asked for. The job's entries are the
/// manager's; the lines can be in any journal, since a unit that runs as an account writes to that account's.
#[skuld::test]
fn the_job_is_followed_and_its_lines_read_with_no_sync() {
    let log = Log::default();
    let journal = no_journal()
        .logging(&log)
        .follows(vec![starting("starting", "7", "ours"), failed("failed")])
        .then_reads(vec![failed("failed")]);

    assert_eq!(text_of(found(&journal)).len(), 2);

    assert_eq!(*log.lock().unwrap(), ["follow UNIT=x.service JOB_ID=7", "read_after"]);
    assert_eq!(
        journal.scopes(),
        [("follow", Scope::Manager), ("read_after", Scope::Output)]
    );
    assert_eq!(journal.checks(), [RotationCheck::Throughout]);
}

/// The real `journalctl` is asked as it takes the questions.
#[skuld::test]
fn journalctl_is_asked_for_the_job_and_then_for_the_unit() {
    let script = format!(
        r#"case "$*" in
            *" -f "*)
                printf '{{"_PID":"1","__CURSOR":"c","__MONOTONIC_TIMESTAMP":"2000","MESSAGE_ID":"{STARTING}","JOB_ID":"7","MESSAGE":"%s"}}\n' "$*"
                printf '{{"_PID":"1","__CURSOR":"d","__MONOTONIC_TIMESTAMP":"2000","JOB_ID":"7","JOB_RESULT":"failed"}}\n'
                exec sleep 20;;
            *) printf '{{"MESSAGE":"%s"}}\n' "$*";;
        esac"#
    );
    let journal = Journalctl::of(
        ["/bin/sh", "-c", &script, "journalctl"].map(str::to_string).to_vec(),
        Vec::new(),
    );

    assert_eq!(
        text_of(failed_start(&journal, "x", job_of_the_gate(7), unbounded()).log),
        [
            "unknown[1]: -a -o json --no-pager --system -f -n all -b UNIT=x.service JOB_ID=7 _PID=1",
            "unknown: -a -o json --no-pager --after-cursor=c --unit=x.service",
        ]
    );
}

/// "Main process exited" and "Control process exited", which have one id: the process that ran `command` in the run
/// `run` ended with `status`.
pub(in crate::backend::systemd::manager) fn exited_with(run: &str, command: &str, status: &str) -> Entry {
    of_the_manager(
        "exited",
        &[
            ("MESSAGE_ID", MAIN_PROCESS_EXITED),
            ("INVOCATION_ID", run),
            ("COMMAND", command),
            ("EXIT_CODE", "exited"),
            ("EXIT_STATUS", status),
        ],
    )
}

/// systemd tries a unit again by itself, and each try can fail with another code.
#[skuld::test]
fn the_exit_is_of_the_start_asked_for() {
    let scheduled = || of_the_manager("scheduled", &[("MESSAGE_ID", RESTART_SCHEDULED)]);
    let killed = || {
        of_the_manager(
            "killed",
            &[
                ("MESSAGE_ID", MAIN_PROCESS_EXITED),
                ("INVOCATION_ID", "ours"),
                ("COMMAND", "ExecStart"),
                ("EXIT_CODE", "killed"),
                ("EXIT_STATUS", "9"),
            ],
        )
    };
    let main = |status| exited_with("ours", "ExecStart", status);
    for (what, entries, exit) in [
        ("its own", vec![main("203"), failed("failed")], Some(Exit::Code(203))),
        ("a signal", vec![killed(), failed("failed")], Some(Exit::Signal(9))),
        (
            "a later try's",
            vec![
                main("203"),
                failed("failed"),
                scheduled(),
                starting("again", "9", "next"),
                exited_with("next", "ExecStart", "200"),
            ],
            Some(Exit::Code(203)),
        ),
        (
            "a later try's alone",
            vec![
                failed("failed"),
                scheduled(),
                starting("again", "9", "next"),
                exited_with("next", "ExecStart", "200"),
            ],
            None,
        ),
        (
            "an earlier run's, stored late",
            vec![exited_with("older", "ExecStart", "200"), main("203"), failed("failed")],
            Some(Exit::Code(203)),
        ),
        (
            "a drop-in's command's",
            vec![exited_with("ours", "ExecStartPre", "203"), failed("failed")],
            None,
        ),
        (
            "a drop-in's command's, after its own",
            vec![
                main("217"),
                exited_with("ours", "ExecStopPost", "203"),
                failed("failed"),
            ],
            Some(Exit::Code(217)),
        ),
        (
            "none that can be read",
            vec![exited_with("ours", "ExecStart", "?"), failed("failed")],
            None,
        ),
        ("none", vec![failed("failed")], None),
    ] {
        let journal = no_journal()
            .follows(vec![starting("starting", "7", "ours"), failed("failed")])
            .then_reads(entries);
        let found = failed_start(&journal, "x", job_of_the_gate(7), unbounded());
        assert_eq!(found.exit, exit, "{what}");
    }

    let forged = Entry::of(&[
        ("_PID", "7"),
        ("MESSAGE_ID", MAIN_PROCESS_EXITED),
        ("INVOCATION_ID", "ours"),
        ("COMMAND", "ExecStart"),
        ("EXIT_CODE", "exited"),
        ("EXIT_STATUS", "203"),
    ]);
    for (what, journal) in [
        (
            "written by a program",
            no_journal()
                .follows(vec![starting("starting", "7", "ours"), failed("failed")])
                .then_reads(vec![forged, failed("failed")]),
        ),
        (
            "a start with no Starting entry",
            no_journal().follows_then_fails(vec![failed("failed")]),
        ),
        ("a journal that cannot be read", no_journal().follow_fails()),
    ] {
        let found = failed_start(&journal, "x", job_of_the_gate(7), unbounded());
        assert_eq!(found.exit, None, "{what}");
    }
}

// How a line is shown =================================================================================================

#[skuld::test]
fn an_entry_is_shown_with_who_wrote_it() {
    assert_eq!(
        shown(&[
            ("SYSLOG_IDENTIFIER", "systemd"),
            ("_COMM", "init"),
            ("_PID", "1"),
            ("SYSLOG_PID", "7"),
            ("MESSAGE", "x.service: Failed"),
        ]),
        "systemd[1]: x.service: Failed"
    );
    assert_eq!(
        shown(&[("_COMM", "sh"), ("SYSLOG_PID", "7"), ("MESSAGE", "hi")]),
        "sh[7]: hi"
    );
    assert_eq!(shown(&[("MESSAGE", "hi")]), "unknown: hi");
}

/// An entry with no message says nothing to show.
#[skuld::test]
fn an_entry_is_as_many_lines_as_its_message() {
    let journal = no_journal()
        .follows(vec![starting("one\ntwo", "7", "ours"), failed("failed")])
        .then_reads(vec![
            Entry::of(&[("SYSLOG_IDENTIFIER", "systemd")]),
            of_the_manager("three\nfour", &[]),
        ]);
    assert_eq!(
        text_of(found(&journal)),
        ["systemd[1]: one", "two", "systemd[1]: three", "four"]
    );
}

#[skuld::test]
fn the_last_ten_lines_are_kept_in_order() {
    let entries = (1..=25).map(|n| of_the_manager(&format!("line {n}"), &[])).collect();
    let lines: Vec<String> = after_the_start(entries)
        .into_iter()
        .map(|line| String::from_utf8(line.bytes).unwrap())
        .collect();
    let expected: Vec<String> = (16..=25).map(|n| format!("systemd[1]: line {n}")).collect();
    assert_eq!(lines, expected);
}

/// A long message is cut, and between characters.
#[skuld::test]
fn a_long_message_is_cut() {
    // The prefix is 12 bytes and each letter two, so 4096 falls on a letter's start; the `x` moves it inside one.
    let letters = "\u{44f}".repeat(3000);
    for (text, kept) in [(letters.clone(), 4096), (format!("x{letters}"), 4095)] {
        let lines = after_the_start(vec![of_the_manager(&text, &[])]);
        assert_eq!(lines[1].bytes.len(), kept);
        assert!(std::str::from_utf8(&lines[1].bytes).is_ok());
        assert_eq!(lines[1].cut, Some((12 + text.len() - kept) as u64));
    }
}

// A journal that cannot be read =======================================================================================

#[skuld::test]
fn a_journal_that_cannot_be_read_is_unread() {
    let followed = || no_journal().follows(vec![starting("starting", "7", "ours"), failed("failed")]);
    let no_file = {
        let _none = test_hook::temp_files(0);
        found(&no_journal())
    };
    for (what, excerpt) in [
        ("a follower that does not start", found(&no_journal().follow_fails())),
        (
            "a follower that fails",
            found(&no_journal().follows_then_fails(vec![starting("starting", "7", "ours")])),
        ),
        (
            "a follower that ends",
            found(&no_journal().follows_then_ends(vec![starting("starting", "7", "ours")])),
        ),
        (
            "an entry of the job that does not say when it was stored",
            found(&no_journal().follows(vec![of_the_manager(
                "failed",
                &[("JOB_ID", "7"), ("JOB_RESULT", "failed")],
            )])),
        ),
        ("the lines", found(&followed().then_fails())),
        (
            "one of the lines",
            found(&followed().then_reads_then_fails(vec![of_the_manager("exited", &[])])),
        ),
        ("a file for the diagnostics", no_file),
    ] {
        assert!(
            matches!(&excerpt, Excerpt::Unread { place: LogPlace::Journal { unit }, .. } if unit == "x.service"),
            "{what}: {excerpt:?}"
        );
    }
}

/// The end of the job may never come: the journal keeps nothing of systemd's, or is far behind.
#[skuld::test]
fn a_journal_that_does_not_show_the_end_in_time_is_unread() {
    let starting = format!(
        r#"printf '{{"__CURSOR":"c","__MONOTONIC_TIMESTAMP":"2000","MESSAGE_ID":"{STARTING}","JOB_ID":"7"}}\n'; exec sleep 20"#
    );
    for script in ["exec sleep 20", &starting] {
        let journal = Journalctl::of(["/bin/sh", "-c", script].map(str::to_string).to_vec(), Vec::new());

        let excerpt = failed_start(
            &journal,
            "x",
            job_of_the_gate(7),
            Budget::Bounded(Duration::from_millis(50)).start(),
        )
        .log;

        let Excerpt::Unread { error, .. } = excerpt else {
            panic!("{script}: {excerpt:?}");
        };
        let said = error.report().to_string();
        assert!(
            said.ends_with(
                "the wait ran out before the journal showed the end of the start: `journalctl` did not finish in time"
            ),
            "{script}: {said}"
        );
    }
}

/// Only the deadline is told as the wait that ran out. Another failure is told as it is, one of the same kind too.
#[skuld::test]
fn a_timeout_that_is_not_the_deadlines_keeps_its_words() {
    let other = || {
        Error::os(
            "read from `journalctl`",
            std::io::Error::from(std::io::ErrorKind::TimedOut),
        )
    };

    assert_eq!(
        before_the_end(other()).report().to_string(),
        other().report().to_string()
    );
}

/// The verb's deadline bounds both reads, and where that is far off or there is none, 10 s from the failure do.
#[skuld::test]
fn the_wait_for_the_journal_ends_with_the_verbs_and_after_ten_seconds() {
    let read = |deadline| {
        let journal = no_journal()
            .follows(vec![starting("starting", "7", "ours"), failed("failed")])
            .then_reads(vec![failed("failed")]);
        lines_of(failed_start(&journal, "x", job_of_the_gate(7), deadline).log);
        journal.deadlines()
    };
    let soon = Budget::Bounded(Duration::from_secs(5)).start();
    assert_eq!(read(soon), [soon, soon]);

    for budget in [Budget::Unbounded, Budget::Bounded(Duration::from_secs(3600))] {
        let ten = Duration::from_secs(10);
        let earliest = Instant::now() + ten;
        let deadlines = read(budget.start());
        let latest = Instant::now() + ten;

        let [follow, lines] = deadlines[..] else {
            panic!("{deadlines:?}");
        };
        assert_eq!(follow, lines, "{budget:?}");
        assert!(
            follow.at().is_some_and(|at| (earliest..=latest).contains(&at)),
            "{budget:?}: {follow:?}"
        );
    }
}

// The start ===========================================================================================================

/// A full `start` over a fake `systemctl` and journal.
fn started(status: i32, said: &str, budget: Budget, journal: &Fake) -> Result<()> {
    let client: Client = gate_then([reply(
        &["start"],
        exited(status, "", &format!("Enqueued anchor job 7 x.service/start.\n{said}\n")),
    )]);
    let mgr = manager(&client, Client::new([]), journal.clone());
    let mut held = mgr.reserve(&[Step::Start], budget).unwrap();
    mgr.start(fragment(&service_spec("x")), budget, &mut held)
}

/// The job's failure is the error's cause, and its log is the unit's journal. A `logs` file is not read: the program
/// that would write it never ran.
#[skuld::test]
fn a_start_whose_job_failed_carries_the_units_journal() {
    let journal = no_journal()
        .follows(vec![starting("Starting x.service", "7", "ours"), failed("Failed")])
        .then_reads(vec![failed("Failed to start x.service")]);

    let failed = started(1, "Job for x.service failed.", Budget::DEFAULT, &journal).unwrap_err();

    assert!(matches!(failed.cause(), Error::NotStarted { .. }), "{failed:?}");
    let log = failed.log_tail().expect("the start's log");
    assert!(
        matches!(&log.0[..], [Excerpt::Journal { lines, .. }]
            if lines[1].bytes == b"systemd[1]: Failed to start x.service"),
        "{log:?}"
    );
}

/// `--timeout` counts from the start of the verb and bounds the reads of the journal too.
#[skuld::test]
fn a_failed_start_reads_the_journal_within_its_own_budget() {
    let five = Duration::from_secs(5);
    let journal = no_journal()
        .follows(vec![starting("Starting x.service", "7", "ours"), failed("Failed")])
        .then_reads(vec![failed("Failed to start x.service")]);
    let earliest = Instant::now() + five;

    started(1, "Job for x.service failed.", Budget::Bounded(five), &journal).unwrap_err();

    let latest = Instant::now() + five;
    let deadlines = journal.deadlines();
    assert_eq!(deadlines.len(), 2);
    for deadline in deadlines {
        assert!(
            deadline.at().is_some_and(|at| (earliest..=latest).contains(&at)),
            "{deadline:?}"
        );
    }
}

/// The journal of a busy host answers late, so only a failed start job has it read.
#[skuld::test]
fn a_start_with_any_other_end_reads_no_journal() {
    for (status, said) in [(0, ""), (1, "A dependency job for x.service failed.")] {
        let log = Log::default();
        let journal = no_journal().logging(&log);

        let ended = started(status, said, Budget::DEFAULT, &journal);

        assert_eq!(ended.is_ok(), status == 0, "{ended:?}");
        assert!(log.lock().unwrap().is_empty(), "{log:?}");
    }
}
