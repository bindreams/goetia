//! A calendar timer against what launchd itself registered for it. UserEventAgent logs, for every
//! `StartCalendarInterval` entry it arms, a `Registered` line with the entry's next fire, so the earliest of
//! them is the timer's next fire, and `next_run` (which goetia computes, as launchd reports none) must be it.
//!
//! The lines are read from the log's store with `log show`, not from a live `log stream`: a stream drops
//! lines that come faster than it delivers them, and a wait for a dropped line never ends. The store is read
//! again until it holds a line for every entry, with no cap: the suite's watchdog is its bound.

use std::collections::BTreeMap;
use std::time::SystemTime;

use goetia::backend::launchd::manager::Launchd;
use goetia::manager::ServiceManager as _;
use goetia::testing::{system_zone, task};
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;

use crate::launchd::{Guard, print_job};
use crate::support::cron_oracle::assert_next_run_strict;
use crate::support::tasks::{id_of, task_status};
use crate::support::{self, Group, cmd, launchd_group};

/// The next fire of each of the `count` entries of the job `label`, from the `Registered` lines logged since
/// `after`, read in `zone`. An entry registered twice (it fired meanwhile) has its last line's fire.
pub(crate) fn registered_fires(label: &str, count: usize, zone: &TimeZone, after: SystemTime) -> Vec<SystemTime> {
    let prefix = format!("Registered StartCalendarInterval: {label}.");
    let predicate = format!("eventMessage CONTAINS \"{prefix}\"");
    // Whole seconds, rounded down: `--start` takes no fraction.
    let start = Timestamp::try_from(after)
        .expect("a clock reading jiff can hold")
        .to_zoned(TimeZone::UTC)
        .strftime("%Y-%m-%d %H:%M:%S%z")
        .to_string();
    // TEMPORARY diagnostics for fix/launchd-calendar-hang.
    let began = std::time::Instant::now();
    let mut polls = 0u64;
    let mut dumped = false;
    loop {
        polls += 1;
        let loud = polls <= 3 || polls.is_multiple_of(25);
        if loud {
            eprintln!(
                "DIAG {label} poll {polls} begins at {:.1}s",
                began.elapsed().as_secs_f64()
            );
        }
        let shown = cmd::run(
            "log",
            &[
                "show",
                "--info",
                "--debug",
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
        assert!(
            fires.len() <= count,
            "more entries registered than `print` lists:\n{shown}"
        );
        if loud {
            eprintln!(
                "DIAG {label} poll {polls} ends at {:.1}s with {} entries",
                began.elapsed().as_secs_f64(),
                fires.len()
            );
        }
        if fires.len() == count {
            return fires.into_values().collect();
        }
        if !dumped && began.elapsed() >= std::time::Duration::from_secs(30) {
            dumped = true;
            crate::calendar_probe::diag_dump(label, &start, &fires.keys().cloned().collect());
        }
    }
}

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

/// `next_run` of a timer with 180 entries (nine hours, four minutes, five weekdays) is the earliest of the
/// next fires launchd registered for them. The lines awaited are as many as `print` lists entries.
#[skuld::test]
fn next_run_is_the_earliest_fire_launchd_registered(#[fixture(launchd_group)] _group: &Group) {
    const SCHEDULE: &str = "*/15 9-17 * * 1-5";
    let id = support::random_test_id();
    let task_id = id_of(&id);
    let timer = format!("{id}@timer");
    let mgr = Launchd::new();
    let _guard = Guard::install(
        &mgr,
        &task(&id, ["/bin/sleep", "300"].map(String::from).to_vec(), Some(SCHEDULE)),
    );
    let zone = system_zone().expect("the system time zone");

    let before = SystemTime::now();
    mgr.enable(&task_id).expect("enable");
    let listed = print_job(&timer).stdout.matches("descriptor = ").count();
    assert_eq!(listed, 180, "`print` lists the entries of `{SCHEDULE}`");
    let fires = registered_fires(&timer, listed, &zone, before);
    let earliest = *fires.iter().min().expect("a fire");
    let status = task_status(&mgr, &task_id);
    let after = SystemTime::now();

    // launchd armed the entries before `status` read the clock. When its earliest fire is still ahead at
    // the end, no fire time lay between the two reads, so goetia's answer is that fire. When it is not, a
    // fire time passed between them, and `next_run` is the next one after the one that passed.
    if earliest > after {
        assert_eq!(status.next_run, Some(earliest), "{status:?}");
    } else {
        assert_next_run_strict(&status, SCHEDULE, &task_id, before, after);
    }
}
