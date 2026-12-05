//! A calendar timer against launchd's own run of its job. launchd reports no next fire, so goetia computes
//! `next_run`, and the job must run in the minute it names. `next_run`'s search across days, weekdays and
//! DST is tested in `src/backend/launchd/next_tests.rs` against launchd's measured behaviour; this test
//! pins agreement with real launchd for the first fire.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use goetia::backend::launchd::manager::Launchd;
use goetia::manager::ServiceManager as _;
use goetia::testing::{system_zone, task};
use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::launchd::{Guard, holds_a_run, print_field, print_job};
use crate::support::tasks::{id_of, sh, task_status};
use crate::support::{self, Group, launchd_group, wait};
use crate::tasks::runs_of;

const MINUTE: Duration = Duration::from_secs(60);
/// The least lead from planning to the first fire: a margin for launchd to arm the timer.
const LEAD_FLOOR: Duration = Duration::from_secs(120);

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

/// A timer installed and enabled for one attempt, with what the test checks it against. Dropping it
/// uninstalls the timer, then removes `dir`.
struct Armed {
    _guard: Guard,
    _dir: tempfile::TempDir,
    id: String,
    timer: String,
    schedule: String,
    first: Timestamp,
    enabled: Timestamp,
    next_run: SystemTime,
    ran: PathBuf,
}

/// How one call of [`arm`] went.
enum ArmOutcome {
    Armed(Armed),
    /// Setup reached the first fire and `next_run` named a later entry. The attempt is uninstalled; the
    /// next one plans with this lead.
    Replan(Duration),
}

/// Plans a timer whose earliest entry is `first`, the first whole minute more than `min_lead` ahead,
/// installs and enables it, and reads its `next_run`. Panics if status returned before `first` with a
/// `next_run` other than `first`.
fn arm(mgr: &Launchd, zone: &TimeZone, min_lead: Duration) -> ArmOutcome {
    let id = support::random_test_id();
    let task_id = id_of(&id);
    let timer = format!("{id}@timer");

    let now = Timestamp::now();
    let ahead = now.checked_add(min_lead).expect("a time");
    let first = Timestamp::from_second(ahead.as_second() / 60 * 60 + 60).expect("a time");
    let lead = Duration::try_from(first.duration_since(now)).expect("a fire ahead");
    let local = first.to_zoned(zone.clone());
    let list = |base: i8, step: i8, n: i8, modulo: i8| {
        (0..n)
            .map(|k| ((base + step * k) % modulo).to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    let schedule = format!(
        "{} {} * * {}",
        list(local.minute(), 15, 4, 60),
        list(local.hour(), 1, 9, 24),
        list(local.weekday().to_sunday_zero_offset(), 1, 5, 7),
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let ran = dir.path().join("ran");
    let mut command = sh(r#"date +%s >> "$1""#);
    command.extend(["sh".to_string(), ran.to_str().expect("a UTF-8 temp path").to_string()]);
    let guard = Guard::install(mgr, &task(&id, command, Some(&schedule)));
    mgr.enable(&task_id).expect("enable");
    let enabled = Timestamp::now();
    let status = task_status(mgr, &task_id);
    let returned = Timestamp::now();
    let next_run = status
        .next_run
        .unwrap_or_else(|| panic!("an armed timer has a next run: {status:?}"));

    // `next_run` is the first entry strictly after goetia read the time. Naming `first`, it was computed
    // before `first` and after enable returned, so the wait holds whenever status returned. A status that
    // returned before `first` must name it.
    if at(next_run) != first {
        assert!(
            returned >= first,
            "{timer}: next_run {} is not the first fire {first} of `{schedule}`; the lead was {lead:.1?}, enable returned {} it, status returned {} it",
            at(next_run),
            relative(enabled, first),
            relative(returned, first),
        );
        // Twice the setup, so a slow machine converges on a lead it fits instead of drawing again.
        let setup = returned.duration_since(now).unsigned_abs();
        let next_lead = (setup * 2).max(LEAD_FLOOR);
        eprintln!(
            "{timer}: setup took {setup:.1?} against a lead of {lead:.1?}: enable returned {} the first fire {first}, status returned {} it, naming next_run {}. Planning again with a lead of at least {next_lead:.1?}; the test re-plans until a setup fits or it is killed, and outside the `ci` profile nothing else bounds it",
            relative(enabled, first),
            relative(returned, first),
            at(next_run),
        );
        return ArmOutcome::Replan(next_lead);
    }
    ArmOutcome::Armed(Armed {
        _guard: guard,
        _dir: dir,
        id,
        timer,
        schedule,
        first,
        enabled,
        next_run,
        ran,
    })
}

/// `next_run` of a timer with 180 entries (four minutes, nine hours, five weekdays) is when launchd runs
/// the job: its run begins in the minute `next_run` names.
#[skuld::test]
fn next_run_is_when_launchd_runs_the_job(#[fixture(launchd_group)] _group: &Group) {
    let mgr = Launchd::new();
    let zone = system_zone().expect("the system time zone");
    // A slow machine re-plans until one setup fits in its lead; the test's kill bounds a machine that
    // never does.
    let mut lead = LEAD_FLOOR;
    let armed = loop {
        match arm(&mgr, &zone, lead) {
            ArmOutcome::Armed(armed) => break armed,
            ArmOutcome::Replan(next) => lead = next,
        }
    };
    let Armed {
        ref id,
        ref timer,
        ref schedule,
        first,
        enabled,
        next_run,
        ref ran,
        ..
    } = armed;

    let listed = print_job(timer).stdout.matches("descriptor = ").count();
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
            let printed = print_job(id).stdout;
            state = Some(print_field(&printed, "state = ").map(str::to_string));
            holds_a_run(&printed)
        });
        began = started(ran);
        began.is_some() || in_run == Some(false)
    });
    let Some(began) = began else {
        panic!(
            "{timer}: the job did not run in the minute of next_run {} (first fire {first} of `{schedule}`; enable returned {} it; waited {:.1?}); `launchctl print`: job state {:?}, runs: timer {}, job {}",
            at(next_run),
            relative(enabled, first),
            waiting.elapsed(),
            state.flatten(),
            runs_of(timer),
            runs_of(id),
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
