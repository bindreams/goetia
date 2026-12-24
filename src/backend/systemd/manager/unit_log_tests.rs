//! A unit's journal around a start, over a scripted journal.

use super::super::journal::fake::{Fake, Log};
use super::super::journal::{Journalctl, STARTING};
use super::super::systemctl::systemctl_tests::gate_then;
use super::super::task::task_tests::{fragment, manager, over, service_spec};
use super::*;
use crate::backend::Backend as _;
use crate::backend::bounded::test_hook;
use crate::backend::client::fake::{Fake as Client, exited, reply};
use crate::manager::{Budget, Step};

fn unbounded() -> Deadline {
    Budget::Unbounded.start()
}

/// An entry of systemd's own, as the journal of 255 holds it.
fn of_the_manager(message: &str) -> Entry {
    Entry::of(&[
        ("SYSLOG_IDENTIFIER", "systemd"),
        ("_COMM", "systemd"),
        ("_PID", "1"),
        ("MESSAGE", message),
    ])
}

/// What `journal` gained of `x.service` between a mark and a read.
fn gained(journal: &Fake) -> Excerpt {
    UnitLogMark::read(journal, "x", unbounded()).since(journal, unbounded())
}

#[track_caller]
fn lines_of(excerpt: Excerpt) -> Vec<Line> {
    match excerpt {
        Excerpt::Lines {
            place: LogPlace::Journal { unit },
            lines,
            emptied: false,
        } if unit == "x.service" => lines,
        other => panic!("expected lines of the unit's journal: {other:?}"),
    }
}

/// The one line the entry of `fields` is shown as.
#[track_caller]
fn shown(fields: &[(&str, &str)]) -> String {
    let lines = lines_of(gained(&Fake::new(Vec::new()).then_reads(vec![Entry::of(fields)])));
    assert_eq!(lines.len(), 1, "{lines:?}");
    String::from_utf8(lines[0].bytes.clone()).unwrap()
}

#[skuld::test]
fn an_entry_is_shown_with_who_wrote_it() {
    assert_eq!(
        shown(&[
            ("SYSLOG_IDENTIFIER", "systemd"),
            ("_COMM", "init"),
            ("_PID", "1"),
            ("SYSLOG_PID", "7"),
            ("MESSAGE", "Starting x.service..."),
        ]),
        "systemd[1]: Starting x.service..."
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
    let journal = Fake::new(Vec::new()).then_reads(vec![
        of_the_manager("one\ntwo"),
        Entry::of(&[("SYSLOG_IDENTIFIER", "systemd")]),
        of_the_manager("three"),
    ]);
    let lines: Vec<String> = lines_of(gained(&journal))
        .into_iter()
        .map(|line| String::from_utf8(line.bytes).unwrap())
        .collect();
    assert_eq!(lines, ["systemd[1]: one", "two", "systemd[1]: three"]);
}

#[skuld::test]
fn the_last_ten_lines_are_kept_in_order() {
    let entries = (1..=25).map(|n| of_the_manager(&format!("line {n}"))).collect();
    let lines: Vec<String> = lines_of(gained(&Fake::new(Vec::new()).then_reads(entries)))
        .into_iter()
        .map(|line| String::from_utf8(line.bytes).unwrap())
        .collect();
    let expected: Vec<String> = (16..=25).map(|n| format!("systemd[1]: line {n}")).collect();
    assert_eq!(lines, expected);
}

#[skuld::test]
fn a_long_message_is_cut() {
    let text = "x".repeat(10_000);
    let lines = lines_of(gained(&Fake::new(Vec::new()).then_reads(vec![of_the_manager(&text)])));
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].bytes.len(), 4096);
    assert_eq!(lines[0].cut, Some("systemd[1]: ".len() as u64 + 10_000 - 4096));
}

/// "Failed to start `<unit>`": how a start job of systemd's ends when the unit does not start.
const START_FAILED: &str = "be02cf6855d2428ba40df7e9d022f03d";
/// "Scheduled restart job": systemd is about to try again under `Restart=`.
const RESTART_SCHEDULED: &str = "5eb03494b6584870a536b337290809b3";

/// An entry with the `MESSAGE_ID` `id`, written by the process `pid`.
fn written_by(pid: &str, id: &str, message: &str) -> Entry {
    Entry::of(&[
        ("SYSLOG_IDENTIFIER", "w"),
        ("_PID", pid),
        ("MESSAGE_ID", id),
        ("MESSAGE", message),
    ])
}

/// systemd goes on trying under `Restart=`, and by the time the journal is read the next try can have pushed the reason
/// out of the last lines. What the journal held before the failed start, and what follows it up to the next try, is the
/// start's. An entry the unit's own process gives systemd's ids ends nothing.
#[skuld::test]
fn the_lines_end_where_systemds_next_try_begins() {
    let starting = |n: u32| written_by("1", STARTING, &format!("starting {n}"));
    let failed = |n: u32| written_by("1", START_FAILED, &format!("failed {n}"));
    let scheduled = |n: u32| written_by("1", RESTART_SCHEDULED, &format!("scheduled {n}"));
    let said = |text: &str| written_by("7", "", text);
    for (what, entries, expected) in [
        (
            "a retry after the start",
            vec![starting(1), failed(1), scheduled(2), starting(2), said("running")],
            vec!["starting 1", "failed 1"],
        ),
        (
            "a retry with no notice of it",
            vec![starting(1), failed(1), said("late"), starting(2), failed(2)],
            vec!["starting 1", "failed 1", "late"],
        ),
        (
            "a start that joined a try under way",
            vec![failed(1), scheduled(2), starting(2)],
            vec!["failed 1"],
        ),
        (
            "a daemon that crashed as it was started again",
            vec![said("crashed"), scheduled(1), starting(1), failed(1), scheduled(2)],
            vec!["crashed", "scheduled 1", "starting 1", "failed 1"],
        ),
        (
            "a program that writes systemd's ids",
            vec![
                written_by("7", START_FAILED, "forged"),
                starting(1),
                failed(1),
                written_by("7", STARTING, "forged too"),
                scheduled(2),
            ],
            vec!["forged", "starting 1", "failed 1", "forged too"],
        ),
    ] {
        // Nothing is read past the end: the failure after the entries is not met.
        let journal = Fake::new(Vec::new()).then_reads_then_fails(entries);

        let shown: Vec<String> = lines_of(gained(&journal))
            .into_iter()
            .map(|line| String::from_utf8(line.bytes).unwrap())
            .map(|line| line.split_once(": ").unwrap().1.to_string())
            .collect();

        assert_eq!(shown, expected, "{what}");
    }
}

/// The bytes kept of a long line end with a whole character.
#[skuld::test]
fn a_long_message_is_cut_between_characters() {
    // The prefix is 12 bytes and each letter two, so 4096 falls on a letter's start; the `x` moves it inside one.
    let text = format!("x{}", "\u{44f}".repeat(3000));
    let lines = lines_of(gained(&Fake::new(Vec::new()).then_reads(vec![of_the_manager(&text)])));
    assert_eq!(lines[0].bytes.len(), 4095);
    assert!(std::str::from_utf8(&lines[0].bytes).is_ok());
    assert_eq!(lines[0].cut, Some(12 + 6001 - 4095));
}

/// Synced before each read, so that what was written before the start is not taken for the start's, and what the
/// start wrote is there. Every journal the reader may open is read: a unit that runs as an account writes to that
/// account's.
#[skuld::test]
fn the_journal_is_synced_and_read_from_where_it_ended_before_the_start() {
    let log = Log::default();
    let journal = Fake::new(Vec::new())
        .logging(&log)
        .ends_at("s=1;i=2")
        .then_reads(vec![of_the_manager("Starting x.service...")]);

    assert_eq!(lines_of(gained(&journal)).len(), 1);

    assert_eq!(
        *log.lock().unwrap(),
        ["sync", "tail --unit=x.service", "sync", "read_after"]
    );
    assert_eq!(
        journal.read_after_calls(),
        [(vec!["--unit=x.service".to_string()], Some("s=1;i=2".to_string()))]
    );
    assert_eq!(journal.scopes(), [("read_after", Scope::Output)]);
}

#[skuld::test]
fn a_journal_that_cannot_be_read_before_or_after_the_start_is_unread() {
    let none = || Fake::new(Vec::new());
    let no_file = |journal: &Fake| {
        let mark = UnitLogMark::read(journal, "x", unbounded());
        let _none = test_hook::temp_files(0);
        mark.since(journal, unbounded())
    };
    for (what, excerpt) in [
        ("sync", gained(&none().sync_fails())),
        ("tail", gained(&none().tail_fails())),
        ("read_after", gained(&none().then_fails())),
        (
            "an entry",
            gained(&none().then_reads_then_fails(vec![of_the_manager("Starting x.service...")])),
        ),
        ("a file for the diagnostics", no_file(&none())),
    ] {
        assert!(
            matches!(&excerpt, Excerpt::Unread { place: LogPlace::Journal { unit }, .. } if unit == "x.service"),
            "{what}: {excerpt:?}"
        );
    }
}

/// A deadline that ran out in the mark holds up neither the start nor its error: the log is told as unread. So it is
/// when the time runs out only in the read.
#[skuld::test]
fn a_start_whose_time_ran_out_is_still_sent_and_its_log_is_unread() {
    let spent = Budget::Immediate.start();
    for in_the_mark in [true, false] {
        let client = gate_then([reply(
            &["start"],
            exited(
                1,
                "",
                "Enqueued anchor job 7 x.service/start.\nJob for x.service failed because the control process exited \
                 with error code.\n",
            ),
        )]);
        let journal = Journalctl::of(["/bin/sh", "-c", "exit 0"].map(str::to_string).to_vec(), Vec::new());
        let mgr = over(&client);
        let mut held = mgr.reserve(&[Step::Start], Budget::DEFAULT).unwrap();

        let mark = UnitLogMark::read(&journal, "x", if in_the_mark { spent } else { unbounded() });
        let failed = mgr
            .start(fragment(&service_spec("x")), Budget::DEFAULT, spent, &mut held)
            .unwrap_err();
        let excerpt = mark.since(&journal, if in_the_mark { unbounded() } else { spent });

        client.assert_spent("the start is sent");
        assert!(matches!(failed, Error::NotStarted { .. }), "{failed:?}");
        let Excerpt::Unread { error, .. } = excerpt else {
            panic!("in the mark: {in_the_mark}: {excerpt:?}");
        };
        let said = error.report().to_string();
        assert!(said.contains("the wait ran out"), "in the mark: {in_the_mark}: {said}");
    }
}

/// The real `journalctl` is asked with the option, after its cursor.
#[skuld::test]
fn journalctl_is_asked_for_the_unit() {
    let script = r#"printf '{"SYSLOG_IDENTIFIER":"asked","__CURSOR":"c","MESSAGE":"%s"}\n' "$*""#;
    let journal = Journalctl::of(
        ["/bin/sh", "-c", script, "journalctl"].map(str::to_string).to_vec(),
        Vec::new(),
    );
    let lines = lines_of(UnitLogMark::read(&journal, "x", unbounded()).since(&journal, unbounded()));
    assert_eq!(
        lines
            .last()
            .map(|line| String::from_utf8_lossy(&line.bytes).into_owned()),
        Some("asked: -a -o json --no-pager --after-cursor=c --unit=x.service".to_string())
    );
}

/// The whole of a failed start, but for the manager and the journal: the job's failure is under the error's words, the
/// journal under the error. A `logs` file is not read: the program that would write it never ran.
#[skuld::test]
fn a_start_whose_job_failed_carries_the_units_journal() {
    let client: Client = gate_then([reply(
        &["start"],
        exited(
            1,
            "",
            "Enqueued anchor job 7 x.service/start.\nJob for x.service failed because the control process exited with \
             error code.\n",
        ),
    )]);
    let journal = Fake::new(Vec::new())
        .ends_at("c")
        .then_reads(vec![of_the_manager("x.service: Failed with result 'exit-code'.")]);
    let mgr = manager(&client, Client::new([]), journal);
    let mut held = mgr.reserve(&[Step::Start], Budget::DEFAULT).unwrap();

    let failed =
        crate::manager::flow::start(&mgr, fragment(&service_spec("x")), Budget::DEFAULT, &mut held).unwrap_err();

    assert!(matches!(failed.cause(), Error::NotStarted { .. }), "{failed:?}");
    let log = failed.log_tail().expect("the start's log");
    assert!(
        matches!(&log.0[..], [Excerpt::Lines { place: LogPlace::Journal { .. }, lines, .. }]
            if lines[0].bytes == b"systemd[1]: x.service: Failed with result 'exit-code'."),
        "{log:?}"
    );
}
