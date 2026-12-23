//! Tasks on a real systemd: arming, the timer firing, `run` following a run through the journal,
//! `start`, `stop`, `restart`, and what the journal and `journalctl` do that the unit tests assume.
//!
//! The installing, arming, retyping and uninstalling of an idle task is `linux.rs`'s ("Tasks"); this
//! file adds the runs. A task that has to be caught in flight is [`Held`]: it announces itself and waits
//! on a FIFO, so a test waits on the program, never on a time. The Linux lane runs one test at a time;
//! the tests that change journald's configuration share the `JOURNALD_CONFIG` label, so that no two of
//! them overlap where tests run in parallel.

use std::fs;
#[cfg(feature = "cli")]
use std::io::{BufRead as _, BufReader};
#[cfg(feature = "cli")]
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
#[cfg(feature = "cli")]
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goetia::Error;
use goetia::backend::systemd::manager::Systemd;
#[cfg(feature = "cli")]
use goetia::cli::ExitCode;
use goetia::decide::Outcome;
use goetia::manager::{Budget, Exit, Installed, RunInFlight, ServiceManager, State, Status};
#[cfg(feature = "cli")]
use goetia::spec::User;
use goetia::spec::{DaemonSpec, HashSeed, Schedule, TaskSpec};

#[cfg(feature = "cli")]
use crate::linux::manager_entries;
use crate::linux::{
    CreatedRoot, FROM_PID_1, STARTING, TimerState, UNIT_DIR_EXCLUSIVE, armed_status, create_root, exiting, field,
    main_pid, output_entries, show_properties, started_at, started_invocations, status_in_steady_timer, timer_path,
    timer_read, timer_wants_symlink, unit_of,
};
#[cfg(feature = "cli")]
use crate::support::cleanup::DirGuard;
use crate::support::cleanup::{remove_or_warn, warn_left_behind};
use crate::support::cron_oracle::assert_next_run;
#[cfg(feature = "cli")]
use crate::support::tasks::{ChildGuard, mkfifo};
use crate::support::tasks::{
    Held, Lines, assert_same_text, id_of, run_task, sh, status_with_result, task_status, with_logs,
};
use crate::support::{self, Group, ServiceGuard, cmd, cron_oracle, systemd_group, wait};

/// Held by the tests that rewrite journald's configuration (and restart it) while they run.
#[skuld::label]
pub(crate) const JOURNALD_CONFIG: skuld::Label;

// Fixtures ============================================================================================================

fn task(id: &str, command: Vec<String>, schedule: Option<&str>) -> DaemonSpec {
    goetia::testing::task(id, command, schedule)
}

/// Stops `unit` on drop, so a thread waiting for a held run can end when its test panics.
struct StopOnDrop(String);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        drop(cmd::try_run("systemctl", &["stop", &self.0]));
    }
}

/// A journald drop-in for as long as it lives, and the restart that makes journald read it.
/// Registered before the file is written; removed, and journald restarted again, on drop.
struct JournaldConf {
    path: PathBuf,
    _root: CreatedRoot,
}

/// Restarts journald. Its units allow 5 starts in 10 seconds and then stay failed, which would leave
/// the host with no journal; the restart counters are reset first, as a restart of ours is not a
/// start the limit exists to stop.
fn restart_journald() -> Option<String> {
    cmd::run_cleanup(
        "systemctl",
        &[
            &[
                "reset-failed",
                "systemd-journald.service",
                "systemd-journald.socket",
                "systemd-journald-dev-log.socket",
            ],
            &["restart", "systemd-journald.service"],
        ],
        &[],
    )
}

impl JournaldConf {
    const DIR: &'static str = "/etc/systemd/journald.conf.d";

    fn set(settings: &str) -> JournaldConf {
        let root = create_root(Path::new(Self::DIR));
        let path = Path::new(Self::DIR).join("zz-goetia-test.conf");
        let conf = JournaldConf { path, _root: root };
        fs::write(
            &conf.path,
            format!(
                "[Journal]
{settings}"
            ),
        )
        .expect("write the journald drop-in");
        if let Some(problem) = restart_journald() {
            panic!("restart journald: {problem}");
        }
        conf
    }

    /// No rate limit: every line a run writes reaches the journal.
    fn unlimited() -> JournaldConf {
        Self::set(
            "RateLimitBurst=0
",
        )
    }
}

impl Drop for JournaldConf {
    fn drop(&mut self) {
        remove_or_warn(&self.path, false);
        warn_left_behind(restart_journald());
    }
}

/// `(invocation, EXIT_CODE, EXIT_STATUS)` of every "Main process exited" entry of `id`'s unit.
#[cfg(feature = "cli")]
fn exited(id: &str) -> Vec<(String, String, String)> {
    let unit = format!("UNIT={}", unit_of(id));
    manager_entries(&[unit.as_str(), "MESSAGE_ID=98e322203f7a4ed290d09fe03c09fe15"])
        .iter()
        .map(|entry| {
            let get = |name| field(entry, name).unwrap_or_default().to_string();
            (get("INVOCATION_ID"), get("EXIT_CODE"), get("EXIT_STATUS"))
        })
        .collect()
}

/// `seq 1 <count>`'s output.
fn counted(count: u32) -> Vec<u8> {
    (1..=count).flat_map(|n| format!("{n}\n").into_bytes()).collect()
}

/// The cursor of the newest stdout entry of `id`'s unit, or `None` for a unit with none: what a run
/// that has not started yet writes is after it.
fn stdout_end(id: &str) -> Option<String> {
    let unit = format!("_SYSTEMD_UNIT={}", unit_of(id));
    output_entries(&[unit.as_str(), "_TRANSPORT=stdout", "-r", "-n", "1"])
        .first()
        .map(|entry| field(entry, "__CURSOR").expect("an entry has a cursor").to_string())
}

/// The stdout lines of the newest run of `id`'s unit, written after `after` ([`stdout_end`] from
/// before the run), read by the one query `run` reads by (`_SYSTEMD_UNIT=` + `_TRANSPORT=stdout`),
/// from the run's own `goetia-run <INVOCATION_ID>` marker on, without the marker. Not `_STREAM_ID=`: a
/// rotation duplicate indexed under the unit's fields only would show here once what `run` shows
/// twice.
///
/// Panics when the entries after `after` are not exactly the run's own stream with its marker first.
///
/// Covers newline-terminated text lines only: an entry with no `MESSAGE` or with a `_LINE_BREAK`
/// panics.
fn run_stream_text(id: &str, after: Option<&str>) -> Vec<u8> {
    let invocation = started_invocations(id).pop().expect("a run started");
    let marker = format!("goetia-run {invocation}");
    let unit = format!("_SYSTEMD_UNIT={}", unit_of(id));
    let from = after.map(|cursor| format!("--after-cursor={cursor}"));
    let mut query = vec![unit.as_str(), "_TRANSPORT=stdout"];
    query.extend(from.as_deref());
    let entries = output_entries(&query);
    let first = entries.first().expect("a run wrote a stdout line");
    assert_eq!(
        field(first, "MESSAGE"),
        Some(marker.as_str()),
        "the first stdout entry after the run began is not its marker: a late line of an earlier run, which `run` may have missed"
    );
    let stream = field(first, "_STREAM_ID").expect("a stdout entry has a stream");
    entries[1..]
        .iter()
        .flat_map(|entry| {
            assert_eq!(
                field(entry, "_STREAM_ID"),
                Some(stream),
                "a stdout entry after the run began is of another stream: a late line of an earlier run, which `run` may have missed: {entry}"
            );
            assert!(
                entry.get("_LINE_BREAK").is_none(),
                "a line this helper does not cover: {entry}"
            );
            let mut line = field(entry, "MESSAGE")
                .expect("a line of the run is text")
                .as_bytes()
                .to_vec();
            line.push(b'\n');
            line
        })
        .collect()
}

/// Panics unless `got` holds every line of `want`, in order. Lines of its own besides are fine: the
/// journal's duplicates are not `run`'s to remove.
fn assert_holds_in_order(run: usize, got: &[u8], want: &[u8]) {
    let mut wanted = want.split_inclusive(|&b| b == b'\n').peekable();
    for line in got.split_inclusive(|&b| b == b'\n') {
        if wanted.peek() == Some(&line) {
            wanted.next();
        }
    }
    let missing = wanted.next();
    assert!(
        missing.is_none(),
        "run {run}: the journal lacks {:?} (and what follows it)",
        missing.map(String::from_utf8_lossy)
    );
}

/// The pids of this process's children that are `journalctl`, a zombie among them. The test binary is
/// one test's process under nextest, so a child of its own is a child of this test.
fn journalctl_children() -> Vec<u32> {
    let me = std::process::id();
    fs::read_dir("/proc")
        .expect("read /proc")
        .flatten()
        .filter_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let stat = fs::read_to_string(entry.path().join("stat")).ok()?;
            let (comm, rest) = stat[stat.find('(')? + 1..].rsplit_once(')')?;
            let parent: u32 = rest.split_whitespace().nth(1)?.parse().ok()?;
            (comm == "journalctl" && parent == me).then_some(pid)
        })
        .collect()
}

/// The local-time wall clock `year-month-day hour:minute` as a time, as the oracle reads it.
fn local_time(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> SystemTime {
    // SAFETY: an all-zero `tm` is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month - 1;
    tm.tm_mday = day;
    tm.tm_hour = hour;
    tm.tm_min = minute;
    tm.tm_isdst = -1;
    // SAFETY: `tm` is valid for the call.
    let secs = unsafe { libc::mktime(&mut tm) };
    UNIX_EPOCH + Duration::from_secs(u64::try_from(secs).expect("a time after the epoch"))
}

fn parse_schedule(text: &str) -> Schedule {
    let id = id_of("oracle-walk");
    let seed = HashSeed {
        hostname: "testing",
        id: &id,
    };
    Schedule::parse(text, &seed).expect("a schedule")
}

/// A minute that matches at `before` is its own latest match, whether `before` is on it or inside it.
#[skuld::test]
fn the_latest_minute_at_or_before_includes_the_minute_of_before() {
    let schedule = parse_schedule("* * * * *");
    let minute = local_time(2026, 5, 20, 9, 41);

    for before in [minute, minute + Duration::from_secs(25)] {
        assert_eq!(cron_oracle::latest_minute_at_or_before(&schedule, before), minute);
    }
}

/// The walk back crosses months: the 31st at midnight, looked for from mid-April, is 31 March.
#[skuld::test]
fn the_latest_minute_at_or_before_walks_back_across_months() {
    let schedule = parse_schedule("0 0 31 * *");

    assert_eq!(
        cron_oracle::latest_minute_at_or_before(&schedule, local_time(2026, 4, 15, 12, 0)),
        local_time(2026, 3, 31, 0, 0)
    );
}

// Arming and the timer ================================================================================================

/// `list` reports a task as a task: its spec and a task status.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_listed_task_reports_a_task_status(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let mgr = Systemd::new();
    mgr.install(&exiting(&id, 0), false).expect("install");

    let listed = mgr.list().expect("list");

    let status = listed
        .into_iter()
        .find_map(|entry| match entry {
            Installed::Ours { spec, status } if spec.common().id.as_str() == id => Some(status),
            _ => None,
        })
        .expect("the task is listed");
    let Status::Task(status) = status else {
        panic!("a task is listed with a task status: {status:?}");
    };
    assert_eq!(status.common.state, State::Idle);
}

/// The `OnCalendar` goetia renders fires at the fields the schedule resolves to: `next_run` is the
/// oracle's next minute for each shape (both day fields set (OR), steps, Sunday as 0 and as 7, lists).
/// The oracle shares goetia's parser, so this checks the rendering and systemd's reading of it, not the
/// parsing.
#[skuld::test]
fn the_rendered_on_calendar_fires_at_the_resolved_fields(#[fixture(systemd_group)] _group: &Group) {
    let mgr = Systemd::new();
    for text in [
        "*/7 * * * *",
        "0 3 * * *",
        "30 4 * * 0",
        "30 4 * * 7",
        "15 2,14,22 * * *",
        "0 0 13 * 5",
        "0 0 1,15 * *",
        "0 0 31 * *",
        "*/20 */6 * * 1-5",
        "0 12 1 */3 *",
    ] {
        let id = support::random_test_id();
        let _guard = ServiceGuard::new(&id);
        mgr.install(&task(&id, vec!["/bin/true".to_string()], Some(text)), false)
            .expect("install");
        let before = SystemTime::now();
        mgr.enable(&id_of(&id)).expect("enable");
        // A schedule's minute can come due here, and a run the timer started has no next run until it
        // ends. The window must cover a fire: `after` is the later of the wall clock now and the timer's
        // last trigger, which systemd stamped from its own clock, so it holds even when the lane's wall
        // clock steps back between the fire and this read.
        let status = armed_status(&mgr, &id_of(&id));
        let now = SystemTime::now();
        let after = timer_read(&id).last_trigger.map_or(now, |fired| fired.max(now));

        assert_next_run(&status, text, &id_of(&id), before, after);
    }
}

/// Where systemd keeps the stamp of `id`'s timer.
fn stamp_path(id: &str) -> PathBuf {
    PathBuf::from(support::SYSTEMD_STAMP_DIR).join(format!("stamp-{id}.timer"))
}

/// A daily schedule (cron text) at the local time `when` names, in `date -d` words.
fn daily_at(when: &str) -> String {
    let at = cmd::run("date", &["-d", when, "+%-M %-H"]).expect_ok().stdout;
    format!("{} * * *", at.trim())
}

/// Gives `id`'s timer a stamp from two hours ago, so a schedule time since then is a missed one.
fn plant_stale_stamp(id: &str) {
    cmd::run("touch", &["-d", "-2 hours", &stamp_path(id).to_string_lossy()]).expect_ok();
}

/// Arming a task again makes up no run its schedule named while goetia's `disable` had it disarmed: the
/// arm clears the timer's stamp first, and the timer then remembers no elapse and waits for the next
/// time its schedule names. The stamp is planted two hours old, and the schedule's time was a minute ago.
#[skuld::test]
fn arming_a_disabled_task_makes_up_no_run_for_the_time_it_was_disarmed(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    let schedule = daily_at("-1 min");
    mgr.install(&task(&id, vec!["/bin/true".to_string()], Some(&schedule)), false)
        .expect("install");
    mgr.enable(&task_id).expect("enable");
    mgr.disable(&task_id).expect("disable");
    plant_stale_stamp(&id);

    let before = SystemTime::now();
    mgr.enable(&task_id).expect("enable again");
    let status = task_status(&mgr, &task_id);
    let after = SystemTime::now();

    assert_eq!(
        timer_read(&id).last_trigger,
        None,
        "the timer remembers no elapse: nothing was made up"
    );
    assert!(status.common.enabled, "{status:?}");
    assert_next_run(&status, &schedule, &task_id, before, after);
}

/// A stamp that `uninstall` leaves behind (systemd keeps it when the timer's file goes) is cleared by
/// the next arm of that id, which is the arm of a new install.
#[skuld::test]
fn a_stamp_left_by_uninstall_is_cleared_by_the_next_arm_of_the_id(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    let schedule = daily_at("-1 min");
    let spec = task(&id, vec!["/bin/true".to_string()], Some(&schedule));
    mgr.install(&spec, false).expect("install");
    mgr.enable(&task_id).expect("enable");
    mgr.uninstall(&task_id, RunInFlight::Stop).expect("uninstall");
    assert!(stamp_path(&id).exists(), "systemd keeps the stamp: the precondition");
    plant_stale_stamp(&id);

    mgr.install(&spec, false).expect("install again");
    let before = SystemTime::now();
    mgr.enable(&task_id).expect("enable");
    let status = task_status(&mgr, &task_id);
    let after = SystemTime::now();

    // A catch-up is dispatched after `enable` returns, so read the next run, which is absent while one
    // is being made up.
    assert_next_run(&status, &schedule, &task_id, before, after);
    assert_eq!(
        timer_read(&id).last_trigger,
        None,
        "the timer remembers no elapse: nothing was made up"
    );
}

/// An active timer is armed already: `enable` leaves its stamp, and with it the catch-up of a downtime.
/// The schedule names a time twelve hours away, which the test cannot reach: a time elapsing in it would
/// rewrite the stamp.
#[skuld::test]
fn enable_of_an_armed_task_leaves_its_stamp(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    let far = daily_at("+12 hours");
    mgr.install(&task(&id, vec!["/bin/true".to_string()], Some(&far)), false)
        .expect("install");
    mgr.enable(&task_id).expect("enable");
    let before = fs::metadata(stamp_path(&id))
        .and_then(|m| m.modified())
        .expect("an armed timer has a stamp");

    mgr.enable(&task_id).expect("enable of an armed task");

    let after = fs::metadata(stamp_path(&id))
        .and_then(|m| m.modified())
        .expect("the stamp");
    assert_eq!(before, after, "the stamp is the one it was");
}

/// A timer whose `Persistent=` an administrator turned off keeps no stamp, and systemd refuses to clean
/// it: arming it asks nothing of `clean`, and `disable` and `uninstall` still work.
#[skuld::test]
fn a_timer_with_persistence_turned_off_still_arms_disarms_and_uninstalls(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    mgr.install(&exiting(&id, 0), false).expect("install");
    let dropin = PathBuf::from(support::SYSTEMD_UNIT_DIR).join(format!("{id}.timer.d"));
    fs::create_dir(&dropin).expect("a drop-in directory");
    fs::write(dropin.join("override.conf"), "[Timer]\nPersistent=no\n").expect("a drop-in");
    cmd::run("systemctl", &["daemon-reload"]).expect_ok();

    mgr.enable(&task_id).expect("enable");
    assert!(task_status(&mgr, &task_id).common.enabled);
    mgr.disable(&task_id).expect("disable");
    assert!(!task_status(&mgr, &task_id).common.enabled);
    mgr.enable(&task_id).expect("enable again");
    mgr.uninstall(&task_id, RunInFlight::Stop).expect("uninstall");
    assert!(!timer_path(&id).exists());
}

/// An install that moves an armed task's schedule to a time between the timer's last elapse and now makes
/// up no run: the timer is disarmed, written, reloaded and armed again (a reload alone would start the
/// job at once), and it waits for the new schedule's next time. The armed timer is given a last elapse
/// two hours old by arming it by hand over a stale stamp; goetia's own arm would clear that.
#[skuld::test]
fn install_over_an_armed_task_with_a_schedule_already_past_makes_up_no_run(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    let command = vec!["/bin/true".to_string()];
    mgr.install(&task(&id, command.clone(), Some(&daily_at("+1 hour"))), false)
        .expect("install");
    plant_stale_stamp(&id);
    cmd::run("systemctl", &["enable", "--now", &format!("{id}.timer")]).expect_ok();
    assert!(
        timer_read(&id).last_trigger.is_some(),
        "the precondition: an armed timer that remembers an elapse"
    );

    let schedule = daily_at("-1 min");
    let before = SystemTime::now();
    let outcome = mgr
        .install(&task(&id, command, Some(&schedule)), false)
        .expect("install a new schedule");
    let status = task_status(&mgr, &task_id);
    let after = SystemTime::now();

    assert!(matches!(outcome, Outcome::Update { .. }), "{outcome:?}");
    assert_eq!(
        timer_read(&id).last_trigger,
        None,
        "the timer remembers no elapse: nothing was made up"
    );
    assert!(status.common.enabled, "{status:?}");
    assert_next_run(&status, &schedule, &task_id, before, after);
}

/// A disabled task's changed schedule is only written: the timer is not armed, so it never starts.
#[skuld::test]
fn install_over_a_disabled_task_with_a_changed_schedule_only_writes_it(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    let command = vec!["/bin/true".to_string()];
    mgr.install(&task(&id, command.clone(), Some("0 3 * * *")), false)
        .expect("install");

    let outcome = mgr
        .install(&task(&id, command, Some("0 5 * * *")), false)
        .expect("install a new schedule");

    assert!(matches!(outcome, Outcome::Update { .. }), "{outcome:?}");
    let status = task_status(&mgr, &task_id);
    assert!(!status.common.enabled, "{status:?}");
    assert_eq!(status.next_run, None, "{status:?}");
    assert!(!stamp_path(&id).exists(), "the timer never started");
}

/// A task with its schedule dropped has no timer to fire, and the timer it had is gone and not running.
#[skuld::test]
fn dropping_the_schedule_disarms_the_timer(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    let command = vec!["/bin/true".to_string()];
    mgr.install(&task(&id, command.clone(), Some("0 3 * * *")), false)
        .expect("install");
    mgr.enable(&task_id).expect("enable");
    assert!(timer_wants_symlink(&id).exists(), "the timer is armed");

    let outcome = mgr
        .install(&task(&id, command, None), false)
        .expect("install without a schedule");

    assert!(matches!(outcome, Outcome::Update { .. }), "{outcome:?}");
    assert!(!timer_path(&id).exists(), "no schedule, no timer");
    assert!(fs::symlink_metadata(timer_wants_symlink(&id)).is_err());
    let active = cmd::run("systemctl", &["is-active", &format!("{id}.timer")]);
    assert!(!active.ok(), "the timer is not running: {active}");
    let status = task_status(&mgr, &task_id);
    assert!(!status.common.enabled, "{status:?}");
    assert_eq!(status.next_run, None, "{status:?}");
}

/// The timer starts the task by itself: the test starts nothing, and blocks on the program's own
/// announcement. The first status is read while the timer's state holds steady, and its next run must
/// be the timer's own: the elapse an armed timer waits for, or none for a timer that has already fired
/// (the minute can turn between `enable` and the read) and whose run is in flight until `release`. The
/// run is the timer's, since the test starts nothing, and `last_run` must be the time of its one
/// "Starting" entry, not a time near the timer's trigger: the wall clock of a VM can step back between
/// the manager's stamp and journald's.
///
/// It does not check when the timer fired. What would make it fire at another time has its own test:
/// a run made up on arm (`arming_a_disabled_task_makes_up_no_run_for_the_time_it_was_disarmed`,
/// `a_stamp_left_by_uninstall_is_cleared_by_the_next_arm_of_the_id`,
/// `install_over_an_armed_task_with_a_schedule_already_past_makes_up_no_run`), the keys goetia renders
/// (`timer_unit_text_is_exact` in `generate_tests.rs`) and the calendar fields
/// (`the_rendered_on_calendar_fires_at_the_resolved_fields`).
///
/// The task is disabled before `release`, so the timer cannot fire a second run that nobody releases;
/// that leaves no re-arming to check here, which `a_task_is_installed_armed_run_reported_and_uninstalled`
/// does.
#[skuld::test]
fn the_timer_fires_by_itself(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mut held = Held::new();
    let mgr = Systemd::new();
    mgr.install(&task(&id, held.command.clone(), Some("* * * * *")), false)
        .expect("install");
    mgr.enable(&task_id).expect("enable");
    let (armed, timer) = status_in_steady_timer(&mgr, &task_id);
    match timer.state {
        TimerState::Waiting => assert_eq!(
            armed.next_run, timer.next,
            "the next run is the elapse the timer waits for: {armed:?}"
        ),
        TimerState::Running => assert_eq!(
            armed.next_run, None,
            "a timer whose run is in flight has no next run: {armed:?}"
        ),
        TimerState::Elapsed | TimerState::Other(_) => panic!("the timer is {timer:?} after `enable`: {armed:?}"),
    }

    held.wait_started();

    let running = task_status(&mgr, &task_id);
    assert_eq!(running.common.state, State::Running, "{running:?}");
    assert!(
        timer_read(&id).last_trigger.is_some(),
        "the timer that started the run remembers its elapse"
    );

    // A run in flight carries on, and the timer cannot fire again until it has ended.
    mgr.disable(&task_id).expect("disable");
    held.release();
    let finished = status_with_result(&mgr, &task_id);
    assert_eq!(finished.last_result, Some(Exit::Code(0)), "{finished:?}");
    assert_eq!(finished.last_run, Some(started_at(&id)), "{finished:?}");
}

/// `disable` stops the schedule, not the run in flight.
#[skuld::test]
fn disable_leaves_a_run_in_flight_running(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mut held = Held::new();
    let mgr = Systemd::new();
    mgr.install(&task(&id, held.command.clone(), Some("0 3 * * *")), false)
        .expect("install");
    mgr.enable(&task_id).expect("enable");
    mgr.start(&task_id, Budget::DEFAULT).expect("start");
    held.wait_started();

    mgr.disable(&task_id).expect("disable");

    let status = task_status(&mgr, &task_id);
    assert_eq!(status.common.state, State::Running, "{status:?}");
    assert!(!status.common.enabled, "{status:?}");
    held.release();
    assert_eq!(status_with_result(&mgr, &task_id).last_result, Some(Exit::Code(0)));
}

/// An exit 0 unloads the unit, and the journal still says how the run went and when: `last_run` is
/// the time of the unit's one "Starting" entry. (Not compared with a `SystemTime::now()` taken
/// before the start: the wall clock of a VM can step back between two reads.)
#[skuld::test]
fn status_after_a_successful_run_reads_exit_0_from_the_journal(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    mgr.install(&task(&id, vec!["/bin/true".to_string()], None), false)
        .expect("install");

    mgr.start(&task_id, Budget::DEFAULT).expect("start");

    let status = status_with_result(&mgr, &task_id);
    assert_eq!(status.last_result, Some(Exit::Code(0)), "{status:?}");
    assert_eq!(status.last_run, Some(started_at(&id)), "{status:?}");
    assert_eq!(status.common.state, State::Idle, "{status:?}");
}

// start, stop, restart, uninstall =====================================================================================

#[skuld::test]
fn start_returns_before_the_run_ends(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mut held = Held::new();
    let mgr = Systemd::new();
    mgr.install(&task(&id, held.command.clone(), None), false)
        .expect("install");

    mgr.start(&task_id, Budget::DEFAULT).expect("start");

    let status = task_status(&mgr, &task_id);
    assert_eq!(status.common.state, State::Running, "{status:?}");
    held.wait_started();
    held.release();
    assert_eq!(status_with_result(&mgr, &task_id).last_result, Some(Exit::Code(0)));
}

#[skuld::test]
fn start_of_a_task_while_it_runs_starts_nothing_new(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mut held = Held::new();
    let mgr = Systemd::new();
    mgr.install(&task(&id, held.command.clone(), None), false)
        .expect("install");
    mgr.start(&task_id, Budget::DEFAULT).expect("start");
    held.wait_started();
    let pid = task_status(&mgr, &task_id).common.pid;

    mgr.start(&task_id, Budget::DEFAULT).expect("start again");

    assert_eq!(started_invocations(&id).len(), 1, "a second run began");
    let status = task_status(&mgr, &task_id);
    assert_eq!((status.common.state, status.common.pid), (State::Running, pid));
}

/// `stop` ends the run in flight with SIGTERM and leaves the task idle; `run`, following that run,
/// returns the signal.
#[skuld::test]
fn run_of_a_stopped_run_reports_sigterm(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let held = Held::new();
    let mgr = Systemd::new();
    mgr.install(&task(&id, held.command.clone(), None), false)
        .expect("install");
    let (lines, shown) = mpsc::channel();

    let exit = std::thread::scope(|scope| {
        let _stop = StopOnDrop(unit_of(&id));
        let (mgr, task_id) = (&mgr, &task_id);
        let run = scope.spawn(move || mgr.run(task_id, &mut Lines(lines)));
        let mut seen = Vec::new();
        while !seen.windows(6).any(|window| window == b"ready\n") {
            seen.extend(shown.recv().expect("the run ended before the task said ready"));
        }
        mgr.stop(task_id, Some(Budget::DEFAULT)).expect("stop");
        run.join().expect("the run's thread")
    });

    assert_eq!(exit.expect("run"), Exit::Signal(15));
    assert_eq!(task_status(&mgr, &task_id).common.state, State::Idle);
}

/// `run` of a task in flight is refused and starts nothing: the run in flight is the only one.
#[skuld::test]
fn run_refuses_a_run_in_flight(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mut held = Held::new();
    let mgr = Systemd::new();
    mgr.install(&task(&id, held.command.clone(), None), false)
        .expect("install");
    mgr.start(&task_id, Budget::DEFAULT).expect("start");
    held.wait_started();
    let pid = task_status(&mgr, &task_id).common.pid;
    let mut out = Vec::new();

    let e = mgr.run(&task_id, &mut out).expect_err("a task in flight is not run");

    assert!(matches!(e, Error::AlreadyRunning { .. }), "{e:?}");
    assert!(out.is_empty());
    assert_eq!(started_invocations(&id).len(), 1, "a second run began");
    assert_eq!(task_status(&mgr, &task_id).common.pid, pid);
}

/// `restart` of a task in flight ends that run (SIGTERM) and starts a new one under the same job; the
/// first run's result is its own, in the journal. Both forms: the waited one stops, then starts, and
/// the unwaited one is one `systemctl restart --no-block`.
#[cfg(feature = "cli")]
#[skuld::test]
fn restart_of_a_running_task_ends_it_and_starts_a_new_run(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mut held = Held::new();
    let mgr = Systemd::new();
    mgr.install(&task(&id, held.command.clone(), None), false)
        .expect("install");
    mgr.start(&task_id, Budget::DEFAULT).expect("start");
    held.wait_started();
    let restart = |timeout: Option<Duration>| {
        let args = goetia::cli::restart::Args {
            ids: vec![id.clone()],
            wait: goetia::cli::wait::WaitArgs {
                timeout,
                no_timeout: false,
            },
        };
        let get_manager = || -> goetia::Result<Box<dyn ServiceManager>> { Ok(Box::new(Systemd::new())) };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        // Truthful, not a stub: the group's elevation check is this test's own precondition.
        let code = goetia::cli::restart::run(&args, &get_manager, &|| true, &mut out, &mut err);
        assert_eq!(
            code,
            ExitCode::Success,
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&err)
        );
    };

    restart(None);
    held.wait_started();
    restart(Some(Duration::ZERO));
    held.wait_started();

    let runs = started_invocations(&id);
    assert_eq!(runs.len(), 3, "{runs:?}");
    let ended = exited(&id);
    assert_eq!(
        ended,
        [
            (runs[0].clone(), "killed".to_string(), "15".to_string()),
            (runs[1].clone(), "killed".to_string(), "15".to_string())
        ],
        "each run restarted ended with SIGTERM"
    );
    let status = task_status(&mgr, &task_id);
    assert_eq!(status.common.state, State::Running, "{status:?}");
    held.release();
    assert_eq!(status_with_result(&mgr, &task_id).last_result, Some(Exit::Code(0)));
}

#[skuld::test]
fn uninstall_of_a_running_armed_task_stops_it_first(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mut held = Held::new();
    let mgr = Systemd::new();
    mgr.install(&task(&id, held.command.clone(), Some("0 3 * * *")), false)
        .expect("install");
    mgr.enable(&task_id).expect("enable");
    mgr.start(&task_id, Budget::DEFAULT).expect("start");
    held.wait_started();
    let pid: u32 = main_pid(&id).parse().expect("a pid");
    assert_ne!(pid, 0, "the run has a process");

    mgr.uninstall(&task_id, RunInFlight::Stop).expect("uninstall");

    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "the run's process is gone"
    );
    assert!(!crate::linux::unit_path(&id).exists() && !timer_path(&id).exists());
    assert!(fs::symlink_metadata(timer_wants_symlink(&id)).is_err());
    let active = cmd::run("systemctl", &["is-active", &format!("{id}.timer")]);
    assert!(!active.ok(), "the timer is not running: {active}");
    let e = mgr.status(&task_id).expect_err("nothing is installed");
    assert!(matches!(e, Error::NotInstalled { .. }), "{e:?}");
}

// install =============================================================================================================

/// `env` that `/bin/sh` resets is refused, and nothing is written.
#[skuld::test]
fn a_task_whose_env_sh_resets_is_refused_before_anything_is_written(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let DaemonSpec::Task(spec) = task(&id, vec!["/bin/true".to_string()], Some("0 3 * * *")) else {
        unreachable!("`task` builds a task");
    };
    let mut fields = spec.into_fields();
    fields.common.env.insert("IFS".to_string(), ",".to_string());
    let spec = DaemonSpec::from(TaskSpec::new(fields).expect("the spec rules do not know sh"));

    let e = Systemd::new().install(&spec, false).expect_err("refused");

    assert!(matches!(e, Error::Invalid { .. }), "{e:?}");
    let message = e.to_string();
    assert!(message.contains("IFS") && message.contains("/bin/sh"), "{message}");
    assert!(!crate::linux::unit_path(&id).exists() && !timer_path(&id).exists());
}

/// `sh` execs a task's `command[0]` as written, so the program runs and its output arrives.
#[skuld::test]
fn a_task_whose_command_has_a_backslash_quote_or_trailing_space_installs_and_runs(
    #[fixture(systemd_group)] _group: &Group,
) {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().expect("tempdir");
    for name in [r"a\b", "a\"b", "a'b", "a ", "a\\b\"c'd "] {
        let program = dir.path().join(name);
        fs::write(&program, "#!/bin/sh\necho announced\n").expect("write the program");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("make it executable");
        let id = support::random_test_id();
        let _guard = ServiceGuard::new(&id);
        let task_id = id_of(&id);
        let mgr = Systemd::new();
        let command = vec![program.to_str().expect("a UTF-8 path").to_string()];
        mgr.install(&task(&id, command, None), false)
            .unwrap_or_else(|e| panic!("{name:?}: install: {}", e.report()));

        let (exit, out) = run_task(&mgr, &task_id);

        assert_eq!(exit, Exit::Code(0), "{name:?}");
        assert_eq!(String::from_utf8_lossy(&out), "announced\n", "{name:?}");
    }
}

// run =================================================================================================================

/// What a run shows and how it ends, through the library and through `goetia daemon run`: stdout and
/// stderr lines in order, and the program's own exit code.
#[skuld::test]
fn run_streams_journal_output_and_returns_the_exit_code(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    mgr.install(&task(&id, sh("echo out-line; echo err-line >&2; exit 3"), None), false)
        .expect("install");

    let (exit, out) = run_task(&mgr, &task_id);

    assert_eq!(exit, Exit::Code(3));
    assert_eq!(String::from_utf8_lossy(&out), "out-line\nerr-line\n");
    let status = task_status(&mgr, &task_id);
    assert_eq!(status.common.state, State::Idle, "{status:?}");
    assert_eq!(status.last_result, Some(Exit::Code(3)), "{status:?}");

    #[cfg(feature = "cli")]
    {
        let args = goetia::cli::run::Args { id: id.clone() };
        let get_manager = || -> goetia::Result<Box<dyn ServiceManager>> { Ok(Box::new(Systemd::new())) };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        // Truthful, not a stub: the group's elevation check is this test's own precondition.
        let code = goetia::cli::run::run(&args, &get_manager, &|| true, &mut out, &mut err);
        assert_eq!(code, ExitCode::Run(3), "stderr:\n{}", String::from_utf8_lossy(&err));
        assert_eq!(String::from_utf8_lossy(&out), "out-line\nerr-line\n");
    }
}

/// What a run shows is what the program wrote: a last line with no newline has none, and a line longer
/// than journald's `LineMax` (which it stores in pieces) is one line again.
#[skuld::test]
fn run_shows_the_programs_own_line_ends(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    // One process writes it all (a second writer would end an unterminated line at its pid change): 60000
    // bytes, past the default LineMax of 48K (49152), then a line with no newline at its end.
    let script =
        r#"awk 'BEGIN { s = "x"; while (length(s) < 60000) s = s s; print substr(s, 1, 60000); printf "a\nlast" }'"#;
    mgr.install(&task(&id, sh(script), None), false).expect("install");

    let (exit, out) = run_task(&mgr, &task_id);

    assert_eq!(exit, Exit::Code(0));
    let expected = format!("{}\na\nlast", "x".repeat(60000));
    assert_eq!(String::from_utf8_lossy(&out), expected);
}

/// A start job queued behind another unit's and canceled before it runs (a `stop` racing the request)
/// writes no journal entry, so `run` learns of its end from the manager no longer holding it, and says
/// the outcome is unknown: a canceled job and a journal that keeps no manager messages look the same.
#[skuld::test]
fn run_of_a_start_job_canceled_before_it_ran_ends_with_an_unknown_outcome(#[fixture(systemd_group)] _group: &Group) {
    let blocker_id = support::random_test_id();
    let _blocker_guard = ServiceGuard::new(&blocker_id);
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mut held = Held::new();
    let mgr = Systemd::new();
    mgr.install(&task(&blocker_id, held.command.clone(), None), false)
        .expect("install the blocker");
    mgr.install(&task(&id, vec!["/bin/true".to_string()], None), false)
        .expect("install");
    // The task's job is ordered after the blocker's, so its start job waits while the blocker runs.
    // The guard removes the `.d` directory with the unit.
    let dropin = Path::new(support::SYSTEMD_UNIT_DIR).join(format!("{}.d", unit_of(&id)));
    fs::create_dir(&dropin).expect("the drop-in directory");
    fs::write(
        dropin.join("after.conf"),
        format!("[Unit]\nAfter={}\n", unit_of(&blocker_id)),
    )
    .expect("the drop-in");
    cmd::run("systemctl", &["daemon-reload"]).expect_ok();
    mgr.start(&id_of(&blocker_id), Budget::DEFAULT)
        .expect("start the blocker");
    held.wait_started();
    let _release = StopOnDrop(unit_of(&blocker_id));

    let result = std::thread::scope(|scope| {
        let running = scope.spawn(|| mgr.run(&task_id, &mut Vec::new()));
        // The job is queued once the manager lists it; then it is canceled.
        wait::until(|| {
            cmd::run("systemctl", &["list-jobs", "--no-legend"])
                .stdout
                .lines()
                .any(|job| job.contains(&unit_of(&id)))
        });
        cmd::run("systemctl", &["stop", &unit_of(&id)]).expect_ok();
        running.join().expect("the run did not panic")
    });

    let e = result.expect_err("the job was canceled");
    assert!(
        matches!(e, Error::RequestInDoubt { reached: true, .. }),
        "{}",
        e.report()
    );
    assert!(e.is_indeterminate());
    assert!(
        e.report().to_string().contains("canceled before it ran"),
        "{}",
        e.report()
    );
    held.release();
}

/// Every line of a run that prints a great deal arrives, in order, run after run: the terminal entry
/// comes before most of such a run's output, and the rest is read after it.
#[skuld::test(labels = [JOURNALD_CONFIG], serial = JOURNALD_CONFIG)]
fn run_returns_every_line_of_a_chatty_run(#[fixture(systemd_group)] _group: &Group) {
    let _journald = JournaldConf::unlimited();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    mgr.install(
        &task(
            &id,
            vec!["/usr/bin/seq".to_string(), "1".to_string(), "20000".to_string()],
            None,
        ),
        false,
    )
    .expect("install");
    let want = counted(20000);

    for n in 1..=20 {
        let before = stdout_end(&id);
        let (exit, out) = run_task(&mgr, &task_id);

        assert_eq!(exit, Exit::Code(0));
        let journaled = run_stream_text(&id, before.as_deref());
        assert_same_text(n, &out, &journaled);
        assert_holds_in_order(n, &journaled, &want);
    }
}

/// A line of 5000 bytes (over the 4088 `journalctl` nulls without `-a`) and one with a control byte.
#[skuld::test]
fn a_line_of_5000_bytes_and_a_control_byte_arrive_whole(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let long = "x".repeat(5000);
    let mgr = Systemd::new();
    mgr.install(
        &task(
            &id,
            ["/usr/bin/printf", "%s\\001end\\n", long.as_str()]
                .map(String::from)
                .to_vec(),
            None,
        ),
        false,
    )
    .expect("install");

    let (exit, out) = run_task(&mgr, &task_id);

    assert_eq!(exit, Exit::Code(0));
    let mut want = long.into_bytes();
    want.extend_from_slice(b"\x01end\n");
    assert_eq!(out, want);
}

/// A run starts right behind a chatty one and shows none of its lines: what it shows is its own stream
/// in the journal, which holds `second-run` and nothing of the first run's. The second run starts
/// after the first `run` has synced and returned, so any first-run line after `before` is a line
/// `run` missed.
#[skuld::test(labels = [JOURNALD_CONFIG], serial = JOURNALD_CONFIG)]
fn a_second_run_shows_none_of_the_first_runs_lines(#[fixture(systemd_group)] _group: &Group) {
    let _journald = JournaldConf::unlimited();
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    let flag = dir.path().join("flag");
    let script = format!(
        "if [ -e \"{flag}\" ]; then rm \"{flag}\"; echo second-run; else : > \"{flag}\"; seq 1 20000; fi",
        flag = flag.display()
    );
    let mgr = Systemd::new();
    mgr.install(&task(&id, sh(&script), None), false).expect("install");
    let first = counted(20000);

    for n in 1..=20 {
        let before = stdout_end(&id);
        let (_, out) = run_task(&mgr, &task_id);
        let journaled = run_stream_text(&id, before.as_deref());
        assert_same_text(n, &out, &journaled);
        assert_holds_in_order(n, &journaled, &first);

        let before = stdout_end(&id);
        let (exit, out) = run_task(&mgr, &task_id);
        assert_eq!(exit, Exit::Code(0));
        let journaled = run_stream_text(&id, before.as_deref());
        assert_same_text(n, &out, &journaled);
        assert_holds_in_order(n, &journaled, b"second-run\n");
        assert!(
            journaled
                .split_inclusive(|&b| b == b'\n')
                .all(|line| line == b"second-run\n"),
            "run {n}: the second run's stream holds a line of another run"
        );
    }
}

/// The program counts its runs in `dir`: run `n` prints `run <n>`.
fn counting(dir: &Path) -> Vec<String> {
    let counter = dir.join("count");
    sh(&format!(
        "n=$(cat \"{c}\" 2>/dev/null || echo 0); n=$((n + 1)); echo $n > \"{c}\"; echo \"run $n\"",
        c = counter.display()
    ))
}

/// Run after run, each shows its own line and no other run's, in the journal.
#[skuld::test]
fn back_to_back_runs_show_only_their_own_lines(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    let mgr = Systemd::new();
    mgr.install(&task(&id, counting(dir.path()), None), false)
        .expect("install");

    for n in 1..=20 {
        let (exit, out) = run_task(&mgr, &task_id);

        assert_eq!(exit, Exit::Code(0));
        assert_same_text(n, &out, format!("run {n}\n").as_bytes());
    }
}

/// A task with `logs` shows its file from the run's own start, not what was in it before, and the
/// marker line is never shown.
#[skuld::test]
fn run_streams_the_logs_file(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("task.log");
    fs::write(&log, "old line\n").expect("seed the log");
    let mgr = Systemd::new();
    mgr.install(
        &with_logs(task(&id, sh("echo one; echo two >&2; exit 2"), None), &log),
        false,
    )
    .expect("install");

    let (exit, out) = run_task(&mgr, &task_id);

    assert_eq!(exit, Exit::Code(2));
    assert_eq!(String::from_utf8_lossy(&out), "one\ntwo\n");
    let file = fs::read_to_string(&log).expect("read the log");
    assert!(file.starts_with("old line\n"), "{file}");
    assert!(file.contains("goetia-run "), "the file holds the run's marker: {file}");
}

/// Run after run in a `logs` file, each shows only its own lines: the marker of the next run ends
/// the one before.
#[skuld::test]
fn back_to_back_runs_show_only_their_own_lines_in_the_logs_file(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("task.log");
    let mgr = Systemd::new();
    mgr.install(&with_logs(task(&id, counting(dir.path()), None), &log), false)
        .expect("install");

    for n in 1..=20 {
        let (exit, out) = run_task(&mgr, &task_id);

        assert_eq!(exit, Exit::Code(0));
        assert_same_text(n, &out, format!("run {n}\n").as_bytes());
    }
}

/// A task that runs as an account of a regular uid (>= 1000) shows its output on a host that keeps a
/// journal and splits it by uid, through `goetia daemon run`: journald stores such a unit's lines in the
/// account's user journal, which a read of the system journal alone would not find. The test checks
/// that the lines are where it says, so that it exercises the split. The storage setting is the
/// fixture's and goes back with the drop-in.
#[cfg(feature = "cli")]
#[skuld::test(labels = [JOURNALD_CONFIG], serial = JOURNALD_CONFIG)]
fn run_of_a_task_as_a_regular_uid_shows_its_output_on_persistent_storage(#[fixture(systemd_group)] _group: &Group) {
    let _journald = JournaldConf::set("Storage=persistent\n");
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let account = AccountGuard::new(&[]);
    let uid: u32 = cmd::run("id", &["-u", &account.name])
        .expect_ok()
        .stdout
        .trim()
        .parse()
        .expect("a uid");
    assert!(uid >= 1000, "{} has uid {uid}, which is a system uid", account.name);
    let DaemonSpec::Task(spec) = task(&id, sh("echo one; echo two >&2; exit 2"), None) else {
        unreachable!("`task` builds a task");
    };
    let mut fields = spec.into_fields();
    fields.common.user = User::Name(account.name.clone());
    let mgr = Systemd::new();
    mgr.install(&TaskSpec::new(fields).expect("a task as an account").into(), false)
        .expect("install");

    let args = goetia::cli::run::Args { id: id.clone() };
    let get_manager = || -> goetia::Result<Box<dyn ServiceManager>> { Ok(Box::new(Systemd::new())) };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    // Truthful, not a stub: the group's elevation check is this test's own precondition.
    let code = goetia::cli::run::run(&args, &get_manager, &|| true, &mut out, &mut err);

    assert_eq!(code, ExitCode::Run(2), "stderr:\n{}", String::from_utf8_lossy(&err));
    assert_eq!(String::from_utf8_lossy(&out), "one\ntwo\n");
    let unit = format!("_SYSTEMD_UNIT={}", unit_of(&id));
    let lines = |system: bool| {
        let mut args = vec!["-a", "-o", "json", "--no-pager", unit.as_str(), "_TRANSPORT=stdout"];
        if system {
            args.push("--system");
        }
        cmd::run("journalctl", &args).expect_ok().stdout.lines().count()
    };
    assert_eq!(lines(true), 0, "the account's lines are not in the system journal");
    assert_eq!(
        lines(false),
        3,
        "the marker and the two lines are in the account's own journal"
    );
}

/// A run whose marker journald dropped shows the note and still returns the run's exit. Journald
/// allows a unit 200 messages per hour here (its limit is `RateLimitBurst` scaled up by the disk's free
/// space); the first run's 50000 lines use that up, so the second run's marker is dropped. Journald's
/// limit on the manager's own entries is a separate one, which a few entries a run do not reach.
#[skuld::test(labels = [JOURNALD_CONFIG], serial = JOURNALD_CONFIG)]
fn a_dropped_marker_is_noted_and_the_runs_exit_is_still_reported(#[fixture(systemd_group)] _group: &Group) {
    let _journald = JournaldConf::set(
        "RateLimitIntervalSec=1h
RateLimitBurst=200
",
    );
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    mgr.install(
        &task(
            &id,
            vec!["/usr/bin/seq".to_string(), "1".to_string(), "50000".to_string()],
            None,
        ),
        false,
    )
    .expect("install");
    let (exit, _) = run_task(&mgr, &task_id);
    assert_eq!(exit, Exit::Code(0));

    let (exit, out) = run_task(&mgr, &task_id);

    assert_eq!(exit, Exit::Code(0));
    let out = String::from_utf8_lossy(&out);
    assert!(
        out.starts_with("note: the marker line of this run is not in the journal") && out.lines().count() == 1,
        "{out}"
    );
}

// What the implementation assumes of systemd and journalctl ===========================================================

/// Measured, not assumed:
/// - a run's marker line is in the journal after its own Starting entry;
/// - an `INVOCATION_ID` is 32 lowercase hex digits, and the marker names the Starting entry's;
/// - `--after-cursor` returns the entries after one and not that one;
/// - once `run` has returned, none of its `journalctl` children is left, reaped or not.
#[skuld::test]
fn a_runs_marker_follows_its_starting_entry_and_no_journalctl_is_left(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    mgr.install(&task(&id, sh("echo one; echo two"), None), false)
        .expect("install");

    let (exit, out) = run_task(&mgr, &task_id);

    assert_eq!(exit, Exit::Code(0));
    assert_eq!(String::from_utf8_lossy(&out), "one\ntwo\n");
    assert_eq!(journalctl_children(), Vec::<u32>::new(), "run left a journalctl behind");

    let unit = unit_of(&id);
    let (by_manager, by_unit) = (format!("UNIT={unit}"), format!("_SYSTEMD_UNIT={unit}"));
    // Both scopes in one query, so the output's, with the manager's `_PID=1` in its own half:
    // `manager_entries` refuses a `+`, so this query cannot use it.
    let entries = output_entries(&[
        "--system",
        by_manager.as_str(),
        FROM_PID_1,
        "+",
        by_unit.as_str(),
        "_TRANSPORT=stdout",
    ]);
    let starting = entries
        .iter()
        .position(|entry| field(entry, "MESSAGE_ID") == Some(STARTING))
        .expect("a Starting entry");
    let invocation = field(&entries[starting], "INVOCATION_ID").expect("an invocation");
    assert!(
        invocation.len() == 32
            && invocation
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "`{invocation}` is not 32 lowercase hex digits"
    );
    let marker = format!("goetia-run {invocation}");
    let at = entries
        .iter()
        .position(|entry| field(entry, "MESSAGE") == Some(marker.as_str()))
        .expect("the marker line is in the journal");
    assert!(
        at > starting,
        "the marker (entry {at}) is before the Starting entry ({starting})"
    );

    let after = format!("--after-cursor={}", field(&entries[at], "__CURSOR").expect("a cursor"));
    let later = output_entries(&[after.as_str(), by_unit.as_str(), "_TRANSPORT=stdout"]);
    let lines: Vec<_> = later.iter().filter_map(|entry| field(entry, "MESSAGE")).collect();
    assert_eq!(lines, ["one", "two"]);
}

/// A local account with no home and no login, removed on drop.
#[cfg(feature = "cli")]
struct AccountGuard {
    name: String,
}

#[cfg(feature = "cli")]
impl AccountGuard {
    /// Creates an account that is in `groups` besides the default one.
    fn new(groups: &[&str]) -> AccountGuard {
        let guard = AccountGuard {
            name: support::random_test_id(),
        };
        let groups = groups.join(",");
        let mut args = vec!["--no-create-home", "--no-user-group", "--shell", "/usr/sbin/nologin"];
        if !groups.is_empty() {
            args.extend(["--groups", &groups]);
        }
        args.push(&guard.name);
        cmd::run("useradd", &args).expect_ok();
        guard
    }
}

#[cfg(feature = "cli")]
impl Drop for AccountGuard {
    fn drop(&mut self) {
        warn_left_behind(cmd::run_cleanup("userdel", &[&[&self.name]], &[6]));
    }
}

/// An account that may not read the system journal gets an error for a task's status, not a status
/// that says the task never ran: even with a user journal of its own, which `journalctl` without
/// `--system` would open and answer from with nothing. (The raw `journalctl` facts are in the
/// knowledge base.) A service's status needs no journal.
#[cfg(feature = "cli")]
#[skuld::test]
fn status_of_a_task_for_an_account_that_cannot_read_the_system_journal_is_the_error(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mgr = Systemd::new();
    mgr.install(&exiting(&id, 0), false).expect("install");
    mgr.start(&task_id, Budget::DEFAULT).expect("start");
    status_with_result(&mgr, &task_id);
    let service = support::random_test_id();
    let _service_guard = ServiceGuard::new(&service);
    mgr.install(&crate::linux::mk(&service), false)
        .expect("install a service");

    let account = AccountGuard::new(&[]);
    cmd::run(
        "runuser",
        &[
            "-u",
            &account.name,
            "--",
            "systemd-cat",
            "-t",
            "goetia-test",
            "echo",
            "its own line",
        ],
    )
    .expect_ok();
    cmd::run("journalctl", &["--sync"]).expect_ok();

    let output = crate::linux::run_as(&account.name, &["daemon", "status", &id]);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let context = format!(
        "stdout:
{stdout}
stderr:
{stderr}"
    );
    assert_ne!(output.status.code(), Some(0), "{context}");
    assert!(
        stderr.contains("No journal files were opened due to insufficient permissions"),
        "{context}"
    );
    assert!(
        stderr.contains("run as root or a member of `systemd-journal`"),
        "{context}"
    );
    assert!(!stdout.contains("idle"), "a status was printed: {context}");

    let output = crate::linux::run_as(&account.name, &["daemon", "status", &service]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A journal directory the account may not list does not stop `status`: its `journalctl` would read no
/// file there either.
#[cfg(feature = "cli")]
#[skuld::test]
fn status_of_a_task_is_read_past_a_journal_directory_the_account_may_not_list(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let mgr = Systemd::new();
    mgr.install(&exiting(&id, 3), false).expect("install");
    mgr.start(&id_of(&id), Budget::DEFAULT).expect("start");
    status_with_result(&mgr, &id_of(&id));
    let account = AccountGuard::new(&["systemd-journal"]);

    // Volatile storage's directory, which journald removes once it keeps its files in persistent storage.
    let volatile = Path::new("/run/log/journal");
    let _volatile = create_root(volatile);
    let unlistable = volatile.join(format!("{:032x}", rand::random::<u128>()));
    let _unlistable = DirGuard::new(unlistable.clone());
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&unlistable)
        .expect("a directory in the journal's");
    let listing = cmd::run(
        "runuser",
        &["-u", &account.name, "--", "ls", unlistable.to_str().expect("utf-8")],
    );
    assert!(!listing.ok(), "the account may list the directory: {listing}");

    let status = |account: &str| {
        let output = crate::linux::run_as(account, &["daemon", "status", "--json", &id]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "status as {account}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("the report is JSON");
        let daemon = &report["daemons"][0];
        (daemon["last-result"].clone(), daemon["last-run"].clone())
    };
    let (last_result, last_run) = status(&account.name);
    assert_eq!(last_result, serde_json::json!({"code": 3}));
    assert!(last_run.is_string(), "no last run: {last_run}");
    assert_eq!((last_result, last_run), status("root"));
}

/// A name that appears in either of journald's directories while the real `journalctl` opens its files has
/// goetia ask again, for a follower as for a read that ends, and the answers are still right. Not every
/// query is counted: one whose follower is stopped first is asked once.
#[cfg(feature = "cli")]
#[skuld::test(labels = [JOURNALD_CONFIG], serial = JOURNALD_CONFIG)]
fn a_journal_file_that_appears_during_a_read_has_it_asked_again(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    Systemd::new()
        .install(&task(&id, sh("echo one; echo two; exit 3"), None), false)
        .expect("install");

    for root in ["/run/log/journal", "/var/log/journal"] {
        let root = Path::new(root);
        let _root = create_root(root);
        // No machine id, so `journalctl` itself passes it by.
        let below = root.join(support::random_test_id());
        let _below = DirGuard::new(below.clone());
        fs::create_dir(&below).expect("a directory in the journal's");
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("log");
        // A new name for the first call of each query.
        let before = format!(
            "grep -Fxq -e \"$*\" '{}' 2>/dev/null || : > '{}'/$$.journal",
            log.display(),
            below.display()
        );
        let goetia = |args: &[&str]| {
            crate::linux::goetia_logging(dir.path(), "journalctl", &before, args)
                .output()
                .expect("spawn goetia")
        };

        let run = goetia(&["daemon", "run", &id]);
        let status = goetia(&["daemon", "status", "--json", &id]);

        let context = format!("{}: {}", root.display(), String::from_utf8_lossy(&run.stderr));
        assert_eq!(run.status.code(), Some(3), "{context}");
        assert_eq!(String::from_utf8_lossy(&run.stdout), "one\ntwo\n", "{context}");
        let report: serde_json::Value = serde_json::from_slice(&status.stdout).expect("the report is JSON");
        assert_eq!(
            report["daemons"][0]["last-result"],
            serde_json::json!({"code": 3}),
            "{}",
            root.display()
        );
        let log = fs::read_to_string(&log).expect("read the log");
        let follows = |query: &str| query.contains(" -f ");
        let asked = |of: &dyn Fn(&str) -> bool| log.lines().filter(|query| of(query)).count();
        for (what, times) in [
            ("where the journal ends", asked(&|query| query.ends_with(" -n 1"))),
            (
                "the run's exit",
                asked(&|query| follows(query) && query.contains(" INVOCATION_ID=")),
            ),
            (
                "the rest of the output",
                asked(&|query| !follows(query) && query.ends_with(" _TRANSPORT=stdout")),
            ),
            ("status", asked(&|query| query.contains(" -r "))),
        ] {
            assert!(times >= 2, "{}: {what}: asked {times} times:\n{log}", root.display());
        }
    }
}

/// A rotation during a run neither loses, repeats nor reorders a line of its output. The program waits after
/// the first line and again after the third, so what it prints behind the rotation is shown while it runs.
#[cfg(feature = "cli")]
#[skuld::test(labels = [JOURNALD_CONFIG], serial = JOURNALD_CONFIG)]
fn a_run_shown_across_a_rotation_has_each_line_once_and_in_order(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    let hold = dir.path().join("hold");
    mkfifo(&hold);
    let script = format!(
        "echo one; read line < '{hold}'; echo two; echo three; read line < '{hold}'; echo four; exit 3",
        hold = hold.display()
    );
    Systemd::new()
        .install(&task(&id, sh(&script), None), false)
        .expect("install");
    // Returns once the program waits.
    let release = || drop(fs::OpenOptions::new().write(true).open(&hold).expect("open the hold"));

    let mut goetia = ChildGuard(
        crate::linux::goetia_logging(dir.path(), "journalctl", "", &["daemon", "run", &id])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn goetia"),
    );
    let mut shown = BufReader::new(goetia.0.stdout.take().expect("goetia's stdout")).lines();
    let mut next = || shown.next().expect("goetia ended early").expect("read goetia's stdout");
    assert_eq!(next(), "one");
    cmd::run("journalctl", &["--rotate"]).expect_ok();
    release();
    assert_eq!([next(), next()], ["two", "three"]);
    release();

    let rest: Vec<String> = shown.map(|line| line.expect("read goetia's stdout")).collect();
    assert_eq!(rest, ["four"]);
    assert_eq!(goetia.0.wait().expect("wait for goetia").code(), Some(3));
    let log = fs::read_to_string(dir.path().join("log")).expect("read the log");
    let follows = log
        .lines()
        .filter(|query| query.contains(" -f ") && query.ends_with(" _TRANSPORT=stdout"))
        .count();
    assert!(follows >= 2, "the output was followed {follows} times:\n{log}");
}

// An uninstall leaves no failed unit listed ===========================================================================

/// Asserts that systemd lists no unit of `id`, and counts none failed (which would make the system `degraded`).
pub(crate) fn assert_nothing_listed_of(id: &str, context: &str) {
    let listed = crate::leave::list_units(id);
    assert!(!listed.stdout.contains(id), "{context}: still listed: {listed}");
    let failed = cmd::run("systemctl", &["list-units", "--failed", "--plain", "--no-legend"]);
    assert!(!failed.stdout.contains(id), "{context}: still counted failed: {failed}");
}

/// A task whose program dies of SIGTERM on the stop the uninstall sends ends `failed`, and its file is then gone
/// with the unit still in systemd's memory: the uninstall clears it, so nothing is listed and the system is not
/// `degraded` by it.
#[skuld::test]
fn a_task_whose_program_dies_of_the_uninstalls_stop_is_not_left_listed_failed(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let task_id = id_of(&id);
    let mut held = Held::new();
    let mgr = Systemd::new();
    mgr.install(&task(&id, held.command.clone(), None), false)
        .expect("install");
    mgr.start(&task_id, Budget::DEFAULT).expect("start");
    held.wait_started();

    mgr.uninstall(&task_id, RunInFlight::Stop).expect("uninstall");

    assert_nothing_listed_of(&id, "the run was ended by the stop");
}

/// A task whose last run had failed before the uninstall is cleared too, with a stop and with `--no-stop`, a timer
/// beside it included.
#[skuld::test]
fn a_task_that_had_failed_before_the_uninstall_is_not_left_listed_failed(#[fixture(systemd_group)] _group: &Group) {
    for in_flight in [RunInFlight::Stop, RunInFlight::Leave] {
        let id = support::random_test_id();
        let _guard = ServiceGuard::new(&id);
        let spec = exiting(&id, 3);
        let task_id = spec.common().id.clone();
        let mgr = Systemd::new();
        mgr.install(&spec, false).expect("install");
        mgr.enable(&task_id).expect("enable");
        // `systemctl start` of a oneshot returns when its program has exited, so this waits on the run.
        let run = cmd::run("systemctl", &["start", &format!("{id}.service")]);
        assert!(!run.ok(), "the run exits 3, which fails the start: {run}");
        let [state] = show_properties(&unit_of(&id), ["ActiveState"]);
        assert_eq!(
            state, "failed",
            "the precondition: the unit failed before the uninstall"
        );

        mgr.uninstall(&task_id, in_flight).expect("uninstall");

        assert_nothing_listed_of(&id, &format!("{in_flight:?}"));
    }
}
