//! A calendar timer against launchd's own run of its job. launchd reports no next fire, so goetia computes
//! `next_run`, and the job must run in the minute it names. `next_run`'s search across days, weekdays and
//! DST is tested in `src/backend/launchd/next_tests.rs` against launchd's measured behaviour; this test
//! pins agreement with real launchd for the first fire.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use goetia::backend::launchd::manager::Launchd;
use goetia::manager::ServiceManager as _;
use goetia::testing::{system_zone, task};
use jiff::Timestamp;

use crate::launchd::{Guard, holds_a_run, print_field, print_job};
use crate::support::tasks::{id_of, sh, task_status};
use crate::support::{self, Group, launchd_group, wait};
use crate::tasks::runs_of;

const MINUTE: Duration = Duration::from_secs(60);

/// When the job's run began, by the second its command wrote to `ran`; `None` while `ran` holds no whole
/// line.
fn started(ran: &Path) -> Option<SystemTime> {
    let text = match std::fs::read_to_string(ran) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => panic!("read {}: {e}", ran.display()),
    };
    // The line is whole once its newline is written: a read can land mid-write.
    let (line, _) = text.split_once('\n')?;
    let second = line
        .parse()
        .unwrap_or_else(|e| panic!("the job wrote {line:?}, not a second: {e}"));
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(second))
}

fn at(time: SystemTime) -> Timestamp {
    Timestamp::try_from(time).expect("a time jiff holds")
}

/// How far `time` lies from `first`, such as "12.3s before".
fn relative(time: Timestamp, first: Timestamp) -> String {
    let gap = first.duration_since(time);
    let side = if gap.is_negative() { "after" } else { "before" };
    format!("{:.1?} {side}", gap.unsigned_abs())
}

/// `next_run` of a timer with 180 entries (four minutes, nine hours, five weekdays) is when launchd runs
/// the job: its run begins in the minute `next_run` names.
#[skuld::test]
fn next_run_is_when_launchd_runs_the_job(#[fixture(launchd_group)] _group: &Group) {
    let id = support::random_test_id();
    let task_id = id_of(&id);
    let timer = format!("{id}@timer");
    let mgr = Launchd::new();
    let zone = system_zone().expect("the system time zone");

    // The earliest entry is the start of a minute 120 to 180 s ahead: a margin for launchd to arm the
    // timer. An arm that comes later misses it, the job runs at a later entry, and the test fails.
    let planned = Instant::now();
    let now = Timestamp::now();
    let first = Timestamp::from_second((now.as_second() + 120) / 60 * 60 + 60).expect("a time");
    let lead = Duration::try_from(first.duration_since(now)).expect("a fire ahead");
    let local = first.to_zoned(zone.clone());
    let list =
        |base: i32, step: i32, n: i32, modulo: i32| (0..n).map(|k| (base + step * k) % modulo).collect::<Vec<_>>();
    let minutes = list(i32::from(local.minute()), 15, 4, 60);
    let hours = list(i32::from(local.hour()), 1, 9, 24);
    let weekdays = list(i32::from(local.weekday().to_sunday_zero_offset()), 1, 5, 7);
    let join = |values: &[i32]| values.iter().map(ToString::to_string).collect::<Vec<_>>().join(",");
    let schedule = format!("{} {} * * {}", join(&minutes), join(&hours), join(&weekdays));
    let is_entry = |time: Timestamp| {
        let local = time.to_zoned(zone.clone());
        local.second() == 0
            && local.subsec_nanosecond() == 0
            && minutes.contains(&i32::from(local.minute()))
            && hours.contains(&i32::from(local.hour()))
            && weekdays.contains(&i32::from(local.weekday().to_sunday_zero_offset()))
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let ran = dir.path().join("ran");
    let mut command = sh(r#"date +%s >> "$1""#);
    command.extend(["sh".to_string(), ran.to_str().expect("a UTF-8 temp path").to_string()]);
    let _guard = Guard::install(&mgr, &task(&id, command, Some(&schedule)));
    mgr.enable(&task_id).expect("enable");
    let enabled = Timestamp::now();
    let status = task_status(&mgr, &task_id);
    let next_run = status
        .next_run
        .unwrap_or_else(|| panic!("an armed timer has a next run: {status:?}"));

    // `next_run` is `first` unless setup reached `first`; then it is a later entry, 15 minutes or more on,
    // and waiting for it outlasts the test's kill. Any other `next_run` is a defect.
    if at(next_run) != first {
        let setup = planned.elapsed();
        if at(next_run) > first && is_entry(at(next_run)) && setup >= lead {
            panic!(
                "{timer}: setup (install, enable, status) took {setup:.1?}, past the {lead:.1?} lead to the first fire {first} of `{schedule}`, so next_run {} is a later entry. The lead is too short for this machine; not a launchd or goetia defect",
                at(next_run),
            );
        }
        panic!(
            "{timer}: next_run {} is not the first fire {first} of `{schedule}`, {setup:.1?} into a {lead:.1?} lead",
            at(next_run),
        );
    }
    let listed = print_job(&timer).stdout.matches("descriptor = ").count();
    assert_eq!(
        listed, 180,
        "{timer}: `launchctl print` lists the entries of `{schedule}`"
    );

    // The run is launchd's, not ours, so the wait has a failure bound: the end of the minute `next_run`
    // names. Past it, the wait goes on only while `print` shows the job holding a run, which writes its
    // line; any other state, or none, ends it.
    let end = next_run + MINUTE;
    let waiting = Instant::now();
    let mut began = None;
    let mut state = None;
    wait::until_paced(Duration::from_millis(100), || {
        // `print` is read before the file: a run it shows ended had written its line by then.
        let in_run = (SystemTime::now() >= end).then(|| {
            let printed = print_job(&id).stdout;
            state = Some(print_field(&printed, "state = ").map(str::to_string));
            holds_a_run(&printed)
        });
        began = started(&ran);
        began.is_some() || in_run == Some(false)
    });
    let Some(began) = began else {
        panic!(
            "{timer}: the job did not run in the minute of next_run {} (first fire {first} of `{schedule}`; enable returned {} it; waited {:.1?}); `launchctl print`: job state {:?}, runs: timer {}, job {}",
            at(next_run),
            relative(enabled, first),
            waiting.elapsed(),
            state.flatten(),
            runs_of(&timer),
            runs_of(&id),
        );
    };
    assert!(
        (next_run..end).contains(&began),
        "{timer}: the job's run began at {}, not in the minute of next_run {} (first fire {first} of `{schedule}`; enable returned {} it)",
        at(began),
        at(next_run),
        relative(enabled, first),
    );
}
