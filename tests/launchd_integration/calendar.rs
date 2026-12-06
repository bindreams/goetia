//! A calendar timer against launchd's own run of its job. launchd reports no next fire, so goetia computes
//! `next_run`, and the job's command must run in the minute it names. `next_run`'s search across days and
//! weekdays is tested against launchd's next fire measured at ten clocks in `src/backend/launchd/next_tests.rs`
//! (`next_fire_matches_launchds_measured_next_fire`), with its DST cases beside it; this test pins agreement
//! with real launchd for the first fire.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use goetia::backend::launchd::manager::Launchd;
use goetia::manager::ServiceManager as _;
use goetia::testing::{system_zone, task};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};

use crate::launchd::{Guard, holds_a_run, print_field, print_job};
use crate::support::cron_oracle::{assert_next_run_strict_time, strict_next_runs_of};
use crate::support::tasks::{id_of, sh, task_status};
use crate::support::{self, Group, launchd_group, wait};
use crate::tasks::runs_of;

const MINUTE: Duration = Duration::from_secs(60);
/// The least lead from planning to the first fire.
const LEAD_FLOOR: Duration = Duration::from_secs(120);
/// The least time from enable returning to the first fire for an attempt to count: launchd arms the timer
/// after enable returns. Where UserEventAgent logged its registration, it came at most 1.22 s after
/// bootstrap over 60 standalone runs, and 0.55-0.85 s after in the suite; the registrations it did not log
/// are known only to have finished within a 2-3 minute lead.
const ARM_MARGIN: Duration = Duration::from_secs(60);

/// When the job's command ran, by the second it wrote to `ran`; `None` while `ran` holds no whole line.
fn ran_at(ran: &Path) -> Option<SystemTime> {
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

/// A field's values from `from` up, `step` apart, at most `n`, below `end`: never a wrap to one before `from`.
fn forward(from: i8, step: usize, n: usize, end: i8) -> Vec<i8> {
    (from..end).step_by(step).take(n).collect()
}

/// Whether `zone` moves its offset forward, skipping local times, at a transition after `from` and at or
/// before `to`.
fn clocks_jump_forward(zone: &TimeZone, from: Timestamp, to: Timestamp) -> bool {
    zone.following(from)
        .take_while(|transition| transition.timestamp() <= to)
        .any(|transition| {
            let before = transition
                .timestamp()
                .checked_sub(SignedDuration::from_nanos(1))
                .expect("a time");
            transition.offset() > zone.to_offset(before)
        })
}

/// A timer installed and enabled for one attempt, with what the test checks it against. Dropping it
/// uninstalls the timer, then removes `dir`.
struct Armed {
    _guard: Guard,
    _dir: tempfile::TempDir,
    id: String,
    timer: String,
    schedule: String,
    entries: usize,
    first: Timestamp,
    enabled: Timestamp,
    next_run: SystemTime,
    ran: PathBuf,
}

/// The result of [`arm`].
enum ArmOutcome {
    Armed(Armed),
    /// Enable returned less than [`ARM_MARGIN`] before the first fire, or status returned past it naming a
    /// later entry. The attempt is uninstalled; the next one plans with this lead.
    Replan(Duration),
}

/// Plans a timer whose earliest entry after now, `first`, is the first whole minute more than `min_lead`
/// ahead (earlier only where the clocks go back before it), installs and enables it, and reads its
/// `next_run`. Panics if `next_run` is not the earliest entry after some instant between enable and status
/// returning, unless the clocks jump forward (a DST gap) between enable and the entry after that range: launchd
/// fires a local time the gap skips at the gap's end, which the cron oracle never names.
fn arm(mgr: &Launchd, zone: &TimeZone, min_lead: Duration) -> ArmOutcome {
    let id = support::random_test_id();
    let task_id = id_of(&id);
    let timer = format!("{id}@timer");

    let now = Timestamp::now();
    let ahead = now.checked_add(min_lead).expect("a time");
    let planned = Timestamp::from_second(ahead.as_second() / 60 * 60 + 60)
        .expect("a time")
        .to_zoned(zone.clone());
    // Each field runs forward from `planned`, so every other entry is later in the same Sunday-first week,
    // and the one before `planned` is more than two days back.
    let fields = [
        forward(planned.minute(), 15, 4, 60),
        forward(planned.hour(), 1, 9, 24),
        forward(planned.weekday().to_sunday_zero_offset(), 1, 5, 7),
    ];
    let entries = fields.iter().map(Vec::len).product();
    let [minutes, hours, weekdays] = fields.map(|field| field.iter().map(i8::to_string).collect::<Vec<_>>().join(","));
    let schedule = format!("{minutes} {hours} * * {weekdays}");
    // `planned`, unless the clocks go back in between and repeat an entry's local time before it.
    let [first, _] = strict_next_runs_of(&schedule, &task_id, now.into(), now.into());
    let first = at(first);
    let lead = Duration::try_from(first.duration_since(now)).expect("a fire ahead");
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

    // goetia read the clock between `enabled` and `returned`, so a status that returned before `first`
    // must name it. `gap_until` is the end of the window holding a DST gap that kept the check below from
    // judging `next_run`.
    let mut gap_until = None;
    if at(next_run) != first {
        assert!(
            returned >= first,
            "{timer}: next_run {} is not the first fire {first} of `{schedule}`; the lead was {lead:.1?}, enable returned {} it, status returned {} it",
            at(next_run),
            relative(enabled, first),
            relative(returned, first),
        );
        // The oracle never names a local time a DST gap skips, where launchd fires at the gap's end, so the
        // check is exact only with no gap from `enabled` to the oracle's entry after its range.
        let [_, upper] = strict_next_runs_of(&schedule, &task_id, enabled.into(), returned.into());
        let [beyond, _] = strict_next_runs_of(&schedule, &task_id, upper, upper);
        let beyond = at(beyond);
        if clocks_jump_forward(zone, enabled, beyond) {
            gap_until = Some(beyond);
        } else {
            assert_next_run_strict_time(Some(next_run), &schedule, &task_id, enabled.into(), returned.into());
        }
    } else if Duration::try_from(first.duration_since(enabled)).is_ok_and(|margin| margin >= ARM_MARGIN) {
        return ArmOutcome::Armed(Armed {
            _guard: guard,
            _dir: dir,
            id,
            timer,
            schedule,
            entries,
            first,
            enabled,
            next_run,
            ran,
        });
    }
    // Twice the setup, so a slow machine converges on a lead it fits instead of drawing again.
    let setup = returned.duration_since(now).unsigned_abs();
    let next_lead = (setup * 2).max(LEAD_FLOOR);
    let unchecked = gap_until.map_or(String::new(), |end| {
        format!(" (not checked against the cron: the clocks jump forward between enable and {end})")
    });
    eprintln!(
        "{timer}: setup took {setup:.1?} against a lead of {lead:.1?}: enable returned {} the first fire {first}, {ARM_MARGIN:?} needed; status returned {} it, naming next_run {}{unchecked}. Planning again with a lead of at least {next_lead:.1?}",
        relative(enabled, first),
        relative(returned, first),
        at(next_run),
    );
    ArmOutcome::Replan(next_lead)
}

/// `next_run` of a timer with up to 180 entries (up to four minutes, nine hours and five weekdays) is when
/// launchd runs the job: its command runs in the minute `next_run` names.
#[skuld::test]
fn next_run_is_when_launchd_runs_the_job(#[fixture(launchd_group)] _group: &Group) {
    // `zone` is /etc/localtime's, and the cron oracle reads libc's local time, which follows `TZ`.
    support::assert_no_tz();
    let mgr = Launchd::new();
    let zone = system_zone().expect("the system time zone");
    // Unbounded: the `ci` profile's kill bounds a machine whose setup never fits.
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
        entries,
        first,
        enabled,
        next_run,
        ref ran,
        ..
    } = armed;

    let listed = print_job(timer).stdout.matches("descriptor = ").count();
    assert_eq!(
        listed, entries,
        "{timer}: `launchctl print` lists the entries of `{schedule}`"
    );

    // The run is launchd's, not ours, so the wait has a failure bound: the end of the minute `next_run`
    // names. Past it, the wait goes on only while `print` shows the job holding a run, which writes its
    // line; any other state, or none, ends it.
    let end = next_run + MINUTE;
    let waiting = Instant::now();
    let mut wrote = None;
    let mut state = None;
    wait::until_paced(Duration::from_millis(100), || {
        // `print` is read before the file: a run it shows ended had written its line by then.
        let in_run = (SystemTime::now() >= end).then(|| {
            let printed = print_job(id).stdout;
            state = Some(print_field(&printed, "state = ").map(str::to_string));
            holds_a_run(&printed)
        });
        wrote = ran_at(ran);
        wrote.is_some() || in_run == Some(false)
    });
    let Some(wrote) = wrote else {
        panic!(
            "{timer}: the job did not run in the minute of next_run {} (first fire {first} of `{schedule}`; enable returned {} it, {ARM_MARGIN:?} needed; waited {:.1?}); `launchctl print`: job state {:?}, runs: timer {}, job {}",
            at(next_run),
            relative(enabled, first),
            waiting.elapsed(),
            state.flatten(),
            runs_of(timer),
            runs_of(id),
        );
    };
    assert!(
        (next_run..end).contains(&wrote),
        "{timer}: the job's command ran at {}, not in the minute of next_run {} (first fire {first} of `{schedule}`; enable returned {} it)",
        at(wrote),
        at(next_run),
        relative(enabled, first),
    );
}

/// `launchctl print` lists all 180 entries of `*/15 9-17 * * 1-5` (four minutes, nine hours, five
/// weekdays), the largest calendar `next_run_is_when_launchd_runs_the_job` can draw.
#[skuld::test]
fn launchd_lists_every_entry_of_a_180_entry_timer(#[fixture(launchd_group)] _group: &Group) {
    let mgr = Launchd::new();
    let id = support::random_test_id();
    let timer = format!("{id}@timer");
    let schedule = "*/15 9-17 * * 1-5";
    let _guard = Guard::install(&mgr, &task(&id, sh("true"), Some(schedule)));
    mgr.enable(&id_of(&id)).expect("enable");

    let listed = print_job(&timer).stdout.matches("descriptor = ").count();
    assert_eq!(
        listed, 180,
        "{timer}: `launchctl print` lists the entries of `{schedule}`"
    );
}
