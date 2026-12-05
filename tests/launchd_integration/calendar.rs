//! A calendar timer against what launchd itself registered for it. UserEventAgent logs, for every
//! `StartCalendarInterval` entry it arms, a `Registered` line with the entry's next fire, so the earliest of
//! them is the timer's next fire, and `next_run` (which goetia computes, as launchd reports none) must be it.
//!
//! The lines are read from the log's store with `log show`, not from a live `log stream`: a stream drops
//! lines that come faster than it delivers them, and a wait for a dropped line never ends. The store is read
//! again until it holds a line for every entry, with no cap: the suite's watchdog is its bound.

use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime};

use goetia::backend::launchd::manager::Launchd;
use goetia::manager::ServiceManager as _;
use goetia::testing::{system_zone, task};
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;

use crate::launchd::{Guard, print_field, print_job};
use crate::support::tasks::{id_of, sh, task_status};
use crate::support::{self, Group, cmd, launchd_group};

/// TEMPORARY measurement for fix/launchd-calendar-hang: one read of the `Registered` lines of the job `label`
/// logged since `after`, by entry, each with its last line's fire, read in `zone`.
fn registered(label: &str, zone: &TimeZone, after: SystemTime) -> BTreeMap<String, SystemTime> {
    let prefix = format!("Registered StartCalendarInterval: {label}.");
    let predicate = format!("eventMessage CONTAINS \"{prefix}\"");
    // Whole seconds, rounded down: `--start` takes no fraction.
    let start = Timestamp::try_from(after)
        .expect("a clock reading jiff can hold")
        .to_zoned(TimeZone::UTC)
        .strftime("%Y-%m-%d %H:%M:%S%z")
        .to_string();
    let shown = cmd::run(
        "log",
        &[
            "show",
            "--style",
            "compact",
            "--start",
            &start,
            "--predicate",
            &predicate,
        ],
    )
    .expect_ok();
    let mut fires = BTreeMap::new();
    for line in shown.stdout.lines() {
        let Some((_, rest)) = line.split_once(prefix.as_str()) else {
            continue;
        };
        let (entry, date) = rest
            .split_once(": ")
            .unwrap_or_else(|| panic!("a `Registered` line with no date: {line}"));
        fires.insert(entry.to_string(), fire_of(date, zone, after));
    }
    fires
}

/// TEMPORARY: reads the store until it has `count` entries of `label` since `after`, or `HUNG` has passed.
fn registered_within(
    label: &str,
    count: usize,
    zone: &TimeZone,
    after: SystemTime,
) -> (BTreeMap<String, SystemTime>, Duration) {
    let began = Instant::now();
    loop {
        let fires = registered(label, zone, after);
        if fires.len() >= count || began.elapsed() >= HUNG {
            return (fires, began.elapsed());
        }
    }
}

const HUNG: Duration = Duration::from_secs(30);

/// The instant of a date as UserEventAgent writes it:
/// `Monday, January 4, 2027 at 9:00:00 AM Greenwich Mean Time`, where a narrow no-break space (U+202F)
/// stands before `AM` or `PM`. The zone's name is not read: `zone`, the machine's zone as goetia reads it,
/// turns the fields into an instant.
///
/// A time the zone repeats (the clocks go back) is two instants, and the text does not say which. The fire is
/// the first of them that is after `after`, the clock read before launchd was told to register: launchd
/// registers the first instant after its own clock.
fn fire_of(date: &str, zone: &TimeZone, after: SystemTime) -> SystemTime {
    let text = date.replace('\u{202f}', " ");
    // The words up to `AM` or `PM`; what follows is the zone's name.
    let words: Vec<&str> = text.split_whitespace().collect();
    let end = words
        .iter()
        .position(|word| matches!(*word, "AM" | "PM"))
        .unwrap_or_else(|| panic!("a date with no AM or PM: {date:?}"));
    let local = words[..=end].join(" ");
    let civil = DateTime::strptime("%A, %B %d, %Y at %I:%M:%S %p", &local)
        .unwrap_or_else(|e| panic!("a date this test cannot read: {date:?}: {e}"));

    let ambiguous = zone.to_ambiguous_timestamp(civil);
    [ambiguous.earlier(), ambiguous.later()]
        .into_iter()
        .map(|instant| SystemTime::from(instant.unwrap_or_else(|e| panic!("{date:?} is not an instant: {e}"))))
        .find(|&instant| instant > after)
        .unwrap_or_else(|| panic!("{date:?} is not after the clock read before launchd registered it"))
}

/// TEMPORARY measurement for fix/launchd-calendar-hang. A timer of 180 entries (four minutes, nine hours,
/// five weekdays) whose first fire is two to three minutes away. Measures, with and without UserEventAgent
/// registering the entries: whether the job runs at the first fire (by its own output), and whether
/// `disable` then `enable` makes UserEventAgent register them.
#[skuld::test]
fn next_run_is_the_earliest_fire_launchd_registered(#[fixture(launchd_group)] _group: &Group) {
    let id = support::random_test_id();
    let task_id = id_of(&id);
    let timer = format!("{id}@timer");
    let mgr = Launchd::new();
    let zone = system_zone().expect("the system time zone");

    let first = Timestamp::from_second((Timestamp::now().as_second() + 120) / 60 * 60 + 60).expect("a time");
    let local = first.to_zoned(zone.clone());
    let list = |base: i32, step: i32, n: i32, modulo: i32| {
        (0..n)
            .map(|k| ((base + step * k) % modulo).to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    let schedule = format!(
        "{} {} * * {}",
        list(i32::from(local.minute()), 15, 4, 60),
        list(i32::from(local.hour()), 1, 9, 24),
        list(i32::from(local.weekday().to_sunday_zero_offset()), 1, 5, 7),
    );
    let fire = SystemTime::from(first);
    let dir = tempfile::tempdir().expect("tempdir");
    let ran = dir.path().join("ran");
    let _guard = Guard::install(
        &mgr,
        &task(
            &id,
            sh(&format!("date +%s >> '{}'; exec /bin/sleep 300", ran.display())),
            Some(&schedule),
        ),
    );

    let before = SystemTime::now();
    mgr.enable(&task_id).expect("enable");
    let listed = print_job(&timer).stdout.matches("descriptor = ").count();
    assert_eq!(listed, 180, "`print` lists the entries of `{schedule}`");
    let (fires, took) = registered_within(&timer, listed, &zone, before);
    let hung = fires.len() < listed;
    let earliest = fires.values().min().copied();
    eprintln!(
        "MEASURE {timer} schedule `{schedule}`: registered {} of {listed} in {:.2}s, hung={hung}, earliest registered == first fire: {}",
        fires.len(),
        took.as_secs_f64(),
        earliest == Some(fire)
    );
    if !hung {
        let status = task_status(&mgr, &task_id);
        eprintln!("MEASURE {timer} next_run == earliest: {}", status.next_run == earliest);
    }

    // Fact 1. The failure bound: two minutes after the first fire.
    let bound = fire + Duration::from_secs(120);
    while !ran.exists() && SystemTime::now() < bound {
        std::thread::sleep(Duration::from_millis(500));
    }
    let output = std::fs::read_to_string(&ran).ok();
    let printed_timer = print_job(&timer).stdout;
    let printed_job = print_job(&id).stdout;
    let late = registered(&timer, &zone, before).len();
    let now = SystemTime::now();
    eprintln!(
        "MEASURE {timer} fire: ran={} output={output:?} first fire at {}s, checked at {:+.1}s from it; timer runs = {:?}, job runs = {:?}, store now {late} of {listed}",
        output.is_some(),
        first.as_second(),
        now.duration_since(fire)
            .map_or_else(|e| -e.duration().as_secs_f64(), |d| d.as_secs_f64()),
        print_field(&printed_timer, "runs = "),
        print_field(&printed_job, "runs = "),
    );

    // Fact 2.
    mgr.disable(&task_id).expect("disable");
    let again = SystemTime::now();
    mgr.enable(&task_id).expect("enable again");
    let (refires, retook) = registered_within(&timer, listed, &zone, again);
    eprintln!(
        "MEASURE {timer} re-enable: registered {} of {listed} in {:.2}s (hung before: {hung})",
        refires.len(),
        retook.as_secs_f64()
    );
    assert!(
        !hung,
        "MEASURE {timer}: UserEventAgent registered {} of {listed}",
        fires.len()
    );
}
