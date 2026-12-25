//! A task's run through the journal: `begin_run` finding the run its start produced, `wait` finding
//! its exit, and `JournalOutput::stream` following its output by the stream of the run's marker. Driven through a fake `systemctl` and a
//! scripted journal; none of it needs systemd.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::super::journal::fake::{Fake as JournalFake, Log};
use super::super::journal::{Cursor, Journalctl};
use super::super::journal::{DEACTIVATED, Entry, FAILED_WITH_RESULT, Journal, MAIN_PROCESS_EXITED, STARTING};
use super::super::systemctl::systemctl_tests::gate_then;
use super::super::task::task_tests::{enqueued, fragment, manager, task_spec};
use super::*;
use crate::backend::Backend;
use crate::backend::bounded::test_hook as files;
use crate::backend::client::fake::{Entry as Reply, Fake, exited, reply};
use crate::backend::standby::test_hook as threads;
use crate::manager::output::output_tests::Streaming;
use crate::manager::{Budget, Exit, Step};
use crate::spec::{DaemonFields, DaemonSpec, TaskFields, TaskSpec};
use crate::testing::base_fields;

// Entries =============================================================================================================

/// "Starting x.service...": the run of job `job` began.
fn starting(job: u32, invocation: &str, cursor: &str) -> Entry {
    Entry::of(&[
        ("MESSAGE_ID", STARTING),
        ("JOB_ID", &job.to_string()),
        ("INVOCATION_ID", invocation),
        ("__CURSOR", cursor),
        ("__MONOTONIC_TIMESTAMP", "2000"),
    ])
}

/// "Failed to start x.service": the end of job `job`, which carries the `INVOCATION_ID` of the last run
/// that did start when no run did.
fn job_ended(job: u32, invocation: &str, result: &str) -> Entry {
    Entry::of(&[
        ("MESSAGE_ID", "be02cf6855d2428ba40df7e9d022f03d"),
        ("JOB_ID", &job.to_string()),
        ("JOB_RESULT", result),
        ("INVOCATION_ID", invocation),
        ("MESSAGE", "x.service: Failed to start."),
        ("__MONOTONIC_TIMESTAMP", "2000"),
    ])
}

fn main_exited(invocation: &str, code: &str, status: &str) -> Entry {
    Entry::of(&[
        ("MESSAGE_ID", MAIN_PROCESS_EXITED),
        ("INVOCATION_ID", invocation),
        ("EXIT_CODE", code),
        ("EXIT_STATUS", status),
    ])
}

fn deactivated(invocation: &str) -> Entry {
    Entry::of(&[("MESSAGE_ID", DEACTIVATED), ("INVOCATION_ID", invocation)])
}

/// One line a run wrote on stdout, as part of stream `stream`. It has no `_SYSTEMD_INVOCATION_ID`: a
/// fast run's lines can lack it.
fn line(cursor: &str, stream: &str, text: &str) -> Entry {
    Entry::of(&[
        ("MESSAGE", text),
        ("__CURSOR", cursor),
        ("_TRANSPORT", "stdout"),
        ("_STREAM_ID", stream),
    ])
}

/// A line of stream `stream` that did not end at a newline: journald's `_LINE_BREAK` says how it ended.
fn broken(cursor: &str, stream: &str, text: &str, how: &str) -> Entry {
    Entry::of(&[
        ("MESSAGE", text),
        ("__CURSOR", cursor),
        ("_TRANSPORT", "stdout"),
        ("_STREAM_ID", stream),
        ("_LINE_BREAK", how),
    ])
}

/// The first line of the run of invocation `inv`, which its `sh` wrapper prints: the first of its stream.
fn marker(cursor: &str, stream: &str, inv: &str) -> Entry {
    line(cursor, stream, &format!("goetia-run {inv}"))
}

// Begin ===============================================================================================================

fn held(mgr: &Systemd) -> Held {
    Backend::reserve(mgr, &[Step::Start], Budget::Immediate).expect("reserve")
}

/// `begin_run` of the task `x` over `journal`, whose start `client` answers with job 7.
fn begin(journal: &JournalFake, client: &Fake) -> Result<Run> {
    let mgr = manager(client, Fake::new([]), journal.clone());
    let mut held = held(&mgr);
    Backend::begin_run(&mgr, fragment(&task_spec("x", "/bin/a", None)), &mut held)
}

fn start() -> Reply {
    enqueued("start", 7)
}

/// The journal of a run of job 7 that began as invocation `inv` at cursor `c1`, then follows `exit` for
/// the wait.
fn running(exit: Vec<Entry>) -> JournalFake {
    JournalFake::new(Vec::new())
        .follows(vec![starting(7, "inv", "c1")])
        .follows(exit)
}

fn begun(journal: &JournalFake) -> Run {
    begin(journal, &gate_then([start()])).expect("begin_run")
}

/// What the output follows: the unit's own lines.
fn stdout_query(unit: &str) -> Vec<String> {
    [format!("_SYSTEMD_UNIT={unit}"), "_TRANSPORT=stdout".to_string()].to_vec()
}

fn call(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| arg.to_string()).collect()
}

/// A sync before the request has no reason left: the run's lines are found by its marker's stream,
/// wherever they land.
#[skuld::test]
fn begin_run_sends_the_start_and_then_follows_its_job_with_no_sync() {
    let log = Log::default();
    let journal = JournalFake::new(Vec::new())
        .logging(&log)
        .follows(vec![starting(7, "inv", "c1")]);
    let sent = Arc::clone(&log);
    let client = gate_then([start().then(move || sent.lock().unwrap().push("start".to_string()))]);

    begin(&journal, &client).expect("begin_run");

    assert_eq!(
        *log.lock().unwrap(),
        ["tail", "start", "follow UNIT=x.service JOB_ID=7"],
        "where the journal ends, the request, then the first follow"
    );
    assert_eq!(journal.syncs(), 0);
}

#[skuld::test]
fn begin_run_parses_the_job_and_follows_its_starting_entry() {
    let journal = JournalFake::new(Vec::new())
        .ends_at("c0")
        .follows(vec![starting(7, "inv-1", "c1")]);

    let run = begin(&journal, &gate_then([start()])).expect("begin_run");

    assert_eq!(
        journal.followed(),
        [(call(&["UNIT=x.service", "JOB_ID=7"]), None)],
        "the job the request announced, from the start of the boot"
    );
    assert_eq!(run.invocation, "inv-1");
    let OutputSource::Journal(output) = run.output() else {
        panic!("a task with no `logs` shows its output from the journal");
    };
    assert_eq!(output.unit, "x.service");
    assert_eq!(output.invocation, "inv-1");
    assert_eq!(
        output.cursor,
        Some(Cursor::of("c0")),
        "the output is read from where the journal ended before the request, not from the Starting entry"
    );
    assert_eq!(journal.tails(), 1);
}

/// A start that joined a run in flight finds that run's Starting entry, which was written before
/// the request and is in the follow's history all the same; entries of the job that decide nothing are
/// passed.
#[skuld::test]
fn a_start_that_joined_an_in_flight_job_follows_that_runs_invocation() {
    let old = Entry::of(&[
        ("MESSAGE_ID", STARTING),
        ("JOB_ID", "7"),
        ("INVOCATION_ID", "inv-in-flight"),
        ("__CURSOR", "c0"),
        // Just after the manager's start, which is before the request.
        ("__MONOTONIC_TIMESTAMP", "1001"),
    ]);
    let journal = JournalFake::new(Vec::new()).follows(vec![
        Entry::of(&[
            ("JOB_ID", "7"),
            ("MESSAGE", "a line about the job that is neither"),
            ("__MONOTONIC_TIMESTAMP", "1001"),
        ]),
        old,
    ]);

    let run = begin(&journal, &gate_then([start()])).expect("begin_run");

    assert_eq!(run.invocation, "inv-in-flight");
}

/// A container's manager starts again within one boot, and counts its jobs from the start again, so a journal that
/// outlives the container can have an older run under the number of this one: one that ended, or one that never did,
/// where the container was killed.
#[skuld::test]
fn a_run_of_an_older_manager_under_the_same_job_number_is_not_the_run() {
    let older = || starting(7, "older", "c0").stored_at(999);
    let ended = || job_ended(7, "older", "failed").stored_at(999);
    let ours = || starting(7, "inv", "c1");
    for (what, older) in [
        ("one that ended", vec![older(), ended()]),
        ("one that never ended", vec![older()]),
        ("the end alone", vec![ended()]),
    ] {
        let followed = JournalFake::new(Vec::new()).follows(older.iter().cloned().chain([ours()]).collect());
        let run = begin(&followed, &gate_then([start()])).expect("begin_run");
        assert_eq!(run.invocation, "inv", "{what}, followed");

        let read = JournalFake::new(Vec::new())
            .follows(older.clone())
            .then_reads(older.iter().cloned().chain([ours()]).collect());
        let run = begin(&read, &gate_then([start(), no_jobs()])).expect("begin_run");
        assert_eq!(run.invocation, "inv", "{what}, read after the job ended");

        let canceled = JournalFake::new(Vec::new())
            .follows(older.clone())
            .then_reads(older.clone());
        let e = begin(&canceled, &gate_then([start(), no_jobs()]))
            .err()
            .expect("no run began");
        assert!(
            matches!(e, Error::RequestInDoubt { reached: true, .. }),
            "{what}: {e:?}"
        );
    }
}

#[skuld::test]
fn a_job_end_before_a_starting_entry_is_run_not_started_and_never_takes_the_previous_invocation() {
    // The refused start's entries carry the invocation of the last run that did start.
    let journal = JournalFake::new(Vec::new()).follows(vec![job_ended(7, "the-previous-run", "failed")]);

    let e = begin(&journal, &gate_then([start()])).err().expect("no run began");

    match &e {
        Error::RunNotStarted { id, reason } => {
            assert_eq!(id, "x");
            assert!(reason.contains("failed"), "{reason}");
            assert!(!reason.contains("the-previous-run"), "{reason}");
        }
        other => panic!("expected RunNotStarted: {other:?}"),
    }
}

#[skuld::test]
fn a_start_refused_by_systemctl_is_its_error() {
    let journal = JournalFake::new(Vec::new());
    let client = gate_then([reply(
        &["start"],
        exited(1, "", "Failed to start x.service: Unit x.service not found.\n"),
    )]);

    let e = begin(&journal, &client).err().expect("systemctl refused");

    assert!(matches!(e, Error::Command { .. }), "{e:?}");
    assert!(
        journal.followed().is_empty(),
        "no start was sent, so there is no run to follow"
    );
}

#[skuld::test]
fn a_journal_failure_after_the_request_is_in_doubt_and_reached() {
    for (what, journal) in [
        ("it cannot be read", JournalFake::unreadable()),
        (
            "it ends before the run's start is found",
            JournalFake::new(Vec::new()).follows_then_ends(vec![]),
        ),
        (
            "the start has no invocation",
            JournalFake::new(Vec::new()).follows(vec![Entry::of(&[
                ("MESSAGE_ID", STARTING),
                ("JOB_ID", "7"),
                ("__CURSOR", "c1"),
                ("__MONOTONIC_TIMESTAMP", "2000"),
            ])]),
        ),
        (
            "the start does not say when it was stored",
            JournalFake::new(Vec::new()).follows(vec![Entry::of(&[
                ("MESSAGE_ID", STARTING),
                ("JOB_ID", "7"),
                ("INVOCATION_ID", "inv"),
            ])]),
        ),
    ] {
        let e = begin(&journal, &gate_then([start()])).err().expect(what);

        assert!(
            matches!(e, Error::RequestInDoubt { reached: true, .. }),
            "{what}: the request was sent, so the run may have happened: {e:?}"
        );
    }
}

/// Everything the run needs once the request is sent is made before it, so a thread or a file that
/// cannot be made sends nothing, and exactly what a run counts for is enough.
#[skuld::test]
fn a_reservation_that_cannot_be_made_sends_nothing() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let log = dir.path().join("job.log");
    // A run with its output in the journal needs two files for the follower that finds its start and
    // the read after it, two for the one that waits for its exit and the read after that, the output's
    // two, and a thread each for the start job and the output. One with a `logs` file needs the first
    // four files and the start job's thread.
    for (what, spec, files_allowed, threads_allowed) in [
        ("no file", task_spec("x", "/bin/a", None), 0, 9),
        ("five of six files", task_spec("x", "/bin/a", None), 5, 9),
        ("no thread", task_spec("x", "/bin/a", None), 9, 0),
        ("one of two threads", task_spec("x", "/bin/a", None), 9, 1),
        ("three of four files, with logs", logged_task(&log), 3, 9),
        ("no thread, with logs", logged_task(&log), 9, 0),
    ] {
        let _files = files::temp_files(files_allowed);
        let _threads = threads::threads(threads_allowed);
        let journal = JournalFake::new(Vec::new());
        let client = gate_then([]);
        let mgr = manager(&client, Fake::new([]), journal.clone());
        let mut held = held(&mgr);

        let e = Backend::begin_run(&mgr, fragment(&spec), &mut held).err().expect(what);

        assert!(matches!(e, Error::Reservation { id: Some(_), .. }), "{what}: {e:?}");
        assert!(client.calls().is_empty(), "{what}: {:?}", client.calls());
        assert_eq!(journal.syncs(), 0, "{what}: nothing was run");
    }

    for (what, spec, files_allowed, threads_allowed) in [
        ("journal output", task_spec("x", "/bin/a", None), 6, 2),
        ("logs", logged_task(&log), 4, 1),
    ] {
        let _files = files::temp_files(files_allowed);
        let _threads = threads::threads(threads_allowed);
        let journal = JournalFake::new(Vec::new()).follows(vec![starting(7, "inv", "c1")]);
        let mgr = manager(&gate_then([start()]), Fake::new([]), journal);
        let mut held = held(&mgr);

        Backend::begin_run(&mgr, fragment(&spec), &mut held).unwrap_or_else(|e| panic!("{what}: {e:?}"));
    }
}

fn logged_task(path: &Path) -> DaemonSpec {
    let common = DaemonFields {
        logs: Some(path.to_path_buf()),
        ..base_fields("x", vec!["/bin/a".to_string()]).common
    };
    TaskSpec::new(TaskFields {
        common,
        schedule: None,
        stop_action: Default::default(),
    })
    .expect("a task with logs")
    .into()
}

fn log_source(run: &Run) -> (std::path::PathBuf, u64) {
    match run.output() {
        OutputSource::LogFile { path, offset, marker } => {
            let marker = marker.expect("a systemd task's runs write a marker to the file too");
            assert_eq!(
                (
                    marker.prefix,
                    marker.line.as_str(),
                    marker.id_len,
                    marker.earlier_start_possible
                ),
                ("goetia-run", "goetia-run inv", 32, true)
            );
            (path, offset)
        }
        _ => panic!("a task with `logs` shows its log file"),
    }
}

/// The offset is the file's length before the request: a run that is quicker than `begin_run`'s
/// return has already written after it.
#[skuld::test]
fn the_log_offset_is_measured_before_the_request() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("job.log");
    std::fs::write(&path, "an earlier run\n").expect("the log");
    let earlier = std::fs::metadata(&path).expect("the log").len();
    let writes = path.clone();
    let client = gate_then([start().then(move || {
        let mut file = std::fs::OpenOptions::new().append(true).open(&writes).expect("the log");
        file.write_all(b"this run\n").expect("a line");
    })]);
    let journal = JournalFake::new(Vec::new()).follows(vec![starting(7, "inv", "c1")]);
    let mgr = manager(&client, Fake::new([]), journal.clone());
    let mut held = held(&mgr);

    let run = Backend::begin_run(&mgr, fragment(&logged_task(&path)), &mut held).expect("begin_run");

    assert_eq!(log_source(&run), (path.clone(), earlier));
    assert!(std::fs::metadata(&path).unwrap().len() > earlier, "the request wrote");
    assert_eq!(
        journal.tails(),
        0,
        "a run whose output is a file needs no tail of the journal"
    );
}

#[skuld::test]
fn a_log_file_that_is_not_there_is_offset_zero() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("not-yet.log");
    let journal = JournalFake::new(Vec::new()).follows(vec![starting(7, "inv", "c1")]);
    let client = gate_then([start()]);
    let mgr = manager(&client, Fake::new([]), journal);
    let mut held = held(&mgr);

    let run = Backend::begin_run(&mgr, fragment(&logged_task(&path)), &mut held).expect("begin_run");

    assert_eq!(log_source(&run), (path, 0));
}

#[skuld::test]
fn a_log_whose_length_cannot_be_read_fails_before_anything_is_sent() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    // A path through a regular file: its metadata is `ENOTDIR`, not "not found".
    let file = dir.path().join("file");
    std::fs::write(&file, "").expect("a file");
    let client = gate_then([]);
    let mgr = manager(&client, Fake::new([]), JournalFake::new(Vec::new()));
    let mut held = held(&mgr);

    let e = Backend::begin_run(&mgr, fragment(&logged_task(&file.join("job.log"))), &mut held)
        .err()
        .expect("the length cannot be read");

    assert!(matches!(e, Error::Os { .. }), "{e:?}");
    assert!(client.calls().is_empty(), "{:?}", client.calls());
}

// wait ================================================================================================================

#[skuld::test]
fn wait_decodes_each_exit() {
    for (what, entries, expected) in [
        ("Deactivated successfully", vec![deactivated("inv")], Ok(Exit::Code(0))),
        ("exited/3", vec![main_exited("inv", "exited", "3")], Ok(Exit::Code(3))),
        (
            "exited/203",
            vec![main_exited("inv", "exited", "203")],
            Ok(Exit::Code(203)),
        ),
        (
            "killed/15, as a stop ends it",
            vec![main_exited("inv", "killed", "15")],
            Ok(Exit::Signal(15)),
        ),
        ("killed/9", vec![main_exited("inv", "killed", "9")], Ok(Exit::Signal(9))),
        (
            "dumped/11 is the signal",
            vec![main_exited("inv", "dumped", "11")],
            Ok(Exit::Signal(11)),
        ),
        (
            "entries that are neither are passed",
            vec![
                Entry::of(&[("MESSAGE", "something"), ("INVOCATION_ID", "inv")]),
                deactivated("inv"),
            ],
            Ok(Exit::Code(0)),
        ),
        ("an unknown EXIT_CODE", vec![main_exited("inv", "weird", "3")], Err(())),
        ("no status", vec![main_exited("inv", "exited", "x")], Err(())),
    ] {
        let journal = running(entries);
        let run = begun(&journal);

        let exit = run.wait();

        match (exit, expected) {
            (Ok(exit), Ok(expected)) => assert_eq!(exit, expected, "{what}"),
            (Err(Error::RunUnrecorded { id, .. }), Err(())) => assert_eq!(id, "x", "{what}"),
            (other, expected) => panic!("{what}: {other:?}, expected {expected:?}"),
        }
    }
}

/// An exit entry that does not say how the run ended is an unrecorded exit that says what the entry
/// lacked in the words it always did, and the failure to read the entry is the error's cause, which the
/// one search reaches. A unit that failed with no exit has no such cause.
#[skuld::test]
fn an_exit_entry_that_cannot_be_read_is_an_unrecorded_exit_with_that_failure_as_its_cause() {
    let read = |entries| begun(&running(entries)).wait().expect_err("no exit was established");
    let lacking =
        |e: &Error| crate::error::error_tests::finds_error(e, |e| matches!(e, Error::IncompleteAnswer { .. }));

    let unreadable = read(vec![main_exited("inv", "exited", "x")]);
    assert!(matches!(unreadable, Error::RunUnrecorded { .. }), "{unreadable:?}");
    assert!(lacking(&unreadable), "{unreadable:?}");
    assert_eq!(
        unreadable.report().to_string(),
        "the run of `x` ended without recording its exit status: its exit entry in the journal does not say how it ended: `journalctl` answered without an exit status, so goetia cannot tell its live state"
    );

    let failed = read(vec![failed_with("inv", "resources")]);
    assert!(!lacking(&failed), "{failed:?}");
    assert_eq!(
        failed.report().to_string(),
        "the run of `x` ended without recording its exit status: systemd failed the unit as `resources` and recorded no exit for the run"
    );
}

/// "Failed with result": the unit failed.
fn failed_with(invocation: &str, result: &str) -> Entry {
    Entry::of(&[
        ("MESSAGE_ID", FAILED_WITH_RESULT),
        ("INVOCATION_ID", invocation),
        ("UNIT_RESULT", result),
    ])
}

/// A "Failed with result" with no exit entry before it does not say the run never ran (a process that
/// outlives SIGKILL, or an exit entry journald dropped, ends the same way): the exit is not established,
/// `RunUnrecorded` naming the unit's result. A control process's exit entry (an `ExecStartPre=`) is not
/// an exit: the "Failed with result" after it is the first end. An exit entry before it, which is what
/// every run that has a process has, is the run's.
#[skuld::test]
fn the_first_terminal_entry_ends_the_wait_and_a_failure_before_any_exit_is_an_unrecorded_exit() {
    let control = Entry::of(&[
        ("MESSAGE_ID", MAIN_PROCESS_EXITED),
        ("INVOCATION_ID", "inv"),
        ("EXIT_CODE", "exited"),
        ("EXIT_STATUS", "1"),
        ("COMMAND", "ExecStartPre"),
    ]);
    for (what, entries, expected) in [
        (
            "Failed with result first",
            vec![failed_with("inv", "resources")],
            Err("resources"),
        ),
        (
            "a control process's exit, then Failed with result",
            vec![control, failed_with("inv", "exit-code")],
            Err("exit-code"),
        ),
        (
            "an exit entry, then Failed with result",
            vec![main_exited("inv", "exited", "217"), failed_with("inv", "exit-code")],
            Ok(Exit::Code(217)),
        ),
    ] {
        let journal = running(entries);

        let exit = begun(&journal).wait();

        match (exit, expected) {
            (Ok(exit), Ok(expected)) => assert_eq!(exit, expected, "{what}"),
            (Err(e @ Error::RunUnrecorded { .. }), Err(result)) => {
                assert!(e.is_indeterminate(), "{what}");
                let message = e.to_string();
                assert!(
                    message.contains(&format!("failed the unit as `{result}`")),
                    "{what}: {message}"
                );
                assert!(message.contains("recorded no exit"), "{what}: {message}");
            }
            (other, expected) => panic!("{what}: {other:?}, expected {expected:?}"),
        }
    }
}

/// What the wait asks for: of the entries of the run, its Starting entry and those that can say how it ended.
fn exit_query() -> Vec<String> {
    [
        "UNIT=x.service".to_string(),
        "INVOCATION_ID=inv".to_string(),
        format!("MESSAGE_ID={STARTING}"),
        format!("MESSAGE_ID={MAIN_PROCESS_EXITED}"),
        format!("MESSAGE_ID={DEACTIVATED}"),
        format!("MESSAGE_ID={FAILED_WITH_RESULT}"),
    ]
    .to_vec()
}

/// An entry the query does not match cannot take a follower past the exit, and "Failed with result", which
/// it does match, has the journal read once more.
#[skuld::test]
fn wait_follows_only_the_runs_starting_and_terminal_entries() {
    let journal = running(vec![deactivated("inv")]);
    let run = begun(&journal);

    run.wait().expect("the exit");

    assert_eq!(
        journal.followed()[1],
        (exit_query(), None),
        "from the start of the journal"
    );
    assert_eq!(journal.read_after_calls(), [], "an exit needs no second read");
}

/// A follower can pass over the exit entry in a file journald replaces and give the "Failed with result"
/// after it. The exit is then in the journal, and a read from its start has it.
#[skuld::test]
fn an_exit_the_follower_passed_over_is_read_once_the_unit_is_seen_to_have_failed() {
    let failed = || failed_with("inv", "exit-code");
    let no_exit = "systemd failed the unit as `exit-code` and recorded no exit for the run";
    let unread = "systemd failed the unit as `exit-code`, and the journal could not be read again for the run's exit";
    let followed = || running(vec![starting(7, "inv", "c1"), failed()]);
    for (what, journal, expected) in [
        (
            "the exit, then the failure",
            followed().then_reads(vec![
                starting(7, "inv", "c1"),
                main_exited("inv", "exited", "3"),
                failed(),
            ]),
            Ok(Exit::Code(3)),
        ),
        (
            "a success, then the failure",
            followed().then_reads(vec![starting(7, "inv", "c1"), deactivated("inv"), failed()]),
            Ok(Exit::Code(0)),
        ),
        (
            "the failure alone",
            followed().then_reads(vec![starting(7, "inv", "c1"), failed()]),
            Err((no_exit, None)),
        ),
        ("nothing", followed().then_reads(Vec::new()), Err((no_exit, None))),
        ("an error", followed().then_fails(), Err((unread, Some("it failed")))),
        (
            "an error after the Starting entry",
            followed().then_reads_then_fails(vec![starting(7, "inv", "c1")]),
            Err((unread, Some("it failed"))),
        ),
        (
            "the exit, with an error after it",
            followed().then_reads_then_fails(vec![starting(7, "inv", "c1"), main_exited("inv", "exited", "3")]),
            Ok(Exit::Code(3)),
        ),
    ] {
        let exit = begun(&journal).wait();

        match (exit, expected) {
            (Ok(exit), Ok(expected)) => assert_eq!(exit, expected, "{what}"),
            (Err(Error::RunUnrecorded { id, reason, source }), Err((expected, cause))) => {
                assert_eq!((id.as_str(), reason.as_str()), ("x", expected), "{what}");
                let source = source.map(|source| source.report().to_string());
                assert_eq!(source.is_some(), cause.is_some(), "{what}: {source:?}");
                assert!(source.unwrap_or_default().contains(cause.unwrap_or_default()), "{what}");
            }
            (other, expected) => panic!("{what}: {other:?}, expected {expected:?}"),
        }
        assert_eq!(journal.read_after_calls(), [(exit_query(), None)], "{what}: one read");
        assert_eq!(journal.scopes().last(), Some(&("read_after", Scope::Manager)), "{what}");
        assert_eq!(journal.syncs(), 0, "{what}");
    }
}

/// A wait that lost the run (the follower ended, could not be made, failed) does not know the run
/// ended, so it says it lost track of it: indeterminate, and never "ended without recording".
fn assert_lost_track(e: &Error) {
    assert!(matches!(e, Error::RequestInDoubt { reached: true, .. }), "{e:?}");
    assert!(e.is_indeterminate(), "{e:?}");
    let message = e.to_string();
    assert!(message.contains("lost track"), "{message}");
    assert!(!message.contains("ended"), "{message}");
}

#[skuld::test]
fn a_wait_whose_journal_ends_first_lost_track_of_the_run() {
    let journal = JournalFake::new(Vec::new())
        .follows(vec![starting(7, "inv", "c1")])
        .follows_then_ends(vec![starting(7, "inv", "c1")]);

    let e = begun(&journal).wait().expect_err("no exit was found");

    assert_lost_track(&e);
}

#[skuld::test]
fn a_wait_whose_journal_cannot_be_followed_lost_track_of_the_run() {
    let run = begun(&running(Vec::new()));
    // The journal is gone by the time the wait asks.
    let run = Run {
        journal: Arc::new(JournalFake::unreadable()),
        ..run
    };

    let e = run.wait().expect_err("the journal cannot be followed");

    assert_lost_track(&e);
    assert!(e.report().to_string().contains("no journal"), "{e}");
}

// The start job's end -------------------------------------------------------------------------------------------------

/// The reply of `systemctl list-jobs --no-legend` when the manager holds no job.
fn no_jobs() -> Reply {
    reply(&["list-jobs"], exited(0, "", ""))
}

/// The reply when the manager still holds job 7, queued behind another.
fn job_7_waits() -> Reply {
    reply(
        &["list-jobs"],
        exited(0, "7 x.service start waiting\n3 y.service start running\n", ""),
    )
}

fn the_job() -> Vec<String> {
    call(&["UNIT=x.service", "JOB_ID=7"])
}

/// A start job canceled before it ran (a `stop` racing the request) writes no Starting entry and no
/// result: its end is that the manager no longer holds it. The follower is ended, the journal synced
/// and read once more, and a job with nothing in it is indeterminate: a canceled job and a journal
/// that keeps no manager messages look the same.
#[skuld::test]
fn a_start_job_that_ended_with_nothing_in_the_journal_is_indeterminate() {
    let journal = JournalFake::new(Vec::new()).follows(Vec::new()).then_reads(Vec::new());

    let e = begin(&journal, &gate_then([start(), no_jobs()]))
        .err()
        .expect("no run was found");

    assert!(matches!(e, Error::RequestInDoubt { reached: true, .. }), "{e:?}");
    assert!(e.is_indeterminate());
    assert_eq!(
        e.to_string(),
        "`systemctl start x.service` reached the service manager, but goetia lost track of it before its \
         outcome was confirmed: the start request's job ended with no record of a run in the journal: it was \
         canceled before it ran, or this journal keeps no service-manager messages"
    );
    assert_eq!(journal.stops(), 1, "the follower was ended");
    assert_eq!(journal.syncs(), 1, "what was written before the job ended is stored");
    assert_eq!(
        journal.read_after_calls(),
        [(the_job(), None)],
        "the job's entries, once more"
    );
}

/// The manager's job is gone before journald has stored the Starting entry: the read after the sync
/// finds it, and the run is followed.
#[skuld::test]
fn a_starting_entry_that_was_not_stored_yet_when_the_job_ended_is_found_after_the_sync() {
    let journal = JournalFake::new(Vec::new())
        .follows(Vec::new())
        .then_reads(vec![starting(7, "inv", "c1")]);

    let run = begin(&journal, &gate_then([start(), no_jobs()])).expect("the run began");

    assert_eq!(run.invocation, "inv");
}

/// The same for the end of a job that never began a run, whose entry was not stored yet: the journal
/// records the failure, so the run is known not to have happened.
#[skuld::test]
fn a_job_result_that_was_not_stored_yet_when_the_job_ended_is_the_reason() {
    let journal = JournalFake::new(Vec::new())
        .follows(Vec::new())
        .then_reads(vec![job_ended(7, "prev", "dependency")]);

    let e = begin(&journal, &gate_then([start(), no_jobs()]))
        .err()
        .expect("no run began");

    assert!(
        matches!(&e, Error::RunNotStarted { reason, .. } if reason.contains("dependency")),
        "{e:?}"
    );
}

/// The Starting entry answers, so what the read would give after it does not matter.
#[skuld::test]
fn a_starting_entry_found_after_the_sync_is_the_run_though_the_read_would_then_fail() {
    let journal = JournalFake::new(Vec::new())
        .follows(Vec::new())
        .then_reads_then_fails(vec![starting(7, "inv", "c1")]);

    let run = begin(&journal, &gate_then([start(), no_jobs()])).expect("the run began");

    assert_eq!(run.invocation, "inv");
}

/// A job the manager still holds is looked for again, until it is gone.
#[skuld::test]
fn a_job_that_is_still_queued_is_looked_for_again() {
    let journal = JournalFake::new(Vec::new()).follows(Vec::new()).then_reads(Vec::new());
    let client = gate_then([start(), job_7_waits(), job_7_waits(), no_jobs()]);

    let e = begin(&journal, &client).err().expect("no run was found");

    assert!(matches!(e, Error::RequestInDoubt { .. }), "{e:?}");
    assert_eq!(
        client.calls().len(),
        2 + 1 + 3,
        "the gate's two probes, the start, three looks: {:?}",
        client.calls()
    );
}

/// A look at the jobs that fails does not say the job ended or did not: the run may have happened.
#[skuld::test]
fn a_look_at_the_jobs_that_fails_is_in_doubt() {
    let journal = JournalFake::new(Vec::new()).follows(Vec::new());
    let failing = reply(&["list-jobs"], exited(1, "", "Failed to list jobs: boom\n"));

    let e = begin(&journal, &gate_then([start(), failing]))
        .err()
        .expect("the job is not known to have ended");

    assert!(matches!(e, Error::RequestInDoubt { reached: true, .. }), "{e:?}");
    assert_eq!(journal.syncs(), 0);
}

/// Entries of the job that arrive first end the search: the watcher is never asked, and has let go of the
/// follower when `begin_run` returns.
#[skuld::test]
fn a_starting_entry_that_comes_first_asks_nothing_of_the_manager() {
    let journal = JournalFake::new(Vec::new()).follows(vec![starting(7, "inv", "c1")]);
    let client = gate_then([start()]);

    begin(&journal, &client).expect("begin_run");

    assert_eq!(journal.stops(), 0);
    assert_eq!(
        client.calls().len(),
        2 + 1,
        "the gate's two probes and the start: {:?}",
        client.calls()
    );
}

// Output before the Starting entry ------------------------------------------------------------------------------------

/// PID 1 spawns the process before it logs Starting, so the marker can be journalled first. The output
/// is read from where the journal ended before the request, and a marker before the Starting entry is
/// found.
#[skuld::test]
fn a_marker_journalled_before_the_starting_entry_is_found() {
    let journal = JournalFake::new(Vec::new())
        .ends_at("c0")
        .follows(vec![starting(7, "inv", "c5")])
        .follows(vec![marker("c3", "s1", "inv"), line("c4", "s1", "out")])
        .then_reads(Vec::new());
    let run = begun(&journal);
    let OutputSource::Journal(output) = run.output() else {
        panic!("the output is in the journal")
    };
    let (end, ended) = crossbeam_channel::bounded::<()>(0);
    drop(end);
    let mut out = Vec::new();

    output
        .stream(
            &mut RunOutput::new(&mut out),
            &mut Vec::new(),
            &ended,
            &AtomicBool::new(true),
        )
        .expect("the stream");

    assert_eq!(String::from_utf8(out).unwrap(), "out\n");
    assert_eq!(
        journal.followed()[1],
        (stdout_query("x.service"), Some("c0".to_string())),
        "the unit's lines after where the journal ended before the request"
    );
}

/// A journal with no entry yet is followed from its start.
#[skuld::test]
fn an_empty_journal_is_followed_for_the_output_from_its_start() {
    let journal = JournalFake::new(Vec::new())
        .follows(vec![starting(7, "inv", "c5")])
        .follows(vec![marker("c3", "s1", "inv")])
        .then_reads(Vec::new());
    let run = begun(&journal);
    let OutputSource::Journal(output) = run.output() else {
        panic!("the output is in the journal")
    };
    let (end, ended) = crossbeam_channel::bounded::<()>(0);
    drop(end);

    output
        .stream(
            &mut RunOutput::new(&mut Vec::new()),
            &mut Vec::new(),
            &ended,
            &AtomicBool::new(true),
        )
        .expect("the stream");

    assert_eq!(journal.followed()[1], (stdout_query("x.service"), None));
}

/// Where the journal ends is read before the request, so a journal that cannot be asked sends nothing.
#[skuld::test]
fn a_journal_that_cannot_say_where_it_ends_sends_nothing() {
    let journal = JournalFake::new(Vec::new()).tail_fails();
    let client = gate_then([]);

    let e = begin(&journal, &client).err().expect("nothing was sent");

    assert!(!matches!(e, Error::RequestInDoubt { .. }), "{e:?}");
    assert!(client.calls().is_empty(), "{:?}", client.calls());
}

// stream ==============================================================================================================

/// The output of the run of invocation `inv` that began at cursor `c1`, over `journal`.
fn output_over(journal: Arc<dyn Journal>) -> JournalOutput {
    JournalOutput {
        unit: "x.service".to_string(),
        invocation: "inv".to_string(),
        cursor: Some(Cursor::of("c1")),
        journal,
        // What `begin_run` made: a file for the follower and one for the read after it.
        draws: Reservation::make(0, 2).expect("temp files"),
        watcher: Standby::new("goetia run output", watch).expect("a thread"),
    }
}

/// What the stream shows once the run has ended, where goetia has nothing to say.
fn shown_after_the_end(journal: &JournalFake) -> (Result<()>, Vec<u8>) {
    let (result, out, said) = streamed(output_over(Arc::new(journal.clone())), true);
    assert_eq!(said, "");
    (result, out)
}

/// What the stream shows once the run has ended, its exit recorded by the wait or not, and what goetia says beside it.
fn streamed(output: JournalOutput, exit_recorded: bool) -> (Result<()>, Vec<u8>, String) {
    let (end, ended) = crossbeam_channel::bounded::<()>(0);
    drop(end);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let result = output.stream(
        &mut RunOutput::new(&mut out),
        &mut err,
        &ended,
        &AtomicBool::new(exit_recorded),
    );
    (result, out, String::from_utf8(err).unwrap())
}

/// A watcher thread that cannot be handed its share (it ended first) would leave the live read
/// blocked on a follower nothing stops, so nothing is read live and the output is shown at the end.
#[skuld::test]
fn a_watcher_that_cannot_be_handed_its_share_leaves_the_output_to_the_last_read() {
    let journal = JournalFake::new(Vec::new())
        .follows(vec![marker("c2", "s1", "inv")])
        .then_reads(vec![marker("c2", "s1", "inv"), line("c3", "s1", "a")]);
    let (watcher, thread) = Standby::<Watch>::with(
        "goetia run output",
        // A thread that ends without ever waiting for its share.
        |_name, _run| Ok(std::thread::spawn(|| {})),
        watch,
    )
    .expect("a thread");
    thread.join().expect("the thread ended");
    let output = JournalOutput {
        watcher,
        ..output_over(Arc::new(journal.clone()))
    };

    let (result, out, said) = streamed(output, true);

    result.expect("the last read has the whole output");
    assert_eq!(String::from_utf8(out).unwrap(), "a\n");
    assert_eq!(
        said,
        not_live("failed to follow the run's output: the thread that ends the read when the run ends is gone")
    );
}

/// The manager's entries (a run's Starting entry, its exit) are read from the system journal alone.
#[skuld::test]
fn the_starting_entry_and_the_exit_are_read_in_the_manager_scope() {
    let journal = running(vec![deactivated("inv")]);

    begun(&journal).wait().expect("the exit");

    assert_eq!(
        journal.scopes(),
        [("follow", Scope::Manager), ("follow", Scope::Manager)],
        "the Starting entry, then the exit"
    );
}

/// A run's output (the follow for the marker, the final read after the end) is read from every journal
/// the reader may open, since a unit that runs as a regular uid writes it to a user journal.
#[skuld::test]
fn the_output_is_read_in_the_output_scope() {
    let journal = JournalFake::new(Vec::new())
        .follows(vec![marker("c2", "s1", "inv")])
        .then_reads(vec![line("c3", "s1", "last")]);

    let (result, _) = shown_after_the_end(&journal);

    result.expect("the stream");
    assert_eq!(
        journal.scopes(),
        [("follow", Scope::Output), ("read_after", Scope::Output)]
    );
}

/// Every line of the output is shown, and the Starting entry can come after those of an older job with its number, so
/// each entry of the two is checked for a rotation before it. The exit is the first entry that no later one can hide.
#[skuld::test]
fn only_the_exit_is_checked_for_a_rotation_at_its_start_alone() {
    let journal = running(vec![deactivated("inv")]).follows(vec![marker("c2", "s1", "inv")]);

    begun(&journal).wait().expect("the exit");
    let (result, _) = shown_after_the_end(&journal);

    result.expect("the stream");
    assert_eq!(
        journal.checks(),
        [
            RotationCheck::Throughout,
            RotationCheck::AtStart,
            RotationCheck::Throughout
        ],
        "the Starting entry, the exit, the output"
    );
}

/// A line is written with the newline the program wrote and no other: a last line with none (`eof`),
/// the pieces of a line cut at `LineMax` (`line-max`) and a line left unterminated when another
/// process wrote next (`pid-change`) end where the program's text did, and a line ended by a NUL
/// byte (`nul`) ends with it. No `_LINE_BREAK` is a newline, and so is one this does not know.
#[skuld::test]
fn output_ends_each_line_as_the_program_ended_it() {
    for (what, breaks, expected) in [
        ("none", vec![None, None], "one\ntwo\n"),
        ("a last line with no newline", vec![None, Some("eof")], "one\ntwo"),
        ("the pieces of a long line", vec![Some("line-max"), None], "onetwo\n"),
        ("a line another process cut", vec![Some("pid-change"), None], "onetwo\n"),
        ("a NUL", vec![Some("nul"), None], "one\0two\n"),
        ("a break not known", vec![Some("future"), None], "one\ntwo\n"),
    ] {
        let at = |text, cursor, how: Option<&str>| match how {
            Some(how) => broken(cursor, "s1", text, how),
            None => line(cursor, "s1", text),
        };
        let journal = JournalFake::new(Vec::new())
            .follows(vec![
                marker("c2", "s1", "inv"),
                at("one", "c3", breaks[0]),
                at("two", "c4", breaks[1]),
            ])
            .then_reads(Vec::new());

        let (result, out) = shown_after_the_end(&journal);

        result.expect("the stream");
        assert_eq!(String::from_utf8(out).unwrap(), expected, "{what}");
    }
}

/// The lines read after the follower is stopped end as the live ones do.
#[skuld::test]
fn the_lines_read_after_the_end_keep_their_line_breaks() {
    let journal = JournalFake::new(Vec::new())
        .follows(vec![marker("c2", "s1", "inv")])
        .then_reads(vec![line("c3", "s1", "head"), broken("c4", "s1", "tail", "eof")]);

    let (result, out) = shown_after_the_end(&journal);

    result.expect("the stream");
    assert_eq!(String::from_utf8(out).unwrap(), "head\ntail");
}

/// The run's output is the lines of the marker's stream, the marker not among them, and another
/// stream's lines are never shown, whether they come first or between the run's own.
#[skuld::test]
fn output_is_the_lines_of_the_markers_stream_minus_the_marker() {
    let journal = JournalFake::new(Vec::new())
        .follows(vec![
            line("c2", "s9", "a run that came first"),
            marker("c3", "s1", "inv"),
            line("c4", "s9", "a run in between"),
            line("c5", "s1", "first"),
            line("c6", "s1", "second"),
        ])
        .then_reads(vec![line("c7", "s1", "third")]);

    let (result, out) = shown_after_the_end(&journal);

    result.expect("the stream");
    assert_eq!(String::from_utf8(out).unwrap(), "first\nsecond\nthird\n");
    assert_eq!(
        journal.followed(),
        [(stdout_query("x.service"), Some("c1".to_string()))],
        "the unit's own lines after where the journal ended before the request"
    );
    assert_eq!(
        journal.read_after_calls(),
        [(stdout_query("x.service"), Some("c6".to_string()))],
        "what is left is read through the unit's lines, after the stream's last line shown"
    );
}

/// The rest is read through the unit's lines and the run's stream is picked out of them, so an entry of
/// another stream is not shown.
#[skuld::test]
fn the_rest_of_the_stream_shows_only_the_stream() {
    let journal = JournalFake::new(Vec::new())
        .follows(vec![marker("c2", "s1", "inv")])
        .then_reads(vec![
            line("c3", "s1", "mine"),
            line("c4", "s2", "the next run's"),
            line("c5", "s1", "also mine"),
        ]);

    let (result, out) = shown_after_the_end(&journal);

    result.expect("the stream");
    assert_eq!(String::from_utf8(out).unwrap(), "mine\nalso mine\n");
}

/// A copy of a line journald stored twice across a file rotation is indexed under the unit's fields
/// and not `_STREAM_ID`. Both reads go through the unit's lines, so where the follower stopped does
/// not decide whether it shows.
#[skuld::test]
fn a_copy_indexed_by_the_unit_and_not_by_the_stream_is_shown_in_the_live_part_and_in_the_rest() {
    let journal = JournalFake::new(Vec::new())
        .follows(vec![
            marker("c2", "s1", "inv"),
            line("c3", "s1", "a"),
            line("c4", "s1", "b"),
            line("c5", "s1", "b"),
        ])
        .then_reads(vec![line("c6", "s1", "c"), line("c7", "s1", "c")])
        .unindexed("c4", "_STREAM_ID")
        .unindexed("c6", "_STREAM_ID");

    let (result, out) = shown_after_the_end(&journal);

    result.expect("the stream");
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "a
b
b
c
c
"
    );
    journal.assert_spent();
}

/// The marker is the first line of its stream only: the same text again is the program's.
#[skuld::test]
fn only_the_first_line_with_the_markers_text_is_the_marker() {
    let journal = JournalFake::new(Vec::new()).follows(vec![
        marker("c2", "s1", "inv"),
        marker("c3", "s1", "inv"),
        line("c4", "s9", "goetia-run inv"),
    ]);

    let (result, out) = shown_after_the_end(&journal);

    result.expect("the stream");
    assert_eq!(String::from_utf8(out).unwrap(), "goetia-run inv\n");
}

/// A run that printed nothing has its stream all the same: the marker alone, and no note.
#[skuld::test]
fn a_run_that_printed_nothing_shows_nothing_and_no_note() {
    let journal = JournalFake::new(Vec::new()).follows(vec![marker("c2", "s1", "inv")]);

    let (result, out) = shown_after_the_end(&journal);

    result.expect("the stream");
    assert_eq!(out, b"");
}

/// A marker the follower had not delivered when the run ended is found by the final read of the
/// unit's lines after where the journal ended before the request, and the run's lines are the
/// stream's from there.
#[skuld::test]
fn a_marker_the_follower_did_not_deliver_is_found_by_the_final_read() {
    let log = Log::default();
    let journal = JournalFake::new(Vec::new())
        .logging(&log)
        .follows(vec![line("c2", "s9", "another run's")])
        .then_reads(vec![
            line("c2", "s9", "another run's"),
            marker("c3", "s1", "inv"),
            line("c4", "s1", "a"),
            line("c5", "s9", "another run's, between"),
            line("c6", "s1", "b"),
        ]);

    let (result, out) = shown_after_the_end(&journal);

    result.expect("the stream");
    assert_eq!(String::from_utf8(out).unwrap(), "a\nb\n");
    assert_eq!(
        journal.read_after_calls(),
        [(stdout_query("x.service"), Some("c1".to_string()))],
        "with no marker found, the unit's lines after where the output began"
    );
    assert_eq!(
        log.lock().unwrap().iter().map(String::as_str).collect::<Vec<_>>(),
        [
            format!("follow {}", stdout_query("x.service").join(" ")).as_str(),
            "sync",
            "read_after"
        ],
        "the follower, then the sync, then the read"
    );
}

/// No marker after the terminal entry, the sync and a final read: the run's lines cannot be told from
/// another's, so none is shown, and the note names what can lose the marker, and the remedy for each.
#[skuld::test]
fn no_marker_after_the_end_is_a_note_and_nothing_else() {
    let journal = JournalFake::new(Vec::new())
        .follows(vec![
            line("c2", "s9", "a line of another run"),
            marker("c3", "s8", "an-earlier-invocation"),
        ])
        .then_reads(vec![line("c4", "s9", "and another")]);

    let (result, out, said) = streamed(output_over(Arc::new(journal.clone())), true);

    result.expect("a missing marker is a note, not a failure");
    assert_eq!(out, b"");
    assert_eq!(
        said,
        "[INFO] The output of this run is not shown: its marker line is not in the journal.\n\
         Hint: On systemd 255.0, `journalctl` can skip that line: update to 255.1 or newer.\n\
         Hint: Journald drops a unit's lines above its rate limit: to lift it for the whole host, set \
         `RateLimitBurst=0` under `[Journal]` in a journald.conf.d drop-in and restart systemd-journald.\n"
    );
    assert_eq!(
        journal.syncs(),
        1,
        "the sync came first, so the marker was not merely late"
    );
    assert_eq!(journal.read_after_calls().len(), 1);
}

/// The wait found no exit: the run's own error says what is wrong, and no note about a missing marker
/// is written beside it.
#[skuld::test]
fn no_marker_is_no_note_when_the_waits_exit_is_not_recorded() {
    let journal = JournalFake::new(Vec::new()).follows(vec![line("c2", "s9", "a line of another run")]);

    let (result, out, said) = streamed(output_over(Arc::new(journal.clone())), false);

    result.expect("the stream");
    assert_eq!((out.as_slice(), said.as_str()), (b"".as_slice(), ""));
    assert_eq!(journal.syncs(), 1, "what was there is still read");
}

/// A marker the journal stores without its stream cannot say which lines are the run's.
#[skuld::test]
fn a_marker_with_no_stream_is_an_incomplete_answer() {
    let bare = Entry::of(&[
        ("MESSAGE", "goetia-run inv"),
        ("__CURSOR", "c2"),
        ("_TRANSPORT", "stdout"),
    ]);
    let journal = JournalFake::new(Vec::new()).follows(vec![bare]);

    let (result, out) = shown_after_the_end(&journal);

    let e = result.expect_err("no stream id");
    assert!(matches!(e, Error::IncompleteAnswer { .. }), "{e:?}");
    assert!(out.is_empty());
}

#[skuld::test]
fn the_rest_is_read_after_sync_and_written_once() {
    let log = Log::default();
    let journal = JournalFake::new(Vec::new())
        .logging(&log)
        .follows(vec![marker("c2", "s1", "inv"), line("c3", "s1", "live")])
        .then_reads(vec![line("c4", "s1", "late one"), line("c5", "s1", "late two")]);

    let (result, out) = shown_after_the_end(&journal);

    result.expect("the stream");
    assert_eq!(String::from_utf8(out).unwrap(), "live\nlate one\nlate two\n");
    assert_eq!(
        log.lock().unwrap().iter().map(String::as_str).collect::<Vec<_>>(),
        [
            format!("follow {}", stdout_query("x.service").join(" ")).as_str(),
            "sync",
            "read_after"
        ],
        "the follower, then the sync, then the read"
    );
    assert_eq!(journal.stops(), 1, "the follower was stopped when the run ended");
}

/// A line is written as the bytes the journal holds, a control character and a byte that is not
/// UTF-8 included, and an entry with no `MESSAGE` writes nothing.
#[skuld::test]
fn a_line_is_written_as_the_bytes_the_journal_holds() {
    let bytes = Entry::parse(br#"{"MESSAGE":[27,91,49,109,255],"__CURSOR":"c3","_STREAM_ID":"s1"}"#).expect("an entry");
    let none = Entry::of(&[("__CURSOR", "c4"), ("_STREAM_ID", "s1")]);
    let long = Entry::parse(
        format!(
            r#"{{"MESSAGE":"{}","__CURSOR":"c5","_STREAM_ID":"s1"}}"#,
            "x".repeat(4088)
        )
        .as_bytes(),
    )
    .expect("an entry");
    let journal = JournalFake::new(Vec::new()).follows(vec![marker("c2", "s1", "inv"), bytes, none, long]);

    let (result, out) = shown_after_the_end(&journal);

    result.expect("the stream");
    let mut expected = vec![27, 91, 49, 109, 255, b'\n'];
    expected.extend(std::iter::repeat_n(b'x', 4088));
    expected.push(b'\n');
    assert_eq!(out, expected);
}

/// The note for a live read that failed with `cause`.
fn not_live(cause: &str) -> String {
    format!(
        "[INFO] The output can no longer be shown as it is written ({cause}). The rest is shown when the run ends, as \
         far as the journal has it.\n"
    )
}

/// What the note says of [`JournalFake::follow_fails`] and [`JournalFake::follows_then_fails`].
const NO_FOLLOWER: &str = "failed to follow the journal: no follower";

/// The reason is shown while the run goes on, and nothing is read until it ends.
#[skuld::test]
fn a_live_read_that_fails_is_noted_at_once_and_the_stream_waits_for_the_run() {
    let journal =
        JournalFake::new(Vec::new()).follows_then_fails(vec![marker("c2", "s1", "inv"), line("c3", "s1", "a")]);
    let mut streaming = Streaming::start(OutputSource::Journal(output_over(Arc::new(journal.clone()))));

    streaming.says(&not_live(NO_FOLLOWER));
    streaming.shows("a\n");
    streaming.waits_for_the_end();

    assert_eq!(journal.syncs(), 0, "the run has not ended");
    assert_eq!(journal.read_after_calls(), [], "the run has not ended");
    streaming.ends().expect("the stream");
}

#[skuld::test]
fn what_a_failed_live_read_did_not_show_is_shown_when_the_run_ends() {
    let log = Log::default();
    let journal = JournalFake::new(Vec::new())
        .logging(&log)
        .follows_then_fails(vec![marker("c2", "s1", "inv"), line("c3", "s1", "a")])
        .then_reads(vec![line("c4", "s1", "b"), line("c5", "s1", "c")]);

    let (result, out, said) = streamed(output_over(Arc::new(journal.clone())), true);

    result.expect("the output is whole");
    assert_eq!(String::from_utf8(out).unwrap(), "a\nb\nc\n");
    assert_eq!(said, not_live(NO_FOLLOWER));
    assert_eq!(
        journal.read_after_calls(),
        [(stdout_query("x.service"), Some("c3".to_string()))],
        "after the last line shown"
    );
    assert_eq!(log.lock().unwrap()[1..], ["sync", "read_after"]);
}

/// A piece of a line ends where the program's text did, so on a terminal a note behind it would read as the program's.
/// The line break is goetia's, so it is not in the output.
#[skuld::test]
fn the_note_for_a_failed_live_read_starts_a_line_of_its_own() {
    for how in ["line-max", "nul"] {
        let journal = JournalFake::new(Vec::new())
            .follows_then_fails(vec![marker("c2", "s1", "inv"), broken("c3", "s1", "one", how)])
            .then_reads(vec![line("c4", "s1", "two")]);

        let (result, out, said) = streamed(output_over(Arc::new(journal.clone())), true);

        result.expect("the output is whole");
        let piece = if how == "nul" { "one\0" } else { "one" };
        assert_eq!(String::from_utf8(out).unwrap(), format!("{piece}two\n"), "{how}");
        assert_eq!(said, format!("\n{}", not_live(NO_FOLLOWER)), "{how}");
    }
}

#[skuld::test]
fn a_follower_that_cannot_start_leaves_the_output_to_the_last_read() {
    let journal = JournalFake::new(Vec::new()).follow_fails().then_reads(vec![
        marker("c2", "s1", "inv"),
        line("c3", "s1", "a"),
        line("c4", "s1", "b"),
    ]);

    let (result, out, said) = streamed(output_over(Arc::new(journal.clone())), true);

    result.expect("the output is whole");
    assert_eq!(String::from_utf8(out).unwrap(), "a\nb\n");
    assert_eq!(said, not_live(NO_FOLLOWER));
}

/// The note has said the first failure, so the error is the second alone.
#[skuld::test]
fn a_last_read_that_fails_after_a_failed_live_read_is_the_streams_error() {
    let journal = JournalFake::new(Vec::new()).follow_fails().then_fails();
    let (result, out, said) = streamed(output_over(Arc::new(journal)), true);

    let e = result.expect_err("nothing could be read");
    assert_eq!(e.report().to_string(), "failed to read the journal: it failed");
    assert_eq!((out.as_slice(), said), (b"".as_slice(), not_live(NO_FOLLOWER)));
}

#[skuld::test]
fn a_last_read_that_fails_midway_is_the_streams_error_after_the_lines_it_gave() {
    let journal = JournalFake::new(Vec::new())
        .follows(vec![marker("c2", "s1", "inv"), line("c3", "s1", "a")])
        .then_reads_then_fails(vec![line("c4", "s1", "b")]);

    let (result, out) = shown_after_the_end(&journal);

    let e = result.expect_err("the last read failed");
    assert_eq!(e.report().to_string(), "failed to read the journal: it failed");
    assert_eq!(String::from_utf8(out).unwrap(), "a\nb\n");
}

/// The marker may be in what was not read, so nothing says that it is missing.
#[skuld::test]
fn a_last_read_that_fails_before_the_marker_is_the_streams_error_with_no_note() {
    let journal = JournalFake::new(Vec::new())
        .follows(Vec::new())
        .then_reads_then_fails(vec![line("c2", "s9", "another run's")]);

    let (result, out) = shown_after_the_end(&journal);

    let e = result.expect_err("the last read failed");
    assert_eq!(e.report().to_string(), "failed to read the journal: it failed");
    assert_eq!(String::from_utf8(out).unwrap(), "");
}

/// Nothing can be shown any more, so nothing more is read.
#[skuld::test]
fn a_failed_write_ends_the_stream_with_nothing_more_read() {
    struct Refuses;
    impl Write for Refuses {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("sink refused"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let journal =
        JournalFake::new(Vec::new()).follows_then_fails(vec![marker("c2", "s1", "inv"), line("c3", "s1", "a")]);
    let (end, ended) = crossbeam_channel::bounded::<()>(0);
    drop(end);

    let result = output_over(Arc::new(journal.clone())).stream(
        &mut RunOutput::new(&mut Refuses),
        &mut Vec::new(),
        &ended,
        &AtomicBool::new(true),
    );

    let e = result.expect_err("the line was refused");
    assert!(e.report().to_string().contains("sink refused"), "{}", e.report());
    assert_eq!(journal.syncs(), 0);
    assert_eq!(journal.read_after_calls(), []);
}

#[skuld::test]
fn a_sync_or_a_read_that_fails_ends_the_stream_with_its_error_after_what_was_shown() {
    let journal = JournalFake::new(Vec::new())
        .sync_fails()
        .follows(vec![marker("c2", "s1", "inv"), line("c3", "s1", "live")]);

    let (result, out) = shown_after_the_end(&journal);

    let e = result.expect_err("the sync failed");
    assert!(e.report().to_string().contains("it failed"), "{e}");
    assert_eq!(String::from_utf8(out).unwrap(), "live\n");
}

/// The follower is stopped when `ended` closes, and what it had was shown before: the stream waits
/// on the run, not on the clock.
#[skuld::test]
fn the_follower_is_stopped_when_the_run_ends() {
    let journal = JournalFake::new(Vec::new())
        .follows(vec![
            marker("c2", "s1", "inv"),
            line("c3", "s1", "a"),
            line("c4", "s1", "b"),
        ])
        .then_reads(vec![line("c5", "s1", "c")]);
    let mut streaming = Streaming::start(OutputSource::Journal(output_over(Arc::new(journal.clone()))));

    streaming.shows("a\nb\n");
    assert_eq!(journal.stops(), 0, "the run has not ended");
    streaming.ends().expect("the stream");

    assert_eq!(journal.stops(), 1);
    assert_eq!(journal.syncs(), 1);
}

// The real journalctl =================================================================================================

/// A `journalctl` as a shell script: the follow writes the run's marker, one whole line and half of
/// another and then waits, `--sync` succeeds, and the read of the stream after `c3` answers the line
/// the follow did not finish. The script's pid is written to `pid`.
fn follower_script(pid: &Path) -> String {
    format!(
        r#"case " $* " in
  *" --sync "*) exit 0;;
  *" -f "*) echo $$ > '{}'
     printf '{{"MESSAGE":"goetia-run inv","_STREAM_ID":"s1","__CURSOR":"c2"}}\n'
     printf '{{"MESSAGE":"a","_STREAM_ID":"s1","__CURSOR":"c3"}}\n{{"MESSAGE":"b","_STR'
     exec sleep 100000;;
  *) printf '{{"MESSAGE":"b","_STREAM_ID":"s1","__CURSOR":"c4"}}\n';;
esac"#,
        pid.display()
    )
}

/// A killed follower's half a line is no entry: it is read again after the last whole one, once. The
/// `journalctl` is gone when the stream returns.
#[skuld::test]
fn a_partial_trailing_line_is_discarded_and_reread_after_the_cursor() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let pid = dir.path().join("pid");
    let journal = Journalctl::of(
        ["/bin/sh", "-c", &follower_script(&pid), "journalctl"]
            .map(String::from)
            .to_vec(),
        Vec::new(),
    );
    let mut streaming = Streaming::start(OutputSource::Journal(output_over(Arc::new(journal))));

    streaming.shows(
        "a
",
    );
    let child = std::fs::read_to_string(&pid).expect("the follower's pid");
    assert!(
        Path::new(&format!("/proc/{}", child.trim())).exists(),
        "it is following"
    );
    // The run ends; the follower is stopped and its pipe reaches EOF.
    let (result, shown) = streaming.ends_with_output();

    result.expect("the stream");
    assert_eq!(
        shown,
        "a
b
"
    );
    assert!(
        !Path::new(&format!("/proc/{}", child.trim())).exists(),
        "the journalctl outlived the stream"
    );
}
