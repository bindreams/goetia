//! Unit tests for `manager.rs`'s private items — the TOCTOU windows and the drop-in/stale
//! interaction that cannot be tested through the public [`crate::manager::ServiceManager`] trait
//! alone. Reaching some of these needs direct control over `raw_state`/`create_unit`/
//! `quarantine_if_still_ours`, with a foreign write injected between classification and write —
//! something no interleaving of `install` calls alone can force deterministically.
//!
//! Most of these are elevated (they write real files under `/etc/systemd/system`), so they join
//! the `systemd_group` fixture of `crate::testing::groups`.

use std::sync::atomic::{AtomicBool, Ordering};

use super::discover::{RawState, raw_state};
use super::systemctl::systemctl_tests::{booted, gate_then};
use super::task::task_tests::{fragment, service_spec, task_spec, units_of};
use super::write::{CreateOutcome, ReplaceOutcome, create_unit, quarantine_if_still_ours, replace_unit_verified};
use super::*;
use crate::backend::Settle as _;
use crate::backend::client::fake::{Entry, Fake, exited, reply};
use crate::backend::{bounded, standby};
use crate::manager::ServiceManager as _;
use crate::manager::conformance::fresh_id;
use crate::spec::{DaemonSpec, Protocol, ServiceFields, ServiceSpec};
use crate::testing::base_fields;

use crate::backend::created_dirs::created_dirs_tests::{Layout, give_to_a_stranger};
use crate::testing::cleanup::{FileGuard, remove_or_warn};
use crate::testing::elevation::ELEVATED;
use crate::testing::groups::{Group, root_dirs, systemd_group};

/// On drop, removes every quarantine file of either unit of `id` the test's scenario left behind.
/// Production deliberately leaves one on an unrecoverable double-race so a human can find it, and a
/// failed assertion can strand the backup of a test that restores it. Register it before the call
/// that can create one.
pub(super) struct QuarantineSweep(String);

impl QuarantineSweep {
    pub(super) fn new(id: &str) -> Self {
        Self(id.to_string())
    }
}

impl Drop for QuarantineSweep {
    fn drop(&mut self) {
        let entries = match std::fs::read_dir(UNIT_DIR) {
            Ok(entries) => entries,
            Err(e) => {
                eprintln!(
                    "warning: left behind: list {UNIT_DIR} for the quarantine files of {}: {e}",
                    self.0
                );
                return;
            }
        };
        let prefixes = UnitKind::ALL.map(|kind| format!(".{}.goetia-quarantine", unit_name(&self.0, kind)));
        for entry in entries {
            match entry {
                Ok(entry)
                    if prefixes
                        .iter()
                        .any(|prefix| entry.file_name().to_string_lossy().starts_with(prefix)) =>
                {
                    remove_or_warn(&entry.path(), false);
                }
                Ok(_) => {}
                Err(e) => eprintln!(
                    "warning: left behind: read {UNIT_DIR} for the quarantine files of {}: {e}",
                    self.0
                ),
            }
        }
    }
}

/// A manager over `fake`, on a booted host: nothing here runs a real `systemctl`.
fn over(fake: Fake) -> Systemd {
    Systemd::with(Systemctl::new(Box::new(fake), booted))
}

/// Tells a racer thread to stop when dropped, so a panic in the call it races (the fake refusing an
/// unstated call) ends the scope instead of leaving the racer looping.
struct StopRacer<'a>(&'a AtomicBool);

impl Drop for StopRacer<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn mk(id: &str) -> DaemonSpec {
    ServiceSpec::new(ServiceFields {
        protocol: Protocol::Plain,
        ..base_fields(id, vec!["/bin/true".to_string()])
    })
    .map(DaemonSpec::from)
    .unwrap()
}

// create_unit: a create never clobbers ================================================================================

#[skuld::test]
fn create_does_not_clobber_a_unit_that_appears_after_classification(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let path = unit_path(&id, UnitKind::Service);
    let _cleanup = FileGuard::new(path.clone());

    // "Classification" (what `install`'s `read` does) sees nothing here yet.
    assert!(matches!(raw_state(&id).expect("raw_state"), RawState::Absent));

    // Something else — a package postinst, or a concurrent invocation — drops a foreign unit into
    // exactly the window `install`'s classify-then-write sequence leaves open.
    let foreign_text = "[Unit]\nDescription=not goetia, appeared mid-race\n";
    std::fs::write(&path, foreign_text).expect("write foreign unit");

    // `create_unit` must detect this rather than clobber it: a plain `rename(2)` would
    // unconditionally replace whatever is now at `path`, destroying a file the classification step
    // never saw.
    let outcome = create_unit(&id, UnitKind::Service, "[Unit]\nDescription=goetia\n").expect("create_unit");
    assert!(
        matches!(outcome, CreateOutcome::Raced),
        "create_unit must report the race, not clobber it"
    );

    let on_disk = std::fs::read_to_string(&path).expect("read back");
    assert_eq!(
        on_disk, foreign_text,
        "the foreign file must survive create_unit untouched"
    );
}

// quarantine_if_still_ours: an update never clobbers ==================================================================

#[skuld::test]
fn quarantine_detects_a_swap_that_happened_after_classification(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let path = unit_path(&id, UnitKind::Service);
    let _cleanup = FileGuard::new(path.clone());
    let _sweep = QuarantineSweep::new(&id);

    let original_text = "[Unit]\nDescription=goetia original\n";
    std::fs::write(&path, original_text).expect("write original");

    // Something replaces the exact file that was classified, before `replace_unit_verified` would
    // have written to it.
    std::fs::remove_file(&path).expect("remove original");
    let swapped_text = "[Unit]\nDescription=swapped in after classification\n";
    std::fs::write(&path, swapped_text).expect("write swapped-in file");

    let result = quarantine_if_still_ours(&id, UnitKind::Service, original_text).expect("quarantine_if_still_ours");
    assert!(
        result.is_none(),
        "a swapped-in file must be reported as a race, not quarantined"
    );

    let on_disk = std::fs::read_to_string(&path).expect("read back");
    assert_eq!(on_disk, swapped_text, "the swapped-in file must survive untouched");
}

#[skuld::test]
fn quarantine_succeeds_when_nothing_raced(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let path = unit_path(&id, UnitKind::Service);
    let _cleanup = FileGuard::new(path.clone());
    let _sweep = QuarantineSweep::new(&id);

    let text = "[Unit]\nDescription=goetia unraced\n";
    std::fs::write(&path, text).expect("write");

    let backup = quarantine_if_still_ours(&id, UnitKind::Service, text)
        .expect("quarantine_if_still_ours")
        .expect("nothing raced, so the file must be quarantined");
    assert!(!path.exists(), "the original name must be free while quarantined");
    let quarantined_text = std::fs::read_to_string(&backup).expect("read quarantined file");
    assert_eq!(quarantined_text, text);

    // Restore the backup: part of what this checks, and `FileGuard` only knows `path`.
    std::fs::rename(&backup, &path).expect("restore for cleanup");
}

// install(): the Raced retry loop end-to-end ==========================================================================

/// Closes the one thing the primitive-level tests above cannot: that `Systemd::install`'s own
/// `CreateOutcome::Raced => continue` loop (not `create_unit` in isolation) turns a detected race
/// into the right final `Outcome` for the caller, rather than looping forever, discarding the race,
/// or mis-classifying the post-race state. Real OS threads racing real filesystem calls, gated only
/// by a shared flag `install` itself flips when it returns — no sleep, no fixed iteration count, no
/// timeout: whichever side reaches the target path first, the assertions below hold for both
/// possible legitimate outcomes, so this cannot flake even on a run where the race is never actually
/// hit (repeated CI runs across many changes are what gives the race a chance to land at least once).
/// The racer thread is explicitly joined before any assertion reads the file: `done` only tells it to
/// stop looping, not that its in-flight attempt has finished — reading before the join is its own,
/// separate race. The racer uses `create_new` rather than a plain `write`, deliberately: a plain write
/// would truncate-then-write even after `install` has already committed its own content, clobbering a
/// legitimate `Create` result the racer arrived too late to actually contest — `create_new` only ever
/// succeeds once, against whichever of the two genuinely got to the empty path first, which is the
/// only interleaving a non-clobbering write is about.
#[skuld::test]
fn install_never_corrupts_state_when_something_races_the_first_create(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let path = unit_path(&id, UnitKind::Service);
    let _cleanup = FileGuard::new(path.clone());

    let done = AtomicBool::new(false);
    let foreign_text = "[Unit]\nDescription=raced in\n";
    let spec = mk(&id);

    std::thread::scope(|scope| {
        let racer = scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                use std::io::Write as _;
                if let Ok(mut f) = std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                    let _ = f.write_all(foreign_text.as_bytes());
                }
            }
        });

        // Every install asks the version gate's probes; only one that wrote asks `daemon-reload`, so a
        // raced one leaves that reply unused.
        let mgr = over(gate_then([reply(&["daemon-reload"], exited(0, "", ""))]));
        let stop = StopRacer(&done);
        let mut held = Backend::reserve(&mgr, &[Step::Install], Budget::Unbounded).expect("reserve");
        let outcome = flow::install(&mgr, &spec, false, &mut held);
        drop(stop);
        racer.join().expect("racer thread panicked");

        let outcome = outcome.expect("install must not error, only refuse or succeed");
        match outcome {
            Outcome::Create => {
                let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
                assert!(
                    on_disk.contains("X-Goetia"),
                    "install reported Create but on-disk content is not its own: {on_disk}"
                );
            }
            Outcome::RefuseForeign { .. } => {
                let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
                assert_eq!(
                    on_disk, foreign_text,
                    "the racer's file must survive install's refusal untouched"
                );
            }
            other => panic!("a raced install must Create or RefuseForeign, got {other:?}"),
        }
    });
}

// replace_unit_verified / quarantine_if_still_ours: the remaining race branches =======================================

/// The one non-clobber branch none of the other tests reach: a *third* file appearing at
/// `unit_path(id)` in the moment between `quarantine_if_still_ours` emptying it and
/// `replace_unit_verified`'s own write claiming it. Real threads racing real filesystem calls, same
/// join discipline as `install_never_corrupts_state_when_something_races_the_first_create`.
#[skuld::test]
fn replace_reports_raced_twice_rather_than_guessing_which_file_wins(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let path = unit_path(&id, UnitKind::Service);
    let _cleanup = FileGuard::new(path.clone());
    let _sweep = QuarantineSweep::new(&id);

    let original_text = "[Unit]\nDescription=goetia original\n";
    std::fs::write(&path, original_text).expect("write original");

    let done = AtomicBool::new(false);
    let intruder_text = "[Unit]\nDescription=raced in during replace\n";

    std::thread::scope(|scope| {
        let racer = scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                use std::io::Write as _;
                if let Ok(mut f) = std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                    let _ = f.write_all(intruder_text.as_bytes());
                }
            }
        });

        let result = replace_unit_verified(
            &id,
            UnitKind::Service,
            "[Unit]\nDescription=goetia replacement\n",
            original_text,
        );
        done.store(true, Ordering::Release);
        racer.join().expect("racer thread panicked");

        match result {
            Ok(ReplaceOutcome::Replaced) => {
                // The racer never got a chance to land between the quarantine and the write: a
                // completely ordinary `Replaced` is a legitimate outcome of this race, not a bug.
            }
            Ok(ReplaceOutcome::Raced) => panic!(
                "replace_unit_verified reported Raced, but nothing changed the fragment before its \
                 own quarantine step ran — that is `quarantine_if_still_ours`'s race, not this test's"
            ),
            Err(e) => {
                let message = e.to_string();
                assert!(matches!(e, Error::QuarantineStranded { .. }), "{e:?}");
                assert!(message.contains("quarantined"), "{message}");
                let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
                assert_eq!(
                    on_disk, intruder_text,
                    "the intruder's file must survive the reported race untouched"
                );
            }
        }
    });
}

/// `uninstall`'s own instance of the non-clobber race: the fragment can change between `read` and
/// the removal, since two full `systemctl` round-trips run in between. Unlike the `install` paths,
/// this needs no live daemon lifecycle, so it is exercised directly at the
/// `quarantine_if_still_ours` level rather than through a real `stop`/`disable` cycle.
#[skuld::test]
fn quarantine_used_by_uninstall_reports_a_race_instead_of_removing_the_wrong_file(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = fresh_id("systemd");
    let path = unit_path(&id, UnitKind::Service);
    let _cleanup = FileGuard::new(path.clone());
    let _sweep = QuarantineSweep::new(&id);

    let classified_text = "[Unit]\nDescription=goetia, as read saw it\n";
    std::fs::write(&path, classified_text).expect("write");

    // Something changes the fragment after `read` saw it, before
    // `uninstall` reaches its own `quarantine_if_still_ours` call.
    let changed_text = "[Unit]\nDescription=changed after classification\n";
    std::fs::write(&path, changed_text).expect("overwrite");

    let result = quarantine_if_still_ours(&id, UnitKind::Service, classified_text).expect("quarantine_if_still_ours");
    assert!(
        result.is_none(),
        "uninstall's removal must not proceed against a fragment that changed after classification"
    );
    let on_disk = std::fs::read_to_string(&path).expect("read back");
    assert_eq!(on_disk, changed_text, "the changed fragment must survive untouched");
}

// Enumeration: a scan that did not finish =============================================================================

/// A unit directory that will not open is reported, not propagated (see `flow::scan`): an `Err` here
/// reaches the CLI as `Kind::Unavailable` — exit `1` over an empty document, which is `list`
/// reporting a populated host as having nothing on it.
#[skuld::test]
fn a_unit_directory_that_cannot_be_opened_is_reported_not_propagated() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let blocking_file = tmp.path().join("not-a-directory");
    std::fs::write(&blocking_file, "").expect("write the blocking file");
    // `ENOTDIR`: not `NotFound`, and identical for root and everyone else — which is what makes it
    // the right probe in a binary CI runs elevated.
    let dir = blocking_file.join("system");

    let scan = scan_unit_dir(&dir);

    assert!(scan.units.is_empty(), "nothing was enumerated: {scan:?}");
    match &scan.incomplete {
        Some(Installed::Undetermined { name: None, reason }) => {
            let reason = reason.to_string();
            assert!(reason.contains("failed to read directory: "), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// The case that is deliberately *not* this one: an absent unit directory establishes that nothing
/// is installed. A determinate answer is reported as one — an empty listing on exit `0`, never an
/// `Err` that renders as "goetia could not answer".
#[skuld::test]
fn an_absent_unit_directory_is_an_empty_listing_not_a_failure() {
    let tmp = tempfile::tempdir().expect("tempdir");

    let scan = scan_unit_dir(&tmp.path().join("nowhere"));

    assert!(scan.units.is_empty(), "{scan:?}");
    assert!(
        scan.incomplete.is_none(),
        "an absent directory answers the question rather than leaving it open: {scan:?}"
    );
}

#[skuld::test]
fn a_pass_that_finishes_names_every_fragment_and_drop_in_and_nothing_else() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("kept.service"), "").expect("write the fragment");
    std::fs::write(tmp.path().join("ignored.conf"), "").expect("write the non-fragment");
    std::fs::create_dir(tmp.path().join("kept.service.d")).expect("create the drop-in directory");
    std::fs::write(tmp.path().join("kept.timer"), "").expect("write the timer");
    std::fs::create_dir(tmp.path().join("kept.timer.d")).expect("create the timer's drop-in directory");

    let scan = scan_unit_dir(tmp.path());

    assert_eq!(
        scan.units.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
        ["kept"],
        "{scan:?}"
    );
    assert_eq!(scan.timers, ["kept"], "{scan:?}");
    let mut dropins = scan.dropins.clone();
    dropins.sort();
    assert_eq!(
        dropins,
        ["kept", "kept"],
        "both kinds of drop-in directory name the id: {scan:?}"
    );
    assert!(
        scan.incomplete.is_none(),
        "a pass that finished has nothing to report: {scan:?}"
    );
}

/// The name is what the pass reports, and nothing about it is stat'd: a *regular file* named
/// `<id>.service.d` is the shape `read_dir` answers `ENOTDIR` for under every uid, root's included,
/// and it is precisely the id `list` used to drop. A pass that classified the name by type would
/// leave it out again at exactly the privilege level where the state is real.
#[skuld::test]
fn a_drop_in_name_that_is_not_a_directory_still_names_its_id() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("blocked.service.d"), "").expect("write the blocking file");

    let scan = scan_unit_dir(tmp.path());

    assert!(scan.units.is_empty(), "there is no fragment here: {scan:?}");
    assert_eq!(scan.dropins, ["blocked"], "{scan:?}");
}

// reserve =============================================================================================================

/// The announcement `systemctl --show-transaction` makes of the job it enqueued for `verb`.
fn job(verb: &str) -> Entry {
    reply(
        &[verb],
        exited(0, "", &format!("Enqueued anchor job 1 x.service/{verb}.\n")),
    )
}

/// Under a bounded budget `restart`'s legs each run one watched `systemctl`, and `reserve` makes
/// what every one of them needs before either sends anything: the threads each leg reads its
/// streams with come from the reservation it is handed, not from anywhere made later, and one
/// version gate serves both. A reservation holds no more than its steps watch.
#[skuld::test]
fn a_reserved_sequence_needs_nothing_made_later() {
    let fake = gate_then([job("stop"), job("start")]);
    let mgr = over(fake.clone());
    let mut held = Backend::reserve(&mgr, &[Step::Stop, Step::Start], Budget::DEFAULT).expect("reserve");
    let _no_thread = standby::test_hook::threads(0);
    let _no_file = bounded::test_hook::temp_files(0);

    mgr.systemctl
        .stop_impl("x", Budget::DEFAULT, Budget::DEFAULT.start(), &mut held)
        .expect("its threads were reserved");
    mgr.systemctl
        .start_impl("x", false, Budget::DEFAULT, Budget::DEFAULT.start(), &mut held)
        .expect("its threads were reserved");

    assert_eq!(
        bounded::test_hook::listeners_left(&held.draws),
        0,
        "it reserved more than it drew"
    );
    fake.assert_spent("the sequence");
    assert_eq!(
        fake.calls().len(),
        4,
        "the gate's pair of probes, then the two legs: {:?}",
        fake.calls()
    );
}

/// `install --enable --start` is one sequence over one reservation, so install, `enable` and `start`
/// share one pair of version probes: the gate is asked once for the three.
#[skuld::test]
fn install_enable_and_start_in_one_sequence_probe_the_gate_once(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _cleanup = FileGuard::new(unit_path(&id, UnitKind::Service));
    let spec = mk(&id);
    let fake = gate_then([
        reply(&["daemon-reload"], exited(0, "", "")),
        reply(&["enable"], exited(0, "", "")),
        job("start"),
    ]);
    let mgr = over(fake.clone());

    let mut sequence = mgr
        .prepare(&[Step::Install, Step::Start], Budget::DEFAULT)
        .expect("prepare");
    sequence.install(&spec, false).expect("install");
    sequence.enable(&spec.common().id).expect("enable");
    sequence.start(&spec.common().id, Budget::DEFAULT).expect("start");

    fake.assert_spent("the sequence");
    let probes = fake
        .calls()
        .iter()
        .filter(|call| call[0] == "--version" || call.contains(&"--property=Version".to_string()))
        .count();
    assert_eq!(probes, 2, "the gate's pair of probes ran once: {:?}", fake.calls());
}

/// A verb whose threads cannot be made is refused before it sends anything, as `Error::Reservation`:
/// the stated refusal for a host short of tasks. The reservation fails as a whole, so no leg of a
/// sequence goes out with the next one unable to follow.
#[skuld::test]
fn a_verb_short_of_threads_is_refused_before_it_sends_anything() {
    let fake = Fake::new([]);
    let mgr = over(fake.clone());
    for (steps, threads) in [
        (&[Step::Start][..], 0),
        (&[Step::Start], 1),
        (&[Step::Stop, Step::Start], 1),
        (&[Step::Stop, Step::Start], 3),
    ] {
        let _short = standby::test_hook::threads(threads);

        let e = Backend::reserve(&mgr, steps, Budget::DEFAULT)
            .err()
            .unwrap_or_else(|| panic!("{steps:?} with {threads} threads"));

        assert!(matches!(e, Error::Reservation { .. }), "{steps:?}: {e:?}");
        assert!(e.to_string().contains("so none was sent"), "{steps:?}: {e}");
        assert!(!e.is_indeterminate(), "{steps:?}: {e:?}");
    }
    assert!(fake.calls().is_empty(), "something was sent: {:?}", fake.calls());
}

/// A budget that does not wait, or never stops waiting, watches no `systemctl`, and neither do the
/// steps that run to completion, so nothing is made for them: a verb that makes no thread must not
/// be refused for want of one.
#[skuld::test]
fn a_step_that_watches_nothing_reserves_nothing() {
    let _no_thread = standby::test_hook::threads(0);
    let _no_file = bounded::test_hook::temp_files(0);
    for budget in [Budget::Immediate, Budget::Unbounded] {
        assert!(
            Backend::reserve(&over(Fake::new([])), &[Step::Stop, Step::Start], budget).is_ok(),
            "{budget:?}"
        );
    }
    for step in [Step::Install, Step::Uninstall, Step::Kill, Step::RequestStartAfterStop] {
        assert!(
            Backend::reserve(&over(Fake::new([])), &[step], Budget::DEFAULT).is_ok(),
            "{step:?}"
        );
    }
}

// unit_standing -------------------------------------------------------------------------------------------------------

/// Whether a failed install keeps its directories rests on this mapping: the service unit read back is
/// what was written (`Yes`), is not (`No`), or cannot be told (`Unknown`). A task's timer is not read.
#[skuld::test]
fn the_unit_read_back_is_what_was_written_or_is_not_or_cannot_be_told() {
    let id = crate::backend::Identity {
        user: "root".to_string(),
    };
    let service = ServiceSpec::new(base_fields("goetia-standing", vec!["/bin/true".to_string()]))
        .map(DaemonSpec::from)
        .unwrap();
    let service = generate::units(&service, &id).unwrap();
    let task = crate::testing::task("goetia-standing", vec!["/bin/true".to_string()], Some("30 3 * * *"));
    let task = generate::units(&task, &id).unwrap();
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("goetia-standing.service");

    // Yes: a service's unit, and a task's, whatever is beside it.
    for units in [&service, &task] {
        std::fs::write(&path, &units.service).unwrap();
        assert!(matches!(unit_standing(&path, &units.service), Standing::Yes));
    }

    // No: nothing there, another unit, a masked unit (a symlink, never read through).
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(unit_standing(&path, &service.service), Standing::No), "absent");
    std::fs::write(&path, &task.service).unwrap();
    assert!(
        matches!(unit_standing(&path, &service.service), Standing::No),
        "another unit"
    );
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("/dev/null", &path).unwrap();
    assert!(matches!(unit_standing(&path, &service.service), Standing::No), "masked");

    // Unknown: the read did not complete, here for a directory that is a file.
    let blocked = tmp.path().join("not-a-directory");
    std::fs::write(&blocked, "").unwrap();
    match unit_standing(&blocked.join("goetia-standing.service"), &service.service) {
        Standing::Unknown(reason) => assert!(reason.contains("could not read the unit"), "{reason}"),
        other => panic!("expected an unknown standing, got {other:?}"),
    }
}

// ensure_beside -------------------------------------------------------------------------------------------------------

/// An up-to-date install of `spec` over `fake`, as `flow::install` drives it: the gate is passed in
/// `begin_install`, then the hook runs on the same reservation.
fn up_to_date(fake: &Fake, spec: &DaemonSpec) -> Result<()> {
    up_to_date_in(fake, spec, &mut CreatedDirs::default())
}

/// [`up_to_date`] making the directories in `scope`, which a test roots where it may.
fn up_to_date_in(fake: &Fake, spec: &DaemonSpec, scope: &mut CreatedDirs) -> Result<()> {
    let mgr = over(fake.clone());
    let definition = units_of(spec);
    let mut held = Backend::reserve(&mgr, &[Step::Install], Budget::DEFAULT).expect("reserve");
    Backend::begin_install(
        &mgr,
        spec,
        &definition,
        || -> Result<bool> { panic!("an install that asks nothing read ahead") },
        &mut held,
    )
    .expect("begin");
    mgr.ensure_beside(spec, &definition, &fragment(spec), scope, &mut held)
}

/// What `systemctl show` says of a unit with `load_state` and `reload` (`NeedDaemonReload`).
fn shown(load_state: &str, reload: &str) -> Entry {
    reply(
        &["show"],
        exited(0, &format!("LoadState={load_state}\nNeedDaemonReload={reload}\n"), ""),
    )
}

fn reload_ok() -> Entry {
    reply(&["daemon-reload"], exited(0, "", ""))
}

/// The manager holds a unit goetia found on disk as it was loaded (`NeedDaemonReload=yes`), or has no
/// unit for a file that is there: an install that finds the definition up to date reloads, once, and reads
/// nothing after it. A unit it loads as it is on disk, or that the user masked, is left.
#[skuld::test]
fn an_up_to_date_install_reloads_for_a_unit_the_manager_cannot_run_as_written_and_for_no_other() {
    let spec = service_spec("x");
    for (load_state, reload, reloads) in [
        ("loaded", "yes", true),
        ("not-found", "no", true),
        ("error", "no", true),
        ("loaded", "no", false),
        ("masked", "no", false),
    ] {
        let mut script = vec![shown(load_state, reload)];
        script.extend(reloads.then(reload_ok));
        let fake = gate_then(script);

        up_to_date(&fake, &spec).unwrap_or_else(|e| panic!("{load_state} {reload}: {e}"));

        fake.assert_spent(&format!("{load_state} {reload}"));
        let calls = fake.calls();
        assert_eq!(
            calls.last().map(|call| call[0].as_str()),
            Some(if reloads { "daemon-reload" } else { "show" }),
            "{load_state} {reload}: {calls:?}"
        );
    }
}

/// A task's timer is read as well as its job: either one the manager cannot run as written is a reason to
/// reload, and a reload is made once for both.
#[skuld::test]
fn an_up_to_date_install_of_a_task_reads_its_timer_too() {
    let spec = task_spec("x", "/bin/a", Some("30 3 * * *"));
    let fake = gate_then([shown("loaded", "no"), shown("loaded", "yes"), reload_ok()]);

    up_to_date(&fake, &spec).expect("the timer is stale");

    fake.assert_spent("the job, the timer, one reload");
    let units: Vec<String> = fake
        .calls()
        .into_iter()
        .filter(|call| call[0] == "show" && call.contains(&"--".to_string()))
        .map(|call| call.last().unwrap().clone())
        .collect();
    assert_eq!(units, ["x.service", "x.timer"]);
}

/// A job the manager cannot run as written is reason enough: the timer is not read after the reload, and
/// the reload is not made twice.
#[skuld::test]
fn an_up_to_date_install_of_a_task_with_a_stale_job_reloads_once_and_does_not_read_its_timer() {
    let spec = task_spec("x", "/bin/a", Some("30 3 * * *"));
    let fake = gate_then([shown("loaded", "yes"), reload_ok()]);

    up_to_date(&fake, &spec).expect("the job is stale");

    fake.assert_spent("the job, one reload");
    let calls = fake.calls();
    let shown_units: Vec<&str> = calls
        .iter()
        .filter(|call| call[0] == "show" && call.contains(&"--".to_string()))
        .map(|call| call.last().unwrap().as_str())
        .collect();
    assert_eq!(shown_units, ["x.service"], "{calls:?}");
    assert_eq!(
        calls.last().map(|call| call[0].as_str()),
        Some("daemon-reload"),
        "{calls:?}"
    );
}

/// A reload that fails fails the install with what a write's failed reload says: the unit file is on
/// disk and systemd has not picked it up.
#[skuld::test]
fn a_failed_reload_fails_an_up_to_date_install_as_a_writes_failed_reload_does() {
    let fake = gate_then([
        shown("loaded", "yes"),
        reply(&["daemon-reload"], exited(1, "", "Access denied\n")),
    ]);

    let e = up_to_date(&fake, &service_spec("x")).expect_err("the reload fails");

    assert!(matches!(e, Error::Step { .. }), "{e:?}");
    let msg = e.report().to_string();
    assert!(msg.contains("the unit file for `x` is on disk"), "{msg}");
    assert!(msg.contains("Access denied"), "{msg}");
    fake.assert_spent("the reload");
}

/// `service_spec("x")` that runs in `cwd` and logs to `logs`.
fn in_dirs(cwd: &Path, logs: &Path) -> DaemonSpec {
    let mut fields = crate::testing::service_fields(service_spec("x"));
    fields.common.cwd = Some(cwd.to_path_buf());
    fields.common.logs = Some(logs.to_path_buf());
    DaemonSpec::from(ServiceSpec::new(fields).expect("a service"))
}

/// A `cwd` or a log directory that was deleted after the install is made again by the next install, as
/// the first one made it: a unit whose log directory is gone fails at start.
#[skuld::test(labels = [ELEVATED])]
fn an_up_to_date_install_makes_a_deleted_cwd_and_log_directory_again(#[fixture(root_dirs)] _root: &()) {
    let layout = Layout::new();
    let cwd = layout.system().join("work");
    let logs = layout.system().join("logs/out.log");
    let spec = in_dirs(&cwd, &logs);

    for round in ["first", "after a deletion"] {
        let fake = gate_then([shown("loaded", "no")]);
        let mut created = CreatedDirs::under(vec![layout.system()]);

        up_to_date_in(&fake, &spec, &mut created).unwrap_or_else(|e| panic!("{round}: {e}"));

        assert!(cwd.is_dir() && layout.system().join("logs").is_dir(), "{round}");
        created.settle(|| Standing::Yes);
        std::fs::remove_dir(&cwd).unwrap();
        std::fs::remove_dir(layout.system().join("logs")).unwrap();
    }
}

/// An install that finds the definition up to date judges the log directory as it is when `install`
/// runs: one an account other than root can change now is refused before the manager is asked anything.
#[skuld::test(labels = [ELEVATED])]
fn an_up_to_date_install_refuses_a_log_directory_another_user_can_change(#[fixture(root_dirs)] _root: &()) {
    let layout = Layout::new();
    let dir = layout.system().join("logs");
    std::fs::create_dir(&dir).unwrap();
    give_to_a_stranger(&dir);
    let spec = in_dirs(&layout.system().join("work"), &dir.join("out.log"));
    let fake = gate_then([]);

    let e = up_to_date_in(&fake, &spec, &mut CreatedDirs::under(vec![layout.system()]))
        .expect_err("an account can change the directory");

    assert!(matches!(e, Error::DirectoryRefused { .. }), "{e:?}");
    fake.assert_spent("the gate's probes, and no read of a unit after the refusal");
    assert!(
        !layout.system().join("work").exists(),
        "nothing was made for a refused install"
    );
}
