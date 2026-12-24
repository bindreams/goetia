//! The journal seam: what an entry is made of, how a task's last run is read out of the entries
//! newest first, and the real `journalctl` driven through `sh`.

use std::io::Write as _;
use std::path::Path;

use super::fake::Fake;
use super::journalctl::unlisted_kind;
use super::*;
use crate::backend::systemd::manager::discover::discover_tests::mkfifo;
use crate::manager::Budget;
use crate::manager::budget::Deadline;

// Entries =============================================================================================================

fn at(micros: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_micros(micros)
}

/// "Starting `<unit>`...", written at `micros`.
fn starting(invocation: &str, micros: u64) -> Entry {
    Entry::of(&[
        ("MESSAGE_ID", STARTING),
        ("INVOCATION_ID", invocation),
        ("__REALTIME_TIMESTAMP", &micros.to_string()),
    ])
}

/// "Main process exited", with `EXIT_CODE` and `EXIT_STATUS` as the manager writes them.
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

/// An entry that is about the unit and says nothing of a run's start or end ("Failed to start").
fn other(invocation: &str) -> Entry {
    Entry::of(&[
        ("MESSAGE_ID", "be02cf6855d2428ba40df7e9d022f03d"),
        ("INVOCATION_ID", invocation),
    ])
}

/// "Failed with result `result`": the unit failed, which a run whose process never exited ends with.
fn failed_with(invocation: &str, result: &str) -> Entry {
    Entry::of(&[
        ("MESSAGE_ID", FAILED_WITH_RESULT),
        ("INVOCATION_ID", invocation),
        ("UNIT_RESULT", result),
    ])
}

/// "Control process exited" (an `ExecStartPre=` and the like): the same `MESSAGE_ID` and fields as a
/// main process's, told apart by `COMMAND`.
fn control_exited(invocation: &str, status: &str) -> Entry {
    Entry::of(&[
        ("MESSAGE_ID", MAIN_PROCESS_EXITED),
        ("INVOCATION_ID", invocation),
        ("EXIT_CODE", "exited"),
        ("EXIT_STATUS", status),
        ("COMMAND", "ExecStartPre"),
    ])
}

fn run(entries: Vec<Entry>) -> Result<LastRun> {
    last_run(&Fake::new(entries), "x.service")
}

#[skuld::test]
fn last_result_reads_the_newest_run() {
    let ended = |exit| LastRun {
        started: Some(at(1_000)),
        invocation: Some("a".to_string()),
        ended: true,
        exit: Some(exit),
    };
    // Each walk is newest first: the run's terminal entry, then its Starting entry.
    for (what, entries, expected) in [
        (
            "exited/3",
            vec![main_exited("a", "exited", "3"), starting("a", 1_000)],
            ended(Exit::Code(3)),
        ),
        (
            "killed/15",
            vec![main_exited("a", "killed", "15"), starting("a", 1_000)],
            ended(Exit::Signal(15)),
        ),
        (
            "dumped/11",
            vec![main_exited("a", "dumped", "11"), starting("a", 1_000)],
            ended(Exit::Signal(11)),
        ),
        (
            "Deactivated successfully",
            vec![deactivated("a"), starting("a", 1_000)],
            ended(Exit::Code(0)),
        ),
        (
            "entries that are neither the start nor the end are walked past",
            vec![
                other("a"),
                main_exited("a", "exited", "3"),
                other("a"),
                starting("a", 1_000),
            ],
            ended(Exit::Code(3)),
        ),
    ] {
        assert_eq!(run(entries).expect(what), expected, "{what}");
    }
}

#[skuld::test]
fn an_older_runs_terminal_entry_is_not_taken_for_the_newest_runs() {
    // `b` is the newest run and has not ended: `a`'s exit, which is newer than `b`'s Starting entry,
    // is `a`'s.
    let last = run(vec![
        main_exited("a", "exited", "3"),
        starting("b", 2_000),
        starting("a", 1_000),
    ])
    .expect("run");

    assert_eq!(
        last,
        LastRun {
            started: Some(at(2_000)),
            invocation: Some("b".to_string()),
            ended: false,
            exit: None
        }
    );
}

#[skuld::test]
fn a_newest_run_with_no_terminal_entry_has_started_and_no_result() {
    let last = run(vec![starting("a", 1_000), main_exited("older", "exited", "3")]).expect("run");

    assert_eq!(
        last,
        LastRun {
            started: Some(at(1_000)),
            invocation: Some("a".to_string()),
            ended: false,
            exit: None
        }
    );
}

#[skuld::test]
fn no_entries_is_no_run() {
    let none = LastRun {
        started: None,
        invocation: None,
        ended: false,
        exit: None,
    };
    assert_eq!(run(Vec::new()).expect("run"), none);
    // A terminal entry with no Starting entry to belong to is no run either.
    assert_eq!(run(vec![main_exited("a", "exited", "3")]).expect("run"), none);
}

/// The walk is stopped at the answer, so a journal of years is not read for a unit that ran a
/// minute ago.
#[skuld::test]
fn the_walk_stops_at_the_starting_entry() {
    let fake = Fake::new(vec![
        main_exited("a", "exited", "3"),
        starting("a", 1_000),
        starting("old", 500),
        main_exited("old", "exited", "1"),
    ]);

    last_run(&fake, "x.service").expect("last_run");

    assert_eq!(fake.read(), 2, "it read past the newest Starting entry");
    assert_eq!(fake.asked(), [["UNIT=x.service"]]);
}

/// A failure of the read after the answer was found is never reached: the entries were dropped.
#[skuld::test]
fn a_journal_that_cannot_be_read_is_the_error_and_never_no_run() {
    let e = last_run(&Fake::unreadable(), "x.service").expect_err("unreadable");
    assert!(e.report().to_string().contains("no journal"), "{e}");

    let e = last_run(&Fake::new(vec![other("a")]).then_fails(), "x.service").expect_err("fails before the answer");
    assert!(e.report().to_string().contains("it failed"), "{e}");

    let found = last_run(&Fake::new(vec![starting("a", 1_000)]).then_fails(), "x.service");
    assert!(found.is_ok(), "the walk ended before the failure: {found:?}");
}

#[skuld::test]
fn a_terminal_entry_that_does_not_say_how_the_run_ended_is_the_error() {
    for (code, status) in [("exited", "x"), ("exited", ""), ("unknown", "3"), ("", "3")] {
        let e = run(vec![main_exited("a", code, status), starting("a", 1_000)]).expect_err(&format!("{code}/{status}"));
        assert!(matches!(e, Error::IncompleteAnswer { .. }), "{code}/{status}: {e:?}");
    }
    // An older run's unreadable entry is not the newest run's.
    let last = run(vec![
        starting("b", 2_000),
        main_exited("a", "exited", "x"),
        starting("a", 1_000),
    ]);
    assert!(last.is_ok(), "{last:?}");
}

#[skuld::test]
fn only_the_terminal_entries_end_a_run() {
    assert!(ending_of(&starting("a", 1)).is_none());
    assert!(ending_of(&other("a")).is_none());
    assert!(ending_of(&Entry::of(&[("MESSAGE", "no id")])).is_none());
    assert!(matches!(
        ending_of(&deactivated("a")),
        Some(Ending::Exit(Ok(Exit::Code(0))))
    ));
    assert!(matches!(
        ending_of(&failed_with("a", "resources")),
        Some(Ending::NoExit { result }) if result == "resources"
    ));
}

/// A "Control process exited" entry (`ExecStartPre=` and the others) is not the run's exit; the main
/// process's, with `COMMAND=ExecStart` or none (a manager that does not write it), is.
#[skuld::test]
fn a_control_processs_exit_is_not_the_runs_exit() {
    assert!(ending_of(&control_exited("a", "1")).is_none());
    let main = Entry::of(&[
        ("MESSAGE_ID", MAIN_PROCESS_EXITED),
        ("INVOCATION_ID", "a"),
        ("EXIT_CODE", "exited"),
        ("EXIT_STATUS", "3"),
        ("COMMAND", "ExecStart"),
    ]);
    assert!(matches!(ending_of(&main), Some(Ending::Exit(Ok(Exit::Code(3))))));
    assert!(matches!(
        ending_of(&main_exited("a", "exited", "3")),
        Some(Ending::Exit(Ok(Exit::Code(3))))
    ));
}

/// A run whose first terminal entry is "Failed with result", with no exit entry before it, has a start
/// and no result. Where an exit entry exists it is the older of the two, and the run's.
#[skuld::test]
fn a_run_that_failed_with_no_exit_has_a_start_and_no_result() {
    let never = LastRun {
        started: Some(at(1_000)),
        invocation: Some("a".to_string()),
        ended: true,
        exit: None,
    };
    for (what, entries, expected) in [
        (
            "no exit entry",
            vec![other("a"), failed_with("a", "resources"), starting("a", 1_000)],
            never.clone(),
        ),
        (
            "a control process's exit does not count",
            vec![
                other("a"),
                failed_with("a", "exit-code"),
                control_exited("a", "1"),
                starting("a", 1_000),
            ],
            never,
        ),
        (
            "the exit entry is older than Failed with result, and wins",
            vec![
                other("a"),
                failed_with("a", "exit-code"),
                main_exited("a", "exited", "217"),
                starting("a", 1_000),
            ],
            LastRun {
                started: Some(at(1_000)),
                invocation: Some("a".to_string()),
                ended: true,
                exit: Some(Exit::Code(217)),
            },
        ),
    ] {
        assert_eq!(run(entries).expect(what), expected, "{what}");
    }
}

// Entry ===============================================================================================================

#[skuld::test]
fn an_entry_is_read_from_a_line_of_json() {
    let entry = Entry::parse(
        br#"{"MESSAGE_ID":"7d49","MESSAGE":[72,105,255],"EMPTY":null,"TWICE":["first","second"],"__REALTIME_TIMESTAMP":"1794626807000123","PRIORITY":"6"}"#,
    )
    .expect("a line of journalctl's JSON");

    assert_eq!(entry.get("MESSAGE_ID"), Some("7d49"));
    assert_eq!(
        entry.bytes("MESSAGE"),
        Some(&[72, 105, 255][..]),
        "bytes decode to the bytes"
    );
    assert_eq!(entry.get("MESSAGE"), None, "and are no text where they are not UTF-8");
    assert_eq!(entry.get("EMPTY"), None);
    assert_eq!(entry.get("TWICE"), Some("first"));
    assert_eq!(entry.realtime().expect("a time"), at(1_794_626_807_000_123));
}

#[skuld::test]
fn a_line_that_is_not_an_entry_is_the_error() {
    for line in ["", "not json", "[1,2]", "\"x\"", "{\"A\":"] {
        assert!(Entry::parse(line.as_bytes()).is_err(), "{line:?}");
    }
    let no_time = Entry::of(&[("MESSAGE_ID", STARTING)]);
    assert!(no_time.realtime().is_err());
    let bad_time = Entry::of(&[("__REALTIME_TIMESTAMP", "soon")]);
    assert!(bad_time.realtime().is_err());
}

// Journalctl ==========================================================================================================

/// The journal as a shell script answers it: `script` is `journalctl`, and sees the query's
/// arguments as its own.
fn sh(script: &str) -> Journalctl {
    sh_over(script, &[])
}

/// [`sh`], for a journal whose files are in `directories`.
fn sh_over(script: &str, directories: &[&Path]) -> Journalctl {
    Journalctl::of(
        ["/bin/sh", "-c", script, "journalctl"].map(String::from).to_vec(),
        directories.iter().map(|directory| directory.to_path_buf()).collect(),
    )
}

fn entries_of(journal: &Journalctl) -> Result<Vec<Entry>> {
    all_of(journal.newest_first(&[Match::new("UNIT", "x.service")])?)
}

fn all_of(mut entries: Box<dyn Entries>) -> Result<Vec<Entry>> {
    let mut all = Vec::new();
    while let Some(entry) = entries.next()? {
        all.push(entry);
    }
    Ok(all)
}

#[skuld::test]
fn a_query_asks_for_all_of_every_field_as_json_newest_first() {
    let journal = sh(r#"printf '{"ARGS":"%s"}\n' "$*""#);

    let all = entries_of(&journal).expect("entries");

    assert_eq!(all.len(), 1);
    assert_eq!(
        all[0].get("ARGS"),
        Some("-a -o json --no-pager --system -r UNIT=x.service _PID=1")
    );
}

#[skuld::test]
fn every_line_is_an_entry_and_the_end_is_the_end() {
    let journal = sh(r#"printf '{"N":"1"}\n{"N":"2"}\n{"N":"3"}\n'"#);

    let all = entries_of(&journal).expect("entries");

    assert_eq!(
        all.iter().map(|entry| entry.get("N").unwrap()).collect::<Vec<_>>(),
        ["1", "2", "3"]
    );
}

#[skuld::test]
fn a_journal_with_no_entries_answers_none() {
    assert!(entries_of(&sh("exit 0")).expect("entries").is_empty());
}

/// What `journalctl` wrote on stderr is the reason, and its exit status is the verdict: nothing it
/// printed before is a complete answer.
#[skuld::test]
fn a_journalctl_that_fails_is_the_error_with_its_words() {
    let journal = sh(r#"printf '{"N":"1"}\n'; echo "Failed to open journal" >&2; exit 1"#);

    let e = entries_of(&journal).expect_err("journalctl failed");

    let msg = e.report().to_string();
    assert!(msg.contains("Failed to open journal"), "{msg}");
    assert!(
        msg.contains("journalctl -a -o json --no-pager --system -r UNIT=x.service _PID=1"),
        "{msg}"
    );
}

/// A line the child did not finish is no entry: the killed `journalctl` of a follow, a pipe cut short.
#[skuld::test]
fn a_partial_trailing_line_is_discarded() {
    let journal = sh(r##"printf '{"N":"1"}\n{"N":'"##);

    let all = entries_of(&journal).expect("entries");

    assert_eq!(all.len(), 1);
}

#[skuld::test]
fn a_journalctl_that_cannot_be_spawned_is_the_error() {
    let journal = Journalctl::of(vec!["/nonexistent/goetia-journalctl".to_string()], Vec::new());

    let e = journal
        .newest_first(&[Match::new("UNIT", "x.service")])
        .err()
        .expect("no such program");

    assert!(matches!(e, Error::Spawn { .. }), "{e:?}");
}

/// Dropping the entries ends the `journalctl` behind them, so a walk that found its answer leaves
/// nothing running: the child is gone when the drop returns.
#[skuld::test]
fn dropping_the_entries_ends_the_journalctl() {
    let journal = sh(r#"printf '{"PID":"%s"}\n' "$$"; exec sleep 100000"#);
    let mut entries = journal.newest_first(&[Match::new("UNIT", "x.service")]).expect("spawn");

    let first = entries.next().expect("an entry").expect("the first line");
    let pid = first.get("PID").expect("the child's pid").to_string();
    assert!(std::path::Path::new(&format!("/proc/{pid}")).exists(), "it is running");
    drop(entries);

    assert!(
        !std::path::Path::new(&format!("/proc/{pid}")).exists(),
        "the journalctl outlived its entries"
    );
}

// follow, read_after, sync ============================================================================================

/// The one entry a script that echoes its arguments writes.
fn args_of(entries: Vec<Entry>) -> String {
    assert_eq!(entries.len(), 1, "{entries:?}");
    entries[0].get("ARGS").expect("the echoed arguments").to_string()
}

/// The reservation of the one temp file a followed query draws.
fn one() -> Reservation {
    Reservation::make(0, 1).expect("a temp file")
}

fn read_after(journal: &Journalctl, scope: Scope, matches: &[Match], cursor: Option<&Cursor>) -> Result<Vec<Entry>> {
    all_of(journal.read_after(scope, matches, cursor, Budget::Unbounded.start(), &mut one())?)
}

const ECHO: &str = r#"printf '{"ARGS":"%s"}\n' "$*""#;

/// The first entry of `follower`, which ends it.
fn first_of(mut follower: Box<dyn Follower>) -> Vec<Entry> {
    vec![follower.next().expect("an entry").expect("the first line")]
}

#[skuld::test]
fn every_query_passes_dash_a() {
    let journal = sh(ECHO);
    let job = [Match::new("UNIT", "x.service"), Match::new("JOB_ID", "7")];
    let unit = [Match::new("UNIT", "x.service")];
    let cursor = Cursor::of("s=1;i=2");

    for (what, args) in [
        ("newest first", args_of(entries_of(&journal).expect("entries"))),
        (
            "follow a job",
            args_of(first_of(
                journal
                    .follow(
                        Scope::Manager,
                        &job,
                        None,
                        RotationCheck::AtStart,
                        Budget::Unbounded.start(),
                        &mut one(),
                    )
                    .expect("follow"),
            )),
        ),
        (
            "follow after a cursor",
            args_of(first_of(
                journal
                    .follow(
                        Scope::Manager,
                        &unit,
                        Some(&cursor),
                        RotationCheck::AtStart,
                        Budget::Unbounded.start(),
                        &mut one(),
                    )
                    .expect("follow"),
            )),
        ),
        (
            "read after a cursor",
            args_of(read_after(&journal, Scope::Manager, &unit, Some(&cursor)).expect("read_after")),
        ),
    ] {
        assert!(args.starts_with("-a -o json --no-pager --system "), "{what}: {args}");
    }
}

#[skuld::test]
fn a_follow_starts_from_the_beginning_or_after_its_cursor_and_job_numbers_are_bound_to_the_boot() {
    let journal = sh(ECHO);
    let cursor = Cursor::of("s=1;i=2");
    let unit = [Match::new("UNIT", "x.service")];

    let from_the_start = args_of(first_of(
        journal
            .follow(
                Scope::Manager,
                &unit,
                None,
                RotationCheck::AtStart,
                Budget::Unbounded.start(),
                &mut one(),
            )
            .expect("follow"),
    ));
    let after = args_of(first_of(
        journal
            .follow(
                Scope::Manager,
                &unit,
                Some(&cursor),
                RotationCheck::AtStart,
                Budget::Unbounded.start(),
                &mut one(),
            )
            .expect("follow"),
    ));
    let job = args_of(first_of(
        journal
            .follow(
                Scope::Manager,
                &[unit[0].clone(), Match::new("JOB_ID", "7")],
                None,
                RotationCheck::AtStart,
                Budget::Unbounded.start(),
                &mut one(),
            )
            .expect("follow"),
    ));

    assert_eq!(
        from_the_start,
        "-a -o json --no-pager --system -f -n all UNIT=x.service _PID=1"
    );
    assert_eq!(
        after,
        "-a -o json --no-pager --system -f -n all --after-cursor=s=1;i=2 UNIT=x.service _PID=1"
    );
    assert_eq!(
        job,
        "-a -o json --no-pager --system -f -n all -b UNIT=x.service JOB_ID=7 _PID=1"
    );
}

/// Which queries carry `--system` and the trusted `_PID=1` match: the manager's (newest first, and the
/// follows that find a run's Starting and exit entries) do, since only PID 1 writes what they read and
/// a unit's own lines can forge a manager entry's fields; a unit's own output (a follow and a read
/// after a cursor of the `Output` scope) does not, since a unit that runs as a regular uid writes it
/// to a user journal, and it is not PID 1's.
#[skuld::test]
fn only_the_managers_queries_read_the_system_journal_alone_and_from_pid_1() {
    let journal = sh(ECHO);
    let unit = [Match::new("UNIT", "x.service")];
    let cursor = Cursor::of("c");
    let has = |args: &str, wanted: &str| args.split(' ').any(|argument| argument == wanted);

    let newest = args_of(entries_of(&journal).expect("entries"));
    assert!(
        has(&newest, "--system") && has(&newest, "_PID=1"),
        "newest first: {newest}"
    );
    for (scope, manager) in [(Scope::Manager, true), (Scope::Output, false)] {
        let follow = args_of(first_of(
            journal
                .follow(
                    scope,
                    &unit,
                    Some(&cursor),
                    RotationCheck::AtStart,
                    Budget::Unbounded.start(),
                    &mut one(),
                )
                .expect("follow"),
        ));
        assert_eq!(has(&follow, "--system"), manager, "follow {scope:?}: {follow}");
        assert_eq!(has(&follow, "_PID=1"), manager, "follow {scope:?}: {follow}");
        let read = args_of(read_after(&journal, scope, &unit, Some(&cursor)).expect("read_after"));
        assert_eq!(has(&read, "--system"), manager, "read_after {scope:?}: {read}");
        assert_eq!(has(&read, "_PID=1"), manager, "read_after {scope:?}: {read}");
    }
}

/// With no cursor a read starts at the start of the journal, and of the boot for a query on a job
/// number, which restarts with each boot.
#[skuld::test]
fn a_read_after_no_cursor_starts_at_the_start_and_binds_a_job_to_the_boot() {
    let journal = sh(ECHO);
    let job = [Match::new("UNIT", "x.service"), Match::new("JOB_ID", "7")];

    let of_a_job = args_of(read_after(&journal, Scope::Manager, &job, None).expect("read_after"));
    let of_a_unit = args_of(read_after(&journal, Scope::Output, &job[..1], None).expect("read_after"));

    assert_eq!(
        of_a_job,
        "-a -o json --no-pager --system -b UNIT=x.service JOB_ID=7 _PID=1"
    );
    assert_eq!(of_a_unit, "-a -o json --no-pager UNIT=x.service");
}

/// Where the journal ends is the cursor of its newest entry, in every journal the reader may open; a
/// journal with no entry has none.
#[skuld::test]
fn the_tail_is_the_newest_entrys_cursor_and_an_empty_journal_has_none() {
    let asked = sh(r#"printf '{"__CURSOR":"%s"}\n' "$*""#)
        .tail(&[], Budget::Unbounded.start())
        .expect("tail");
    assert_eq!(
        asked.as_ref().map(Cursor::as_str),
        Some("-a -o json --no-pager -n 1"),
        "the newest entry, with nothing that limits it to the system journal"
    );

    assert_eq!(sh("exit 0").tail(&[], Budget::Unbounded.start()).expect("tail"), None);
    assert!(
        sh("echo unreadable >&2; exit 1")
            .tail(&[], Budget::Unbounded.start())
            .is_err()
    );
}

/// The end of what a unit wrote is its own newest entry, found by the match a read of the unit uses.
#[skuld::test]
fn the_tail_of_a_unit_is_its_own_newest_entry() {
    let asked = sh(r#"printf '{"__CURSOR":"%s"}\n' "$*""#)
        .tail(&[Match::of_unit("x.service")], Budget::Unbounded.start())
        .expect("tail");
    assert_eq!(
        asked.as_ref().map(Cursor::as_str),
        Some("-a -o json --no-pager -n 1 --unit=x.service")
    );
}

/// What a start asks of the journal, under `deadline`.
type Bounded = fn(&Journalctl, Deadline) -> Result<()>;

const BOUNDED: [(&str, Bounded); 4] = [
    ("follow", |journal, deadline| {
        let mut follower = journal.follow(Scope::Output, &[], None, RotationCheck::AtStart, deadline, &mut one())?;
        while follower.next()?.is_some() {}
        Ok(())
    }),
    ("sync", |journal, deadline| journal.sync(deadline)),
    ("tail", |journal, deadline| journal.tail(&[], deadline).map(drop)),
    ("read_after", |journal, deadline| {
        all_of(journal.read_after(Scope::Output, &[], None, deadline, &mut one())?).map(drop)
    }),
];

#[track_caller]
fn assert_ran_out(what: &str, ended: Result<()>) {
    let said = ended.expect_err(what).report().to_string();
    assert!(said.contains("the wait ran out"), "{what}: {said}");
}

/// A deadline that has passed asks nothing, so that what `journalctl` would answer by then does not decide.
#[skuld::test]
fn a_deadline_that_has_passed_ends_a_call_before_journalctl_is_asked() {
    for (what, call) in BOUNDED {
        assert_ran_out(what, call(&sh("exit 0"), Budget::Immediate.start()));
    }
}

/// A `journalctl` that does not answer, one that stops halfway, and one that closes its output and stays. Each ends by
/// itself in the end, so that a call with no bound fails here on its answer.
#[skuld::test]
fn a_journalctl_that_does_not_end_is_left_at_the_deadline() {
    for script in [
        "exec sleep 20",
        r#"printf '{"__CURSOR":"c"}\n{"__CUR'; exec sleep 20"#,
        "exec >&-; exec sleep 20",
    ] {
        for (what, call) in BOUNDED {
            // `tail` is done with its one entry, and does not wait for the end.
            if what == "tail" && script.starts_with("printf") {
                continue;
            }
            let deadline = Budget::Bounded(Duration::from_millis(50)).start();
            assert_ran_out(&format!("{what}, {script}"), call(&sh(script), deadline));
        }
    }
}

#[skuld::test]
fn a_read_after_a_cursor_asks_for_every_match() {
    let journal = sh(ECHO);
    let matches = [
        Match::new("_SYSTEMD_UNIT", "x.service"),
        Match::new("_TRANSPORT", "stdout"),
    ];

    let args = args_of(read_after(&journal, Scope::Output, &matches, Some(&Cursor::of("c"))).expect("read_after"));

    assert_eq!(
        args,
        "-a -o json --no-pager --after-cursor=c _SYSTEMD_UNIT=x.service _TRANSPORT=stdout"
    );
}

#[skuld::test]
fn a_read_after_discards_a_partial_trailing_line_and_fails_with_journalctls_words() {
    let journal = sh(r##"printf '{"N":"1"}\n{"N":'"##);
    let all = read_after(&journal, Scope::Manager, &[], Some(&Cursor::of("c"))).expect("read_after");
    assert_eq!(all.len(), 1);

    let journal = sh(r#"echo "Failed to seek" >&2; exit 1"#);
    let e = read_after(&journal, Scope::Manager, &[], Some(&Cursor::of("c"))).expect_err("it failed");
    assert!(e.report().to_string().contains("Failed to seek"), "{e}");
}

#[skuld::test]
fn entries_decode_a_message_given_as_a_byte_array() {
    let entry = Entry::parse(br#"{"MESSAGE":[104,105,7,27,255],"__CURSOR":"c"}"#).expect("an entry");

    assert_eq!(entry.bytes("MESSAGE"), Some(&[104, 105, 7, 27, 255][..]));
    assert_eq!(entry.cursor().expect("a cursor"), Cursor::of("c"));
}

/// 4088 bytes is where `journalctl -o json` without `-a` gives `null`.
#[skuld::test]
fn a_message_of_4088_bytes_arrives_whole() {
    let journal = sh(r#"printf '{"MESSAGE":"'; head -c 4088 /dev/zero | tr '\0' x; printf '"}\n'"#);

    let all = read_after(&journal, Scope::Manager, &[], Some(&Cursor::of("c"))).expect("read_after");

    assert_eq!(all[0].bytes("MESSAGE").map(<[u8]>::len), Some(4088));
}

#[skuld::test]
fn sync_runs_journalctl_dash_dash_sync() {
    // The script's own words say what it was asked.
    let e = sh(r#"echo "asked: $*" >&2; exit 3"#)
        .sync(Budget::Unbounded.start())
        .expect_err("it failed");
    let said = e.report().to_string();
    assert!(said.contains("asked: --sync"), "{said}");

    sh("exit 0")
        .sync(Budget::Unbounded.start())
        .expect("a sync that succeeded");
}

#[skuld::test]
fn a_journalctl_that_cannot_be_spawned_cannot_sync() {
    let journal = Journalctl::of(vec!["/nonexistent/goetia-journalctl".to_string()], Vec::new());

    assert!(matches!(
        journal.sync(Budget::Unbounded.start()).expect_err("no such program"),
        Error::Spawn { .. }
    ));
}

/// The environment every `systemctl` of goetia's gets: `SYSTEMD_COLORS=0` is one of its settings.
#[skuld::test]
fn journalctl_runs_with_the_environment_of_every_systemctl() {
    let journal = sh(r#"printf '{"COLORS":"%s"}\n' "$SYSTEMD_COLORS""#);

    let all = entries_of(&journal).expect("entries");

    assert_eq!(all[0].get("COLORS"), Some("0"));
}

/// A stopped follower gives what it had read and then ends without an error, though its child was
/// killed; the child is gone when the follower is dropped.
#[skuld::test]
fn a_stopped_follower_ends_with_no_error_and_leaves_no_child() {
    let journal = sh(r#"printf '{"PID":"%s"}\n' "$$"; exec sleep 100000"#);
    let mut follower = journal
        .follow(
            Scope::Manager,
            &[Match::new("UNIT", "x.service")],
            None,
            RotationCheck::AtStart,
            Budget::Unbounded.start(),
            &mut one(),
        )
        .expect("spawn");
    let pid = follower
        .next()
        .expect("an entry")
        .expect("the first line")
        .get("PID")
        .expect("the child's pid")
        .to_string();
    let stop = follower.stop();

    stop();

    assert!(follower.next().expect("the end is no error").is_none());
    drop(follower);
    drop(stop);
    assert!(
        !std::path::Path::new(&format!("/proc/{pid}")).exists(),
        "the journalctl outlived its follower"
    );
}

/// A follow does not end: a `journalctl` that exited by itself has lost the journal.
#[skuld::test]
fn a_follower_that_ends_on_its_own_is_the_error() {
    for (ends, said) in [
        ("exit 0", "ended on its own"),
        ("echo 'Bad message' >&2; exit 1", "Bad message"),
    ] {
        for check in [RotationCheck::AtStart, RotationCheck::Throughout] {
            let journal = sh(&format!(r#"printf '{{"__CURSOR":"only"}}\n'; {ends}"#));
            let mut follower = journal
                .follow(
                    Scope::Manager,
                    &[Match::new("UNIT", "x.service")],
                    None,
                    check,
                    Budget::Unbounded.start(),
                    &mut one(),
                )
                .expect("spawn");

            assert_eq!(next_cursor(follower.as_mut()).as_deref(), Some("only"));
            let Err(e) = follower.next() else {
                panic!("{ends}, {check:?}: no error");
            };

            let report = e.report().to_string();
            assert!(report.contains(said), "{ends}, {check:?}: {report}");
        }
    }
}

// A rotation during a read ============================================================================================

/// One of the reads, as the cursors of what it gave.
type Read = fn(&Journalctl) -> Result<Vec<String>>;

fn cursors(entries: Vec<Entry>) -> Result<Vec<String>> {
    entries
        .iter()
        .map(|entry| Ok(entry.cursor()?.as_str().to_string()))
        .collect()
}

/// Every read: `status`'s walk, the read after a run's follower, where the journal ends, and the first
/// entry of a follower under each [`RotationCheck`].
const READS: [(&str, Read); 5] = [
    ("newest_first", |journal| cursors(entries_of(journal)?)),
    ("read_after", |journal| {
        cursors(read_after(journal, Scope::Output, &[], None)?)
    }),
    ("tail", |journal| {
        Ok(journal
            .tail(&[], Budget::Unbounded.start())?
            .map(|cursor| cursor.as_str().to_string())
            .into_iter()
            .collect())
    }),
    ("follow", |journal| {
        cursors(first_of(journal.follow(
            Scope::Output,
            &[],
            None,
            RotationCheck::AtStart,
            Budget::Unbounded.start(),
            &mut one(),
        )?))
    }),
    ("follow throughout", |journal| {
        cursors(first_of(journal.follow(
            Scope::Output,
            &[],
            None,
            RotationCheck::Throughout,
            Budget::Unbounded.start(),
            &mut one(),
        )?))
    }),
];

/// A script whose first call runs `first` and every later one `later`, in the directory `dir`, which
/// is to hold no file named `asked`.
fn first_then(dir: &Path, first: &str, later: &str) -> String {
    format!(
        "cd '{}' || exit 9\nif [ -e asked ]; then\n{later}\nelse\n: > asked\n{first}\nfi",
        dir.display()
    )
}

const SECOND: &str = r#"printf '{"__CURSOR":"second"}\n'"#;

/// A read during which the names changed is not the answer, however it ended.
#[skuld::test]
fn a_read_during_which_a_journal_file_appears_is_asked_again() {
    let answered = r#": > journal/system@1.journal; printf '{"__CURSOR":"first"}\n'"#;
    let empty = ": > journal/system@1.journal";
    let failed = r#": > journal/system@1.journal; echo "Bad message" >&2; exit 1"#;

    for (first_ends, first) in [("answered", answered), ("empty", empty), ("failed", failed)] {
        for (what, read) in READS {
            let dir = tempfile::tempdir().expect("a temporary directory");
            let journal_dir = dir.path().join("journal");
            std::fs::create_dir(&journal_dir).expect("the journal's directory");
            let journal = sh_over(&first_then(dir.path(), first, SECOND), &[&journal_dir]);

            let read = read(&journal).unwrap_or_else(|e| panic!("{what}, first {first_ends}: {e}"));

            assert_eq!(read, ["second"], "{what}, first {first_ends}");
        }
    }
}

/// A rename that journald has not yet followed with a new file leaves as many names as there were.
#[skuld::test]
fn a_read_during_which_a_journal_file_is_renamed_is_asked_again() {
    for (what, read) in READS {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let journal_dir = dir.path().join("journal");
        std::fs::create_dir(&journal_dir).expect("the journal's directory");
        std::fs::write(journal_dir.join("system.journal"), "").expect("a journal file");
        let first = r#"mv journal/system.journal journal/system@1.journal; printf '{"__CURSOR":"first"}\n'"#;
        let journal = sh_over(&first_then(dir.path(), first, SECOND), &[&journal_dir]);

        let read = read(&journal).unwrap_or_else(|e| panic!("{what}: {e}"));

        assert_eq!(read, ["second"], "{what}");
    }
}

/// journald rewrites an archived file into another of the same name.
#[skuld::test]
fn a_read_during_which_a_journal_file_is_replaced_under_its_name_is_asked_again() {
    for (what, read) in READS {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let journal_dir = dir.path().join("journal");
        std::fs::create_dir(&journal_dir).expect("the journal's directory");
        std::fs::write(journal_dir.join("system@1.journal"), "").expect("a journal file");
        let first = r#": > replacement; mv replacement journal/system@1.journal; printf '{"__CURSOR":"first"}\n'"#;
        let journal = sh_over(&first_then(dir.path(), first, SECOND), &[&journal_dir]);

        let read = read(&journal).unwrap_or_else(|e| panic!("{what}: {e}"));

        assert_eq!(read, ["second"], "{what}");
    }
}

#[skuld::test]
fn a_read_is_asked_again_until_the_names_hold_still() {
    for (what, read) in READS {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let journal_dir = dir.path().join("journal");
        std::fs::create_dir(&journal_dir).expect("the journal's directory");
        let script = counted(
            dir.path(),
            r#"n=$(wc -l < calls)
[ "$n" -ge 4 ] || : > "journal/system@$n.journal"
printf '{"__CURSOR":"%s"}\n' "$n""#,
        );
        let journal = sh_over(&script, &[&journal_dir]);

        let read = read(&journal).unwrap_or_else(|e| panic!("{what}: {e}"));

        assert_eq!(read, ["4"], "{what}");
        assert_eq!(calls(dir.path()), 4, "{what}");
    }
}

/// Where journald keeps its files: every `*.journal` and `*.journal~` in each directory and one below.
#[skuld::test]
fn a_new_name_anywhere_journald_keeps_its_files_is_seen() {
    for (new, repeated) in [
        ("volatile/system@1.journal", true),
        ("persistent/machine/system@1.journal", true),
        ("persistent/machine/user-1000@1.journal~", true),
        ("persistent/another.namespace/system.journal", true),
        ("persistent/machine/system.journal.tmp", false),
    ] {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let (volatile, persistent) = (dir.path().join("volatile"), dir.path().join("persistent"));
        std::fs::create_dir(&volatile).expect("a directory");
        std::fs::create_dir_all(persistent.join("machine")).expect("a directory");
        let first = format!(r#"mkdir -p "$(dirname {new})"; : > {new}; printf '{{"__CURSOR":"first"}}\n'"#);
        let journal = sh_over(&first_then(dir.path(), &first, SECOND), &[&volatile, &persistent]);

        let tail = journal.tail(&[], Budget::Unbounded.start()).expect(new);

        let expected = if repeated { "second" } else { "first" };
        assert_eq!(tail.as_ref().map(Cursor::as_str), Some(expected), "{new}");
    }
}

/// journald writes to its files all the time. A directory that is not there holds no file.
#[skuld::test]
fn a_read_over_journal_files_that_only_grow_is_asked_once() {
    for (what, read) in READS {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let persistent = dir.path().join("persistent");
        std::fs::create_dir_all(persistent.join("machine")).expect("a directory");
        std::fs::write(persistent.join("machine/system.journal"), "").expect("a journal file");
        let script = counted(
            dir.path(),
            r#"echo grown >> persistent/machine/system.journal
printf '{"__CURSOR":"only"}\n'"#,
        );
        let journal = sh_over(&script, &[&dir.path().join("absent"), &persistent]);

        let read = read(&journal).unwrap_or_else(|e| panic!("{what}: {e}"));

        assert_eq!(read, ["only"], "{what}");
        assert_eq!(calls(dir.path()), 1, "{what}");
    }
}

/// The repeat writes its diagnostics to the same file, emptied: an error says what its own
/// `journalctl` said.
#[skuld::test]
fn a_repeated_reads_error_has_none_of_the_dropped_reads_words() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let first = r#"echo "the dropped read said this, and at greater length" >&2
: > system@1.journal; printf '{"__CURSOR":"first"}\n'"#;
    let later = r#"echo "the kept read said this" >&2; exit 1"#;
    let journal = sh_over(&first_then(dir.path(), first, later), &[dir.path()]);

    let e = read_after(&journal, Scope::Output, &[], None).expect_err("the second read failed");

    assert!(
        matches!(&e, Error::Command { stderr, .. } if stderr == "the kept read said this"),
        "{e:?}"
    );
}

/// A script that runs `answer` in the directory `dir` and adds a line to `calls` there each time.
fn counted(dir: &Path, answer: &str) -> String {
    format!("cd '{}' || exit 9\necho call >> calls\n{answer}", dir.display())
}

/// How many times the script of [`counted`] was run.
fn calls(dir: &Path) -> usize {
    let calls = std::fs::read_to_string(dir.join("calls")).expect("the calls");
    calls.lines().count()
}

/// A path that goetia cannot list fails no read; listings that fail alike ask once.
#[skuld::test]
fn a_journal_directory_that_cannot_be_listed_does_not_fail_a_read() {
    for (what, read) in READS {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let not_a_directory = dir.path().join("journal");
        std::fs::write(&not_a_directory, "").expect("a file");
        let journal = sh_over(&counted(dir.path(), SECOND), &[&not_a_directory]);

        let read = read(&journal).unwrap_or_else(|e| panic!("{what}: {e}"));

        assert_eq!(read, ["second"], "{what}");
        assert_eq!(calls(dir.path()), 1, "{what}");
    }
}

/// What could not be listed is compared too: here no listing finds a journal file, and only that tells
/// them apart.
#[skuld::test]
fn a_read_during_which_a_path_becomes_listable_is_asked_again() {
    for (what, read) in READS {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let not_yet_a_directory = dir.path().join("journal");
        std::fs::write(&not_yet_a_directory, "").expect("a file");
        let first = r#"rm journal; mkdir journal; printf '{"__CURSOR":"first"}\n'"#;
        let journal = sh_over(&first_then(dir.path(), first, SECOND), &[&not_yet_a_directory]);

        let read = read(&journal).unwrap_or_else(|e| panic!("{what}: {e}"));

        assert_eq!(read, ["second"], "{what}");
    }
}

#[skuld::test]
fn only_running_out_of_files_or_memory_fails_a_listing() {
    for (errno, fails) in [
        (libc::EMFILE, true),
        (libc::ENFILE, true),
        (libc::ENOMEM, true),
        (libc::ELOOP, false),
        (libc::EIO, false),
    ] {
        let kind = unlisted_kind(std::io::Error::from_raw_os_error(errno));

        match kind {
            Err(e) => assert!(fails && e.raw_os_error() == Some(errno), "errno {errno}: {e}"),
            Ok(kind) => assert!(
                !fails && kind == std::io::Error::from_raw_os_error(errno).kind(),
                "errno {errno}: {kind:?}"
            ),
        }
    }
}

/// The next entry's cursor, `None` at the end.
fn next_cursor(follower: &mut dyn Follower) -> Option<String> {
    let entry = follower.next().expect("no error")?;
    Some(entry.cursor().expect("a cursor").as_str().to_string())
}

/// What a stopped follower had read is given only where the names held still, and it is not asked again.
#[skuld::test]
fn a_follower_stopped_before_its_first_entry_is_read_gives_only_what_the_names_vouch_for() {
    let new_name = ": > journal/system@1.journal";
    let first = r#"printf '{"__CURSOR":"first"}\n'"#;
    for (what, script, given) in [
        ("no output, a new name", new_name.to_string(), None),
        ("output, a new name", format!("{new_name}; {first}"), None),
        ("output, the same names", first.to_string(), Some("first".to_string())),
    ] {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let journal_dir = dir.path().join("journal");
        std::fs::create_dir(&journal_dir).expect("the journal's directory");
        let ready = dir.path().join("ready");
        mkfifo(&ready);
        let script = counted(dir.path(), &format!("{script}\necho > ready\nexec sleep 100000"));
        let journal = sh_over(&script, &[&journal_dir]);
        let mut follower = journal
            .follow(
                Scope::Output,
                &[],
                None,
                RotationCheck::AtStart,
                Budget::Unbounded.start(),
                &mut one(),
            )
            .expect("the follower");
        std::fs::read(&ready).expect("the script's word that it is done");

        follower.stop()();

        let mut read = Vec::new();
        while let Some(cursor) = next_cursor(follower.as_mut()) {
            read.push(cursor);
        }
        assert_eq!(read, given.into_iter().collect::<Vec<_>>(), "{what}");
        assert_eq!(calls(dir.path()), 1, "{what}");
    }
}

/// A FIFO named `gate` in `dir` that a script can wait on, open at both ends so that neither side's open
/// blocks.
fn gate(dir: &Path) -> std::fs::File {
    let path = dir.join("gate");
    mkfifo(&path);
    std::fs::File::options()
        .read(true)
        .write(true)
        .open(path)
        .expect("the gate")
}

/// A [`Stop`] made before the follower was asked again ends the `journalctl` that runs now: one still
/// alive would go on through the gate.
#[skuld::test]
fn a_follower_stopped_after_it_was_asked_again_ends() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let journal_dir = dir.path().join("journal");
    std::fs::create_dir(&journal_dir).expect("the journal's directory");
    let mut gate = gate(dir.path());
    let first = r#": > journal/system@1.journal; printf '{"__CURSOR":"first"}\n'; exec sleep 100000"#;
    let later = r#"printf '{"__CURSOR":"second"}\n'; read -r line < gate; printf '{"__CURSOR":"third"}\n'"#;
    let journal = sh_over(&first_then(dir.path(), first, later), &[&journal_dir]);
    let mut follower = journal
        .follow(
            Scope::Output,
            &[],
            None,
            RotationCheck::AtStart,
            Budget::Unbounded.start(),
            &mut one(),
        )
        .expect("the follower");
    let stop = follower.stop();
    assert_eq!(next_cursor(follower.as_mut()).as_deref(), Some("second"));

    stop();
    writeln!(gate).expect("open the gate");

    assert_eq!(next_cursor(follower.as_mut()), None);
}

/// Checked at its start only, a follower is not asked again for a name that appears after its first entry.
#[skuld::test]
fn a_name_that_appears_after_a_followers_first_entry_does_not_ask_again() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let journal_dir = dir.path().join("journal");
    std::fs::create_dir(&journal_dir).expect("the journal's directory");
    let mut gate = gate(dir.path());
    let script = counted(
        dir.path(),
        r#"printf '{"__CURSOR":"first"}\n'
read -r line < gate
: > journal/system@1.journal
printf '{"__CURSOR":"second"}\n'
exec sleep 100000"#,
    );
    let journal = sh_over(&script, &[&journal_dir]);
    let mut follower = journal
        .follow(
            Scope::Output,
            &[],
            None,
            RotationCheck::AtStart,
            Budget::Unbounded.start(),
            &mut one(),
        )
        .expect("the follower");
    assert_eq!(next_cursor(follower.as_mut()).as_deref(), Some("first"));

    writeln!(gate).expect("open the gate");

    assert_eq!(next_cursor(follower.as_mut()).as_deref(), Some("second"));
    assert_eq!(calls(dir.path()), 1);
}

/// A follower over `script`, which may wait on the gate, checked throughout. Its journal's one file is
/// `journal/system.journal`, and it follows from the cursor `origin`.
fn followed_throughout(dir: &Path, script: &str) -> (Box<dyn Follower>, std::fs::File) {
    let journal_dir = dir.join("journal");
    std::fs::create_dir(&journal_dir).expect("the journal's directory");
    std::fs::write(journal_dir.join("system.journal"), "").expect("a journal file");
    let gate = gate(dir);
    let follower = sh_over(script, &[&journal_dir])
        .follow(
            Scope::Output,
            &[],
            Some(&Cursor::of("origin")),
            RotationCheck::Throughout,
            Budget::Unbounded.start(),
            &mut one(),
        )
        .expect("the follower");
    (follower, gate)
}

/// What a rotation does to the journal's files.
const ROTATIONS: [(&str, &str); 2] = [
    (
        "a file is replaced under its name",
        ": > replacement; mv replacement journal/system.journal",
    ),
    ("a new name", ": > journal/system@1.journal"),
];

/// An answer that says after which cursor it was asked.
const ASKED_AGAIN: &str = r#"printf '{"__CURSOR":"again","ARGS":"%s"}\n' "$*"; exec sleep 100000"#;

/// An entry read after a rotation may have others missing before it: it is dropped, and the journal is
/// asked for what comes after the last entry given.
#[skuld::test]
fn an_entry_that_follows_a_rotation_is_asked_for_again_after_the_last_one_given() {
    for (what, rotation) in ROTATIONS {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let first = format!(
            r#"printf '{{"__CURSOR":"first"}}\n{{"__CURSOR":"second"}}\n'
read -r line < gate
{rotation}
printf '{{"__CURSOR":"newer"}}\n'
exec sleep 100000"#
        );
        let (mut follower, mut gate) = followed_throughout(dir.path(), &first_then(dir.path(), &first, ASKED_AGAIN));
        assert_eq!(next_cursor(follower.as_mut()).as_deref(), Some("first"), "{what}");
        assert_eq!(next_cursor(follower.as_mut()).as_deref(), Some("second"), "{what}");

        writeln!(gate).expect("open the gate");

        let next = follower.next().expect("no error").expect("an entry");
        assert_eq!(next.get("__CURSOR"), Some("again"), "{what}");
        assert_eq!(
            next.get("ARGS"),
            Some("-a -o json --no-pager -f -n all --after-cursor=second"),
            "{what}"
        );
    }
}

/// With no entry given yet, the journal is asked again for what it was asked first.
#[skuld::test]
fn a_rotation_before_the_first_entry_is_given_has_the_same_query_asked_again() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let first = r#": > journal/system@1.journal; printf '{"__CURSOR":"first"}\n'; exec sleep 100000"#;
    let (mut follower, _gate) = followed_throughout(dir.path(), &first_then(dir.path(), first, ASKED_AGAIN));

    let next = follower.next().expect("no error").expect("an entry");

    assert_eq!(
        next.get("ARGS"),
        Some("-a -o json --no-pager -f -n all --after-cursor=origin")
    );
}

#[skuld::test]
fn a_follower_checked_throughout_over_files_that_only_grow_is_asked_once() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = counted(
        dir.path(),
        r#"printf '{"__CURSOR":"first"}\n'
read -r line < gate
echo grown >> journal/system.journal
printf '{"__CURSOR":"second"}\n'
exec sleep 100000"#,
    );
    let (mut follower, mut gate) = followed_throughout(dir.path(), &script);
    assert_eq!(next_cursor(follower.as_mut()).as_deref(), Some("first"));

    writeln!(gate).expect("open the gate");

    assert_eq!(next_cursor(follower.as_mut()).as_deref(), Some("second"));
    assert_eq!(calls(dir.path()), 1);
}

/// A line whose beginning was read before the rotation is judged by its end.
#[skuld::test]
fn a_line_that_a_rotation_cuts_in_two_is_not_given() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let first = r#"printf '{"__CURSOR":"first"}\n{"__CUR'
read -r line < gate
: > journal/system@1.journal
printf 'SOR":"spanning"}\n'
exec sleep 100000"#;
    let (mut follower, mut gate) = followed_throughout(dir.path(), &first_then(dir.path(), first, ASKED_AGAIN));
    assert_eq!(next_cursor(follower.as_mut()).as_deref(), Some("first"));

    writeln!(gate).expect("open the gate");

    assert_eq!(next_cursor(follower.as_mut()).as_deref(), Some("again"));
}

/// A line that takes more than one read is given whole where the files are the same: one whose beginning
/// came with the line before it, and one longer than a read can be.
#[skuld::test]
fn a_line_that_takes_several_reads_is_given_whole() {
    let long = 3 * 64 * 1024;
    for (what, beginning, end, length) in [
        (
            "cut in two",
            r#"{"__CURSOR":"second","MESSAGE":"be"#,
            r#"printf 'fore"}\n'"#.to_string(),
            "before".len(),
        ),
        (
            "longer than a read",
            "",
            format!(
                r#"printf '{{"__CURSOR":"second","MESSAGE":"'; head -c {long} /dev/zero | tr '\0' x; printf '"}}\n'"#
            ),
            long,
        ),
    ] {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let script = counted(
            dir.path(),
            &format!(
                r#"printf '{{"__CURSOR":"first"}}\n{beginning}'
read -r line < gate
{end}
exec sleep 100000"#
            ),
        );
        let (mut follower, mut gate) = followed_throughout(dir.path(), &script);
        assert_eq!(next_cursor(follower.as_mut()).as_deref(), Some("first"), "{what}");

        writeln!(gate).expect("open the gate");

        let entry = follower.next().expect("no error").expect("an entry");
        assert_eq!(entry.get("__CURSOR"), Some("second"), "{what}");
        assert_eq!(entry.bytes("MESSAGE").map(<[u8]>::len), Some(length), "{what}");
        assert_eq!(calls(dir.path()), 1, "{what}");
    }
}

/// The entry is left to the read its caller makes after the last one given.
#[skuld::test]
fn a_follower_stopped_with_an_entry_waiting_behind_a_rotation_does_not_give_it() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let ready = dir.path().join("ready");
    mkfifo(&ready);
    let script = counted(
        dir.path(),
        r#"printf '{"__CURSOR":"first"}\n'
read -r line < gate
: > journal/system@1.journal
printf '{"__CURSOR":"waiting"}\n'
echo > ready
exec sleep 100000"#,
    );
    let (mut follower, mut gate) = followed_throughout(dir.path(), &script);
    assert_eq!(next_cursor(follower.as_mut()).as_deref(), Some("first"));
    writeln!(gate).expect("open the gate");
    std::fs::read(&ready).expect("the script's word that it is done");

    follower.stop()();

    assert_eq!(next_cursor(follower.as_mut()), None);
    assert_eq!(calls(dir.path()), 1);
}

/// Without a cursor there would be no place to ask again from.
#[skuld::test]
fn an_entry_with_no_cursor_is_an_error_where_the_check_goes_on() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let (mut follower, _gate) = followed_throughout(dir.path(), r#"printf '{"N":"1"}\n'; exec sleep 100000"#);

    let e = follower.next().expect_err("no cursor");

    assert!(
        matches!(&e, Error::IncompleteAnswer { missing, .. } if missing == &["a cursor"]),
        "{e:?}"
    );
}
