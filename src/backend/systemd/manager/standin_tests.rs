//! `uninstall` and `install` over a run in flight and a stand-in, on systemd: the order `Systemd::settle` carries
//! a plan out in, and what each of its three callers reads and sends. Which plan each combination gets is
//! `plan_tests`'s; these show the calls that plan comes to, driven through a fake `systemctl`. The files are
//! real, so the tests join the `systemd_group` fixture.

use std::sync::Arc;

use super::super::busctl::Busctl;
use super::super::getent::Getent;
use super::super::journal::fake::Fake as JournalFake;
use super::super::systemctl::Systemctl;
use super::super::systemctl::systemctl_tests::{booted, gate_passes, gate_refuses, gate_then, lost, unbooted};
use super::super::task::task_tests::{
    Leftovers, call, enqueued, held, marked, not_loaded, over, reload, removed_unit, seed, service_spec, show_call,
    shown, task_spec, text_of, unit_state, units_of,
};
use super::super::task::{Body, Fragment, Timer};
use super::super::{Systemd, dropin_dir, unit_path};
use super::*;
use crate::backend::client::fake::{Entry, Fake, exited, fail, reply};
use crate::backend::systemd::generate;
use crate::backend::{Backend, ReadOutcome};
use crate::decide::Outcome;
use crate::error::{Error, Hint};
use crate::manager::conformance::fresh_id;
use crate::manager::{RunInFlight, ServiceManager, flow};
use crate::spec::{DaemonSpec, Id};
use crate::testing::cleanup::FileGuard;
use crate::testing::groups::{Group, systemd_group};

// Fixtures ============================================================================================================

const SCHEDULE: Option<&str> = Some("30 3 * * *");

fn read_call(id: &str) -> Vec<String> {
    show_call(&format!("{id}.service"))
}

fn etc_path(id: &str) -> String {
    unit_path(id, UnitKind::Service).display().to_string()
}

/// `systemctl show` of `id`'s job as the one read asks it, loaded from goetia's own path, with no job pending and
/// stopping with the defaults.
fn state(id: &str, active: &str, sub: &str) -> Entry {
    unit_state(active, sub, "loaded", &etc_path(id), "15", "1min 30s")
}

/// [`state`] with a job pending for the unit.
fn state_with_job(id: &str, active: &str, sub: &str) -> Entry {
    shown(active, sub, "412", "loaded", &etc_path(id), "15", "1min 30s")
}

/// The read of a unit with no process, `failed` or `inactive`: `reset-failed` follows it only for `failed`, since
/// systemd refuses it for a unit that is not in memory.
fn read_of(id: &str, failed: bool) -> Entry {
    if failed {
        state(id, "failed", "failed")
    } else {
        state(id, "inactive", "dead")
    }
}

fn reset_failed() -> Entry {
    reply(&["reset-failed"], exited(0, "", ""))
}

fn failed_reset(failed: bool) -> Vec<Entry> {
    if failed { vec![reset_failed()] } else { vec![] }
}

/// A unit this call removed that still has a process once the manager has reloaded: a run left alone.
fn left_run() -> Entry {
    unit_state("active", "running", "not-found", "", "15", "1min 30s")
}

/// The unit's one read after the reload, and the `reset-failed` that follows it only when it read `failed`.
fn read_after_reload(failed: bool) -> Vec<Entry> {
    std::iter::once(removed_unit(failed))
        .chain(failed_reset(failed))
        .collect()
}

/// A fake whose first calls are `reads` (a read asks no gate), then the version gate that the first request
/// draws, then `rest`.
fn read_then_gate(reads: impl IntoIterator<Item = Entry>, rest: impl IntoIterator<Item = Entry>) -> Fake {
    Fake::new(reads.into_iter().chain(gate_passes()).chain(rest))
}

/// Every call, with the version gate's two probes taken out wherever they fall.
fn calls_of(fake: &Fake) -> Vec<Vec<String>> {
    fake.calls()
        .into_iter()
        .filter(|c| !(c == &call(&["--version"]) || c.starts_with(&call(&["show", "--property=Version"]))))
        .collect()
}

fn reload_call() -> Vec<String> {
    call(&["daemon-reload"])
}

fn reset_call(id: &str) -> Vec<String> {
    call(&["reset-failed", "--", &format!("{id}.service")])
}

/// The one read of `id`'s timer after the reload: the same properties as the job's.
fn timer_read_call(id: &str) -> Vec<String> {
    show_call(&format!("{id}.timer"))
}

fn timer_reset_call(id: &str) -> Vec<String> {
    call(&["reset-failed", "--", &format!("{id}.timer")])
}

/// What a call makes of the job's unit after its reload: the read, and `reset-failed` only if it read `failed`.
fn cleared_job(id: &str, failed: bool) -> Vec<Vec<String>> {
    let mut calls = vec![read_call(id)];
    if failed {
        calls.push(reset_call(id));
    }
    calls
}

/// `calls` end with the reload and then `id`'s clearing: its job read (and cleared if `failed`), and its timer
/// read when `timer`, which comes last. Nothing follows the clearing.
fn clears_only_a_failed_run(id: &str, calls: &[Vec<String>], failed: bool, timer: bool) {
    let mut after = cleared_job(id, failed);
    if timer {
        after.push(timer_read_call(id));
    }
    let reload = calls.iter().rposition(|seen| *seen == reload_call()).expect("a reload");
    assert_eq!(calls[reload + 1..], after, "after the reload: {calls:?}");
}

fn disabled() -> Entry {
    reply(&["disable"], exited(0, "", ""))
}

fn stop_call(id: &str) -> Vec<String> {
    call(&["stop", "--show-transaction", "--", &format!("{id}.service")])
}

fn disable_call(id: &str) -> Vec<String> {
    call(&["disable", "--", &format!("{id}.service")])
}

fn disable_timer_call(id: &str) -> Vec<String> {
    call(&["disable", "--now", "--", &format!("{id}.timer")])
}

fn never_stopped(calls: &[Vec<String>]) {
    assert!(calls.iter().all(|c| c[0] != "stop"), "{calls:?}");
}

/// What `generate::standin` writes for the values the read printed.
fn standin_of(id: &str, kill: &str, timeout: &str) -> String {
    generate::standin(id, kill, timeout)
}

/// What a read of `state`'s defaults leaves: the stand-in a start job gets.
fn default_standin(id: &str) -> String {
    standin_of(id, "15", "1min 30s")
}

/// A stand-in as an earlier `uninstall --no-stop` left it.
fn seed_standin(id: &str, kill: &str, timeout: &str) {
    let path = standin_path(id);
    std::fs::create_dir_all(path.parent().expect("a directory")).expect("create the runtime unit directory");
    std::fs::write(&path, standin_of(id, kill, timeout)).unwrap_or_else(|e| panic!("seed {}: {e}", path.display()));
}

/// A file at the stand-in's path that is not goetia's.
fn seed_foreign() -> &'static str {
    "[Unit]\nDescription=somebody else's runtime unit\n"
}

fn seed_foreign_at(id: &str) {
    std::fs::create_dir_all(RUNTIME_UNIT_DIR).expect("create the runtime unit directory");
    std::fs::write(standin_path(id), seed_foreign()).expect("seed a foreign runtime unit");
}

/// `uninstall` of `id`, which nothing installed, through the manager's own front door.
fn uninstall_absent(mgr: &Systemd, id: &str, in_flight: RunInFlight) -> crate::error::Result<()> {
    ServiceManager::uninstall(mgr, &Id::try_from(id).expect("an id"), in_flight)
}

fn standin_text(id: &str) -> Option<String> {
    std::fs::read_to_string(standin_path(id)).ok()
}

/// A task installed on disk, with its timer if it has a schedule.
fn installed(id: &str, schedule: Option<&str>) -> DaemonSpec {
    let spec = task_spec(id, "/bin/a", schedule);
    let units = units_of(&spec);
    seed(id, UnitKind::Service, &units.service);
    if let Some(timer) = &units.timer {
        seed(id, UnitKind::Timer, timer);
    }
    spec
}

fn paths(id: &str) -> [std::path::PathBuf; 2] {
    UnitKind::ALL.map(|kind| unit_path(id, kind))
}

/// A job `read` found goetia's whose metadata does not decode, and that has no timer: it is not known to be
/// a task, and systemd's own report is all there is to go by.
fn undecodable_job(id: &str) -> Fragment {
    let text = units_of(&task_spec(id, "/bin/a", None)).service;
    seed(id, UnitKind::Service, &text);
    Fragment::new(
        Id::try_from(id).expect("an id"),
        Err(Arc::new(Error::blob("it does not decode"))),
        Body {
            service: Some(text),
            timer: None,
        },
    )
}

/// What `read` makes of a timer whose job is gone: the timer alone.
fn timer_alone(id: &str, spec: &DaemonSpec) -> Fragment {
    let text = units_of(spec).timer.expect("a task with a schedule");
    seed(id, UnitKind::Timer, &text);
    let blob = generate::extract(&text)
        .expect("a text that extracts")
        .expect("a marker");
    Fragment::new(
        Id::try_from(id).expect("an id"),
        Err(Arc::new(Error::blob("the job is missing"))),
        Body {
            service: None,
            timer: Some(Timer { text, blob: Ok(blob) }),
        },
    )
}

/// A manager whose `systemctl` is over `fake` on a host shown by `host`.
fn over_host(fake: &Fake, host: fn() -> super::super::systemctl::Host) -> Systemd {
    Systemd::with_seams(
        Systemctl::new(Box::new(fake.clone()), host),
        Busctl::new(Box::new(Fake::new([])), booted),
        Arc::new(JournalFake::new(Vec::new())),
        Getent::new(Box::new(Fake::new([]))),
    )
}

// Leave of an installed id ============================================================================================

/// A service whose run is past its start job needs no stand-in: every step of today's uninstall but the stop.
#[skuld::test]
fn leaving_a_running_service_does_every_step_but_the_stop(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    seed(&id, UnitKind::Service, &units_of(&service_spec(&id)).service);
    let fake = gate_then([state(&id, "active", "running"), disabled(), reload(), left_run()]);
    let mgr = over(&fake);
    let snapshot = marked(&mgr, &id);

    mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect("uninstall");

    assert_eq!(
        calls_of(&fake),
        [read_call(&id), disable_call(&id), reload_call(), read_call(&id)],
        "the run is read once more after the reload, and has a process, so nothing is cleared"
    );
    assert!(!unit_path(&id, UnitKind::Service).exists());
    assert_eq!(standin_text(&id), None);
}

/// A service still in its start job gets the stand-in, carrying the two values the read printed.
#[skuld::test]
fn leaving_a_service_in_its_start_job_writes_a_standin_with_the_values_the_read_printed(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    seed(&id, UnitKind::Service, &units_of(&service_spec(&id)).service);
    let fake = gate_then([
        unit_state("activating", "start", "loaded", &etc_path(&id), "2", "5s"),
        disabled(),
        reload(),
        left_run(),
    ]);
    let mgr = over(&fake);
    let snapshot = marked(&mgr, &id);

    mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect("uninstall");

    assert_eq!(
        calls_of(&fake),
        [read_call(&id), disable_call(&id), reload_call(), read_call(&id)],
        "no stop"
    );
    assert_eq!(standin_text(&id), Some(standin_of(&id, "2", "5s")));
    assert!(!unit_path(&id, UnitKind::Service).exists());
}

/// A start job that is queued and not yet running reads `inactive` (or `failed`, after an earlier run) with a job
/// pending: it gets the stand-in. If it began before the reload its run is kept; if it was still queued at the reload
/// it runs the stand-in, fails on its assertion and starts nothing, and the stand-in stays until the next `install`
/// or `uninstall` of the id or a reboot. With no job pending the same state is no run, and gets none.
#[skuld::test]
fn leaving_a_task_whose_start_job_is_queued_writes_the_standin_and_one_with_no_job_does_not(
    #[fixture(systemd_group)] _group: &Group,
) {
    for (active, sub) in [("inactive", "dead"), ("failed", "failed")] {
        for queued in [true, false] {
            let id = fresh_id("systemd");
            let _left = Leftovers::new(&id);
            installed(&id, SCHEDULE);
            let read = if queued {
                state_with_job(&id, active, sub)
            } else {
                state(&id, active, sub)
            };
            let after = if queued { left_run() } else { removed_unit(false) };
            let fake = gate_then([disabled(), read, reload(), after, removed_unit(false)]);
            let mgr = over(&fake);
            let snapshot = marked(&mgr, &id);

            mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
                .expect("uninstall");

            let expected = queued.then(|| default_standin(&id));
            assert_eq!(standin_text(&id), expected, "{active}, job queued: {queued}");
            never_stopped(&calls_of(&fake));
        }
    }
}

/// The read after the reload of a removed service whose restart is waiting under `sub`, with `pid` as its `MainPID`.
fn restarting(sub: &str, pid: u32) -> Entry {
    reply(
        &["show"],
        exited(
            0,
            &format!(
                "ActiveState=activating\nSubState={sub}\nJob=\nKillSignal=15\nTimeoutStopUSec=1min 30s\n\
                 LoadState=not-found\nFragmentPath=\nMainPID={pid}\n"
            ),
            "",
        ),
    )
}

/// A waiting restart gets no stop and nothing else before the reload, and no stand-in. After it, one with no file
/// and no process is stopped, read once more, and cleared if its timer failed it first; otherwise it is read once,
/// and cleared if failed.
#[skuld::test]
fn leaving_a_service_whose_restart_is_waiting_sends_nothing_before_the_reload_and_ends_it_after_it(
    #[fixture(systemd_group)] _group: &Group,
) {
    for sub in ["auto-restart", "auto-restart-queued"] {
        let waiting = |load: &str, fragment: &str| unit_state("activating", sub, load, fragment, "15", "1min 30s");
        let cases = [
            "failed at the first read",
            "no process",
            "failed before the stop",
            "with a process",
            "in its start job",
            "defined again",
        ];
        for case in cases {
            let id = fresh_id("systemd");
            let _left = Leftovers::new(&id);
            seed(&id, UnitKind::Service, &units_of(&service_spec(&id)).service);
            let stopped = || vec![read_call(&id), stop_call(&id), read_call(&id)];
            // The answers after the reload, and the calls they draw.
            let (after, calls_after): (Vec<Entry>, Vec<Vec<String>>) = match case {
                "failed at the first read" => (read_after_reload(true), cleared_job(&id, true)),
                "no process" => (
                    vec![restarting(sub, 0), enqueued("stop", 7), removed_unit(false)],
                    stopped(),
                ),
                "failed before the stop" => (
                    vec![
                        restarting(sub, 0),
                        enqueued("stop", 7),
                        removed_unit(true),
                        reset_failed(),
                    ],
                    [stopped(), vec![reset_call(&id)]].concat(),
                ),
                "with a process" => (vec![restarting(sub, 412)], vec![read_call(&id)]),
                "in its start job" => (
                    vec![unit_state("activating", "start", "not-found", "", "15", "1min 30s")],
                    vec![read_call(&id)],
                ),
                _ => (
                    vec![waiting("loaded", "/usr/lib/systemd/system/x.service")],
                    vec![read_call(&id)],
                ),
            };
            let fake = gate_then(
                [state(&id, "activating", sub), disabled(), reload()]
                    .into_iter()
                    .chain(after),
            );
            let mgr = over(&fake);
            let snapshot = marked(&mgr, &id);

            mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
                .expect("uninstall");

            let expected = [vec![read_call(&id), disable_call(&id), reload_call()], calls_after].concat();
            assert_eq!(calls_of(&fake), expected, "{sub}, {case}: no stop before the reload");
            assert_eq!(standin_text(&id), None, "{sub}: no stand-in");
            assert!(!unit_path(&id, UnitKind::Service).exists(), "{sub}");
        }
    }
}

/// A state systemd reports that goetia does not know is a run: no stop, no stand-in, whatever else is
/// removed.
#[skuld::test]
fn a_task_in_a_state_goetia_does_not_know_is_a_run_that_gets_no_stop_and_no_standin(
    #[fixture(systemd_group)] _group: &Group,
) {
    for (active, sub) in [
        ("deactivating", "stop-sigterm"),
        ("reloading", "reload"),
        ("maintenance", "clean"),
        ("refreshing", "x"),
        ("a-state-of-the-future", "y"),
        ("active", "running"),
    ] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        installed(&id, SCHEDULE);
        let fake = gate_then([
            disabled(),
            state(&id, active, sub),
            reload(),
            left_run(),
            removed_unit(false),
        ]);
        let mgr = over(&fake);
        let snapshot = marked(&mgr, &id);

        mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
            .expect("uninstall");

        assert_eq!(
            calls_of(&fake),
            [
                disable_timer_call(&id),
                read_call(&id),
                reload_call(),
                read_call(&id),
                timer_read_call(&id)
            ],
            "{active}: a unit with a process is read and not touched"
        );
        assert_eq!(standin_text(&id), None, "{active}");
    }
}

/// `Leave` never sends a stop, in any state, a unit with no process included: nothing is there to stop.
#[skuld::test]
fn leaving_a_task_with_no_process_sends_no_stop(#[fixture(systemd_group)] _group: &Group) {
    for state_of in ["inactive", "failed", "not-loaded"] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        installed(&id, SCHEDULE);
        let read = match state_of {
            "inactive" => state(&id, "inactive", "dead"),
            "failed" => state(&id, "failed", "failed"),
            _ => not_loaded(),
        };
        let failed = state_of == "failed";
        let mut steps = vec![disabled(), read, reload()];
        steps.extend(read_after_reload(failed));
        steps.push(removed_unit(false));
        let fake = gate_then(steps);
        let mgr = over(&fake);
        let snapshot = marked(&mgr, &id);

        mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
            .expect("uninstall");

        let calls = calls_of(&fake);
        assert_eq!(
            calls[..3],
            [disable_timer_call(&id), read_call(&id), reload_call()],
            "{state_of}"
        );
        clears_only_a_failed_run(&id, &calls, failed, true);
        assert_eq!(standin_text(&id), None, "{state_of}");
        assert!(paths(&id).iter().all(|p| !p.exists()), "{state_of}");
    }
}

#[skuld::test]
fn leaving_a_task_in_its_start_job_writes_the_standin_before_the_removal_and_the_reload(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    installed(&id, SCHEDULE);
    let (before_removal, at_reload) = (paths(&id), paths(&id));
    let (standin_then, standin_now) = (standin_path(&id), standin_path(&id));
    let expected = standin_of(&id, "12", "45s");
    let fake = gate_then([
        disabled(),
        unit_state("activating", "start", "loaded", &etc_path(&id), "12", "45s").then(move || {
            assert!(
                before_removal.iter().all(|p| p.exists()),
                "nothing is removed before the read"
            );
            assert!(
                !standin_then.exists(),
                "the stand-in is written after the read, not before"
            );
        }),
        reload().then(move || {
            assert!(
                at_reload.iter().all(|p| !p.exists()),
                "the files are gone at the reload"
            );
            assert_eq!(
                std::fs::read_to_string(&standin_now).ok().as_deref(),
                Some(expected.as_str()),
                "the stand-in is there at the reload"
            );
        }),
        left_run(),
        removed_unit(false),
    ]);
    let mgr = over(&fake);
    let snapshot = marked(&mgr, &id);

    mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect("uninstall");

    assert_eq!(
        calls_of(&fake),
        [
            disable_timer_call(&id),
            read_call(&id),
            reload_call(),
            read_call(&id),
            timer_read_call(&id)
        ],
        "no stop, and the run is read once, after the timer is disarmed, and once more after the reload"
    );
    assert_eq!(
        generate::standin_id(&standin_text(&id).expect("a stand-in")).as_deref(),
        Some(id.as_str())
    );
}

#[skuld::test]
fn leaving_a_task_with_no_schedule_in_its_start_job_writes_the_standin_too(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    installed(&id, None);
    let fake = gate_then([state(&id, "activating", "start"), reload(), left_run()]);
    let mgr = over(&fake);
    let snapshot = marked(&mgr, &id);

    mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect("uninstall");

    assert_eq!(calls_of(&fake), [read_call(&id), reload_call(), read_call(&id)]);
    assert_eq!(standin_text(&id), Some(default_standin(&id)));
    assert!(paths(&id).iter().all(|p| !p.exists()));
}

/// The decision is systemd's report that the run is in its start job, not goetia's reading of the job: one
/// whose metadata does not decode and that has no timer is kept alive too.
#[skuld::test]
fn leaving_a_job_whose_blob_does_not_decode_and_has_no_timer_writes_the_standin(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    let snapshot = undecodable_job(&id);
    // Its kind is not known, so it is disabled like a service.
    let fake = gate_then([state(&id, "activating", "start"), disabled(), reload(), left_run()]);
    let mgr = over(&fake);

    mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect("uninstall");

    never_stopped(&calls_of(&fake));
    assert_eq!(standin_text(&id), Some(default_standin(&id)));
    assert!(!unit_path(&id, UnitKind::Service).exists());
}

/// A stand-in of ours already at the path is replaced: its values are the earlier job's, and this run's are
/// what the read printed now.
#[skuld::test]
fn leaving_a_job_in_its_start_job_replaces_a_stale_standin(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    installed(&id, SCHEDULE);
    seed_standin(&id, "9", "1s");
    let fake = gate_then([
        disabled(),
        unit_state("activating", "start", "loaded", &etc_path(&id), "3", "7s"),
        reload(),
        left_run(),
        removed_unit(false),
    ]);
    let mgr = over(&fake);
    let snapshot = marked(&mgr, &id);

    mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect("uninstall");

    assert_eq!(standin_text(&id), Some(standin_of(&id, "3", "7s")));
}

/// A timer alone is not a job goetia removes: its unit, if systemd has one, may be somebody else's, loaded from
/// elsewhere. No stand-in is written for it, whatever the unit is doing.
#[skuld::test]
fn leaving_a_timer_alone_whose_unit_is_in_its_start_job_writes_no_standin(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    let spec = task_spec(&id, "/bin/a", SCHEDULE);
    let snapshot = timer_alone(&id, &spec);
    let fake = gate_then([
        disabled(),
        state(&id, "activating", "start"),
        reload(),
        removed_unit(false),
    ]);
    let mgr = over(&fake);

    mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect("uninstall");

    assert_eq!(
        calls_of(&fake),
        [
            disable_timer_call(&id),
            read_call(&id),
            reload_call(),
            timer_read_call(&id)
        ],
        "only the timer's file was removed, so only the timer is read after the reload"
    );
    assert_eq!(standin_text(&id), None);
    assert!(paths(&id).iter().all(|p| !p.exists()));
}

/// An installed id passes the version gate before its first change, whichever the choice and whether or not it has
/// a timer to disarm: an unscheduled task under `Leave` must not meet a refusing gate at the final reload, after
/// its files are gone.
#[skuld::test]
fn an_installed_id_is_refused_by_the_gate_before_anything_is_removed(#[fixture(systemd_group)] _group: &Group) {
    for in_flight in [RunInFlight::Leave, RunInFlight::Stop] {
        for schedule in [None, SCHEDULE] {
            let id = fresh_id("systemd");
            let _left = Leftovers::new(&id);
            installed(&id, schedule);
            let fake = Fake::new(gate_refuses());
            let mgr = over(&fake);
            let snapshot = marked(&mgr, &id);

            let e = mgr
                .uninstall_units(snapshot, in_flight, &mut held(&mgr))
                .expect_err("the gate refuses");

            assert!(e.to_string().contains("systemd 255 or newer"), "{in_flight:?}: {e}");
            assert!(
                calls_of(&fake).is_empty(),
                "{in_flight:?}: nothing but the gate is asked: {:?}",
                fake.calls()
            );
            assert!(
                paths(&id).iter().filter(|p| p.exists()).count() == usize::from(schedule.is_some()) + 1,
                "{in_flight:?}: nothing was removed"
            );
            assert_eq!(standin_text(&id), None, "{in_flight:?}");
        }
    }
}

/// A fake whose first calls are `reads`, then a gate that refuses.
fn reads_then_refusing_gate(reads: impl IntoIterator<Item = Entry>) -> Fake {
    Fake::new(reads.into_iter().chain(gate_refuses()))
}

/// A plan that changes anything passes the version gate before its first change, on every path: the sweep of an
/// absent id and `install` too, whose stand-in of ours with an idle run would otherwise be removed before the
/// first gated request.
#[skuld::test]
fn a_standin_is_not_removed_before_the_gate_is_passed(#[fixture(systemd_group)] _group: &Group) {
    for in_flight in [RunInFlight::Leave, RunInFlight::Stop] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        seed_standin(&id, "15", "1min 30s");
        let fake = reads_then_refusing_gate([read_of(&id, false)]);
        let mgr = over(&fake);

        let e = uninstall_absent(&mgr, &id, in_flight).expect_err("the gate refuses");

        assert!(
            e.to_string().contains("systemd 255 or newer"),
            "sweep, {in_flight:?}: {e}"
        );
        assert_eq!(calls_of(&fake), [read_call(&id)], "sweep, {in_flight:?}");
        assert_eq!(standin_text(&id), Some(default_standin(&id)), "sweep, {in_flight:?}");
    }

    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    seed_standin(&id, "15", "1min 30s");
    let fake = reads_then_refusing_gate([read_of(&id, false)]);
    let mgr = over(&fake);

    let e = mgr
        .release_standin(&id, false, &mut held(&mgr))
        .expect_err("the gate refuses");

    assert!(e.to_string().contains("systemd 255 or newer"), "install: {e}");
    assert_eq!(calls_of(&fake), [read_call(&id)], "install");
    assert_eq!(standin_text(&id), Some(default_standin(&id)), "install");
}

// Stop ================================================================================================================

/// `Stop` of a held job with no stand-in of ours: the stop, nothing read or cleared before the reload, and no file
/// written. A run the stop left `failed` (a program that died of SIGTERM on it) is read after the reload, when
/// the unit has no file, and cleared by the last call the uninstall makes.
#[skuld::test]
fn stopping_a_task_reads_after_the_reload_and_clears_the_run_the_stop_left_failed(
    #[fixture(systemd_group)] _group: &Group,
) {
    for failed in [false, true] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        installed(&id, SCHEDULE);
        let mut steps = vec![disabled(), enqueued("stop", 3), reload()];
        steps.extend(read_after_reload(failed));
        steps.push(removed_unit(false));
        let fake = gate_then(steps);
        let mgr = over(&fake);
        let snapshot = marked(&mgr, &id);

        mgr.uninstall_units(snapshot, RunInFlight::Stop, &mut held(&mgr))
            .expect("uninstall");

        let calls = calls_of(&fake);
        assert_eq!(
            calls[..3],
            [disable_timer_call(&id), stop_call(&id), reload_call()],
            "failed: {failed}"
        );
        clears_only_a_failed_run(&id, &calls, failed, true);
        assert_eq!(standin_text(&id), None);
    }
}

/// A timer is a unit this call removed, and is cleared the same way: read once after the reload, and sent
/// `reset-failed` if it read `failed` (a timer fails when it fires and cannot queue its job).
#[skuld::test]
fn a_failed_timer_is_cleared_after_the_reload_as_the_job_is(#[fixture(systemd_group)] _group: &Group) {
    for in_flight in [RunInFlight::Stop, RunInFlight::Leave] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        installed(&id, SCHEDULE);
        let mut steps = vec![disabled()];
        steps.push(match in_flight {
            RunInFlight::Stop => enqueued("stop", 3),
            RunInFlight::Leave => state(&id, "inactive", "dead"),
        });
        steps.extend([reload(), removed_unit(false), removed_unit(true), reset_failed()]);
        let fake = gate_then(steps);
        let mgr = over(&fake);
        let snapshot = marked(&mgr, &id);

        mgr.uninstall_units(snapshot, in_flight, &mut held(&mgr))
            .expect("uninstall");

        let calls = calls_of(&fake);
        let reload = calls.iter().position(|seen| *seen == reload_call()).expect("a reload");
        assert_eq!(
            calls[reload + 1..],
            [read_call(&id), timer_read_call(&id), timer_reset_call(&id)],
            "{in_flight:?}: the timer is cleared and the job, read not failed, is not"
        );
    }
}

/// `Stop` of a held job with a stand-in of ours: the installed job outranks the stand-in, so the run is the job's.
/// The stop, the removal of the stand-in and the reload, with nothing read after the stop; the job's unit is read
/// once after the reload, though two of its files were removed.
#[skuld::test]
fn stopping_a_held_job_removes_a_standin_of_ours_and_reads_the_job_once_after_the_reload(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    installed(&id, SCHEDULE);
    seed_standin(&id, "15", "1min 30s");
    let fake = gate_then([
        disabled(),
        enqueued("stop", 3),
        reload(),
        removed_unit(false),
        removed_unit(false),
    ]);
    let mgr = over(&fake);
    let snapshot = marked(&mgr, &id);

    mgr.uninstall_units(snapshot, RunInFlight::Stop, &mut held(&mgr))
        .expect("uninstall");

    assert_eq!(
        calls_of(&fake),
        [
            disable_timer_call(&id),
            stop_call(&id),
            reload_call(),
            read_call(&id),
            timer_read_call(&id)
        ]
    );
    assert_eq!(standin_text(&id), None);
    assert!(paths(&id).iter().all(|p| !p.exists()));
}

// A file that is not goetia's at the stand-in's path ==================================================================

/// Refused before anything is changed, the timer included, whether or not a run is in flight: nothing is
/// asked of systemd at all.
#[skuld::test]
fn a_foreign_file_at_the_standins_path_refuses_leave_before_anything_is_touched(
    #[fixture(systemd_group)] _group: &Group,
) {
    for service in [false, true] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        if service {
            seed(&id, UnitKind::Service, &units_of(&service_spec(&id)).service);
        } else {
            installed(&id, SCHEDULE);
        }
        seed_foreign_at(&id);
        let fake = gate_then([]);
        let mgr = over(&fake);
        let snapshot = marked(&mgr, &id);

        let e = mgr
            .uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
            .expect_err("the stand-in's path is taken");

        assert!(
            matches!(&e, Error::StandinBlocked { id: named, path } if *named == id && *path == standin_path(&id)),
            "{e:?}"
        );
        assert!(
            calls_of(&fake).is_empty(),
            "the timer is not disarmed: {:?}",
            fake.calls()
        );
        assert_eq!(
            standin_text(&id).as_deref(),
            Some(seed_foreign()),
            "the foreign file is untouched"
        );
        assert!(
            unit_path(&id, UnitKind::Service).exists(),
            "nothing of the daemon was removed"
        );
    }
}

/// No stand-in is ever written for a timer alone, so a file at the stand-in's path is no concern of it: it is not
/// refused, and the file is left as it is.
#[skuld::test]
fn a_foreign_file_at_the_standins_path_does_not_refuse_leave_of_a_timer_alone(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    let spec = task_spec(&id, "/bin/a", SCHEDULE);
    let snapshot = timer_alone(&id, &spec);
    seed_foreign_at(&id);
    let fake = gate_then([
        disabled(),
        state(&id, "activating", "start"),
        reload(),
        removed_unit(false),
    ]);
    let mgr = over(&fake);

    mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect("a timer alone is not refused");

    assert_eq!(
        calls_of(&fake),
        [
            disable_timer_call(&id),
            read_call(&id),
            reload_call(),
            timer_read_call(&id)
        ]
    );
    assert_eq!(
        standin_text(&id).as_deref(),
        Some(seed_foreign()),
        "the file is untouched"
    );
    assert!(paths(&id).iter().all(|p| !p.exists()), "the timer is removed");
}

/// Not a regular file either: a unit masked by a link to `/dev/null` is somebody's.
#[skuld::test]
fn a_masked_runtime_unit_at_the_standins_path_refuses_leave_too(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    installed(&id, SCHEDULE);
    std::fs::create_dir_all(RUNTIME_UNIT_DIR).expect("create the runtime unit directory");
    std::os::unix::fs::symlink("/dev/null", standin_path(&id)).expect("mask the runtime unit");
    let fake = gate_then([]);
    let mgr = over(&fake);
    let snapshot = marked(&mgr, &id);

    let e = mgr
        .uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect_err("the stand-in's path is taken");

    assert!(matches!(e, Error::StandinBlocked { .. }), "{e:?}");
    assert!(calls_of(&fake).is_empty(), "{:?}", fake.calls());
}

/// `Stop` writes nothing there and is not in its way.
#[skuld::test]
fn a_foreign_file_at_the_standins_path_does_not_stop_a_stop(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    installed(&id, SCHEDULE);
    seed_foreign_at(&id);
    let fake = gate_then([
        disabled(),
        enqueued("stop", 3),
        reload(),
        removed_unit(false),
        removed_unit(false),
    ]);
    let mgr = over(&fake);
    let snapshot = marked(&mgr, &id);

    mgr.uninstall_units(snapshot, RunInFlight::Stop, &mut held(&mgr))
        .expect("uninstall");

    assert_eq!(standin_text(&id).as_deref(), Some(seed_foreign()));
}

/// `ConcurrentChange` is what a file that appears after the check is: the one place left that raises it.
#[skuld::test]
fn a_foreign_file_that_appears_after_the_check_is_a_concurrent_change(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    installed(&id, SCHEDULE);
    let appears = id.clone();
    let fake = gate_then([
        disabled(),
        state(&id, "activating", "start").then(move || seed_foreign_at(&appears)),
    ]);
    let mgr = over(&fake);
    let snapshot = marked(&mgr, &id);

    let e = mgr
        .uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect_err("a file appeared");

    assert!(
        matches!(&e, Error::ConcurrentChange { path: Some(path), .. } if *path == standin_path(&id)),
        "{e:?}"
    );
    assert!(paths(&id).iter().all(|p| p.exists()), "nothing was removed");
}

// A stand-in of ours that is found, from each caller ==================================================================
//
// The same questions of an `uninstall` of an installed id, of an absent id, and an `install`: which plan each
// combination gets is `plan_tests`'s; here each caller reads once and sends what the plan says.

/// `uninstall` of a held job with `Leave`: the installed file outranks a stand-in of ours, so the stand-in is stale
/// whatever its run is doing, and goes with the job. Nothing is stopped, and the job's unit is read once after
/// the reload: one that read `failed` is cleared.
#[skuld::test]
fn leaving_a_held_job_removes_a_standin_of_ours_whatever_its_run_is_doing(#[fixture(systemd_group)] _group: &Group) {
    for (active, sub) in [
        ("inactive", "dead"),
        ("failed", "failed"),
        ("active", "running"),
        ("deactivating", "stop-sigterm"),
        ("activating", "auto-restart"),
    ] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        installed(&id, SCHEDULE);
        seed_standin(&id, "15", "1min 30s");
        let failed = active == "failed";
        let mut steps = vec![disabled(), state(&id, active, sub), reload()];
        steps.extend(read_after_reload(failed));
        steps.push(removed_unit(false));
        let fake = gate_then(steps);
        let mgr = over(&fake);
        let snapshot = marked(&mgr, &id);

        mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
            .expect("uninstall");

        let calls = calls_of(&fake);
        assert_eq!(
            calls[..3],
            [disable_timer_call(&id), read_call(&id), reload_call()],
            "{active} {sub}"
        );
        clears_only_a_failed_run(&id, &calls, failed, true);
        assert_eq!(standin_text(&id), None, "{active} {sub}");
        assert!(paths(&id).iter().all(|p| !p.exists()));
    }
}

/// A timer alone has no installed job file to outrank the stand-in: the stand-in is the unit's definition, and
/// `Leave` removes it when the run has no process. The unit is then a unit this call removed: read after the
/// reload, and cleared where it read `failed`.
#[skuld::test]
fn leaving_a_timer_alone_removes_a_standin_when_the_run_has_no_process(#[fixture(systemd_group)] _group: &Group) {
    for failed in [false, true] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        let spec = task_spec(&id, "/bin/a", SCHEDULE);
        let snapshot = timer_alone(&id, &spec);
        seed_standin(&id, "15", "1min 30s");
        let mut steps = vec![disabled(), read_of(&id, failed), reload()];
        steps.extend(read_after_reload(failed));
        steps.push(removed_unit(false));
        let fake = gate_then(steps);
        let mgr = over(&fake);

        mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
            .expect("uninstall");

        let calls = calls_of(&fake);
        clears_only_a_failed_run(&id, &calls, failed, true);
        never_stopped(&calls);
        assert_eq!(standin_text(&id), None, "failed: {failed}");
        assert!(paths(&id).iter().all(|p| !p.exists()));
    }
}

/// With `Stop` the run is stopped whenever there is a stand-in, whatever the snapshot holds: a timer and no job
/// still has a run to stop. The stand-in is the unit's definition there, so the unit is read once after the
/// reload, and a failed run is cleared.
#[skuld::test]
fn stopping_a_snapshot_with_a_timer_and_no_job_still_stops_the_run_of_its_standin(
    #[fixture(systemd_group)] _group: &Group,
) {
    for failed in [false, true] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        let spec = task_spec(&id, "/bin/a", SCHEDULE);
        let snapshot = timer_alone(&id, &spec);
        seed_standin(&id, "15", "1min 30s");
        let mut steps = vec![disabled(), enqueued("stop", 3), reload()];
        steps.extend(read_after_reload(failed));
        steps.push(removed_unit(false));
        let fake = gate_then(steps);
        let mgr = over(&fake);

        mgr.uninstall_units(snapshot, RunInFlight::Stop, &mut held(&mgr))
            .expect("uninstall");

        let mut expected = vec![disable_timer_call(&id), stop_call(&id), reload_call()];
        expected.extend(cleared_job(&id, failed));
        expected.push(timer_read_call(&id));
        assert_eq!(calls_of(&fake), expected, "failed: {failed}");
        assert_eq!(standin_text(&id), None, "failed: {failed}");
        assert!(paths(&id).iter().all(|p| !p.exists()));
    }
}

/// With a run still going, `Leave` of a timer alone does not remove the stand-in that is the unit's definition,
/// and sends the run nothing.
#[skuld::test]
fn leaving_a_timer_alone_leaves_a_standin_with_a_run_going(#[fixture(systemd_group)] _group: &Group) {
    for (active, sub) in [("active", "running"), ("activating", "start")] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        let spec = task_spec(&id, "/bin/a", SCHEDULE);
        let snapshot = timer_alone(&id, &spec);
        seed_standin(&id, "15", "1min 30s");
        let fake = gate_then([disabled(), state(&id, active, sub), reload(), removed_unit(false)]);
        let mgr = over(&fake);

        mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
            .expect("uninstall");

        assert!(!calls_of(&fake).iter().any(|c| c[0] == "reset-failed" || c[0] == "stop"));
        assert_eq!(standin_text(&id), Some(default_standin(&id)), "{active}");
    }
}

/// A stand-in that has vanished since the read, or is no longer the file read as ours (another program's file
/// written at its path), is not goetia's to remove and not an error: it is left as it is, and the call goes on to
/// the reload. Its unit is not one this call removed, so it is neither read nor cleared (`reset-failed` included,
/// though the first read said `failed`). Through the uninstall of a held job (whose own file is removed, and read
/// after the reload) and the sweep of an absent id (where nothing is).
#[skuld::test]
fn a_standin_that_is_gone_or_no_longer_ours_is_left_alone_and_the_call_goes_on(
    #[fixture(systemd_group)] _group: &Group,
) {
    for held_job in [true, false] {
        for vanishes in [true, false] {
            let id = fresh_id("systemd");
            let _left = Leftovers::new(&id);
            seed_standin(&id, "15", "1min 30s");
            let appears = id.clone();
            let change = move || {
                if vanishes {
                    std::fs::remove_file(standin_path(&appears)).expect("remove the stand-in");
                } else {
                    seed_foreign_at(&appears);
                }
            };
            let (result, calls) = if held_job {
                installed(&id, None);
                let fake = gate_then([state(&id, "active", "running").then(change), reload(), left_run()]);
                let mgr = over(&fake);
                let snapshot = marked(&mgr, &id);
                let result = mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr));
                (result, calls_of(&fake))
            } else {
                let fake = read_then_gate([read_of(&id, true).then(change)], [reload()]);
                let result = uninstall_absent(&over(&fake), &id, RunInFlight::Leave);
                (result, calls_of(&fake))
            };

            let case = format!("held job {held_job}, vanished {vanishes}");
            if held_job {
                result.unwrap_or_else(|e| panic!("{case}: {e:?}"));
            } else {
                assert!(matches!(result, Err(Error::NotInstalled { .. })), "{case}: {result:?}");
            }
            let mut expected = vec![read_call(&id), reload_call()];
            if held_job {
                expected.push(read_call(&id));
            }
            assert_eq!(calls, expected, "{case}");
            let left = (!vanishes).then(|| seed_foreign().to_string());
            assert_eq!(standin_text(&id), left, "{case}");
        }
    }
}

/// A run that failed is cleared after the stand-in is gone and the manager has reloaded, as the last call.
#[skuld::test]
fn a_failed_run_is_cleared_after_its_standin_is_removed_and_the_manager_reloaded(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    seed_standin(&id, "15", "1min 30s");
    let path = standin_path(&id);
    let fake = read_then_gate(
        [read_of(&id, true)],
        [
            reload(),
            removed_unit(true),
            reset_failed().then(move || assert!(!path.exists(), "the stand-in is gone before the clearing")),
        ],
    );

    let result = uninstall_absent(&over(&fake), &id, RunInFlight::Leave);

    assert!(matches!(result, Err(Error::NotInstalled { .. })), "{result:?}");
    assert_eq!(
        calls_of(&fake),
        [read_call(&id), reload_call(), read_call(&id), reset_call(&id)]
    );
    assert_eq!(standin_text(&id), None);
}

/// A removal of the job that fails after this call wrote a stand-in leaves that stand-in where it is, and the error
/// returned is the removal's own.
#[skuld::test]
fn a_failed_removal_of_the_job_leaves_the_standin_this_call_wrote(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    seed(&id, UnitKind::Service, &units_of(&service_spec(&id)).service);
    let job = unit_path(&id, UnitKind::Service);
    let replaced = job.clone();
    let fake = gate_then([
        state(&id, "activating", "start").then(move || {
            std::fs::write(&replaced, seed_foreign()).expect("replace the job with another file");
        }),
        disabled(),
    ]);
    let mgr = over(&fake);
    let snapshot = marked(&mgr, &id);

    let e = mgr
        .uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect_err("the job changed");

    assert!(
        matches!(&e, Error::ConcurrentChange { path: Some(path), .. } if *path == job),
        "{e:?}"
    );
    let left = standin_text(&id).expect("the stand-in this call wrote stays");
    assert_eq!(generate::standin_id(&left).as_deref(), Some(id.as_str()));
    assert_eq!(
        std::fs::read_to_string(&job).ok().as_deref(),
        Some(seed_foreign()),
        "the other file is untouched"
    );
}

/// `uninstall` of an absent id: `Stop` stops the stand-in's run, `Leave` sends nothing and goes by the one read;
/// either reads the unit again after the reload and clears one that failed. The first read is made before any
/// request, so it needs no version gate.
#[skuld::test]
fn uninstalling_an_absent_id_removes_a_standin_when_the_run_has_no_process(#[fixture(systemd_group)] _group: &Group) {
    for failed in [false, true] {
        for in_flight in [RunInFlight::Stop, RunInFlight::Leave] {
            let id = fresh_id("systemd");
            let _left = Leftovers::new(&id);
            seed_standin(&id, "15", "1min 30s");
            let mut steps = vec![];
            if in_flight == RunInFlight::Stop {
                steps.push(enqueued("stop", 3));
            }
            steps.push(reload());
            steps.extend(read_after_reload(failed));
            // Under `Stop` the first read is of a run still going, whatever the stop leaves.
            let first = if in_flight == RunInFlight::Stop {
                state(&id, "active", "running")
            } else {
                read_of(&id, failed)
            };
            let fake = read_then_gate([first], steps);
            let mgr = over(&fake);

            let e = uninstall_absent(&mgr, &id, in_flight).expect_err("absent");

            assert!(matches!(e, Error::NotInstalled { .. }), "{e:?}");
            let mut expected = vec![read_call(&id)];
            if in_flight == RunInFlight::Stop {
                expected.push(stop_call(&id));
            }
            expected.push(reload_call());
            expected.extend(cleared_job(&id, failed));
            assert_eq!(calls_of(&fake), expected, "{in_flight:?}, failed: {failed}");
            assert_eq!(standin_text(&id), None, "{in_flight:?}, failed: {failed}");
        }
    }
}

/// `Leave` leaves a stand-in whose run has a process, and the run with it: one read and nothing else.
#[skuld::test]
fn leaving_an_absent_id_whose_standin_has_a_run_in_flight_changes_nothing(#[fixture(systemd_group)] _group: &Group) {
    for (active, sub) in [("activating", "start"), ("active", "running")] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        seed_standin(&id, "15", "1min 30s");
        let from = standin_path(&id).display().to_string();
        let fake = read_then_gate([unit_state(active, sub, "loaded", &from, "15", "1min 30s")], []);
        let mgr = over(&fake);

        let e = uninstall_absent(&mgr, &id, RunInFlight::Leave).expect_err("absent");

        assert!(matches!(e, Error::NotInstalled { .. }), "{e:?}");
        assert_eq!(
            fake.calls(),
            [read_call(&id)],
            "{active}: no gate for a plan that changes nothing"
        );
        assert_eq!(standin_text(&id), Some(default_standin(&id)));
    }
}

/// `install` of the id.
#[skuld::test]
fn an_install_removes_a_standin_when_the_run_has_no_process(#[fixture(systemd_group)] _group: &Group) {
    for failed in [false, true] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        let spec = task_spec(&id, "/bin/a", SCHEDULE);
        seed_standin(&id, "15", "1min 30s");
        let mut steps = vec![read_of(&id, failed), reload()];
        steps.extend(read_after_reload(failed));
        steps.push(reload());
        let fake = gate_then(steps);
        let mgr = over(&fake);

        let outcome = install(&mgr, &spec);

        assert_eq!(outcome, Outcome::Create);
        let mut expected = vec![read_call(&id), reload_call()];
        expected.extend(cleared_job(&id, failed));
        expected.push(reload_call());
        assert_eq!(
            calls_of(&fake),
            expected,
            "the install's own reload comes after the clearing"
        );
        assert_eq!(standin_text(&id), None, "failed: {failed}");
        assert_eq!(
            text_of(&id, UnitKind::Service),
            Some(units_of(&spec).service),
            "and the unit is written"
        );
    }
}

/// An `install` of the id is not refused while the left run lives, and leaves the stand-in: systemd adopts
/// the process under the new definition. It never stops the run.
#[skuld::test]
fn an_install_over_a_left_run_leaves_the_standin_and_is_not_refused(#[fixture(systemd_group)] _group: &Group) {
    for (active, sub) in [("activating", "start"), ("active", "running")] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        let spec = task_spec(&id, "/bin/a", SCHEDULE);
        seed_standin(&id, "15", "1min 30s");
        let fake = gate_then([state(&id, active, sub), reload()]);
        let mgr = over(&fake);

        let outcome = install(&mgr, &spec);

        assert_eq!(outcome, Outcome::Create);
        assert!(!calls_of(&fake).iter().any(|c| c[0] == "stop" || c[0] == "reset-failed"));
        assert_eq!(standin_text(&id), Some(default_standin(&id)), "{active}");
    }
}

/// An `install` over an id whose job file is installed finds a stand-in of ours stale: the installed file outranks
/// it, so it is removed whatever the run is doing, with nothing read and nothing cleared (a failed run is the job's).
#[skuld::test]
fn an_install_over_an_installed_job_removes_a_standin_of_ours_and_reads_nothing(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    let spec = task_spec(&id, "/bin/a", SCHEDULE);
    let units = units_of(&spec);
    seed(&id, UnitKind::Service, &units.service);
    seed_standin(&id, "15", "1min 30s");
    let fake = gate_then([reload(), reload()]);
    let mgr = over(&fake);

    let outcome = install(&mgr, &spec);

    assert!(matches!(outcome, Outcome::Update { .. }), "{outcome:?}");
    assert_eq!(calls_of(&fake), [reload_call(), reload_call()]);
    assert_eq!(standin_text(&id), None);
    assert_eq!(text_of(&id, UnitKind::Timer), units.timer, "and the timer is written");
}

/// With no stand-in of ours an `install` asks nothing of systemd about a run: only the units are written.
#[skuld::test]
fn an_install_with_no_standin_of_ours_reads_nothing(#[fixture(systemd_group)] _group: &Group) {
    for foreign in [false, true] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        let spec = task_spec(&id, "/bin/a", SCHEDULE);
        if foreign {
            seed_foreign_at(&id);
        }
        let fake = gate_then([reload()]);
        let mgr = over(&fake);

        install(&mgr, &spec);

        assert_eq!(calls_of(&fake), [reload_call()], "foreign: {foreign}");
        assert_eq!(standin_text(&id).is_some(), foreign);
    }
}

fn install(mgr: &Systemd, spec: &DaemonSpec) -> Outcome {
    try_install(mgr, spec).expect("install")
}

fn try_install(mgr: &Systemd, spec: &DaemonSpec) -> crate::error::Result<Outcome> {
    flow::install(
        mgr,
        spec,
        false,
        &mut Backend::reserve(mgr, &[crate::manager::Step::Install], crate::manager::Budget::Unbounded)
            .expect("reserve"),
    )
}

// The absent id =======================================================================================================

/// Nothing of goetia's at the id and nothing loaded: one read, whichever choice, and the answer is "not
/// installed".
#[skuld::test]
fn uninstalling_an_absent_id_with_nothing_held_reads_once_and_changes_nothing(
    #[fixture(systemd_group)] _group: &Group,
) {
    for in_flight in [RunInFlight::Stop, RunInFlight::Leave] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        let fake = read_then_gate([not_loaded()], []);
        let mgr = over(&fake);

        let e = uninstall_absent(&mgr, &id, in_flight).expect_err("absent");

        assert!(matches!(e, Error::NotInstalled { .. }), "{e:?}");
        assert_eq!(calls_of(&fake), [read_call(&id)], "{in_flight:?}");
        assert!(
            fake.calls().len() == 1,
            "no version gate for a read: {:?}",
            fake.calls()
        );
    }
}

/// Where no manager can be asked nothing is read, and the answer is "not installed", as it was before a
/// definition systemd holds could be asked about.
#[skuld::test]
fn uninstalling_an_absent_id_where_no_manager_can_be_asked_reads_nothing(#[fixture(systemd_group)] _group: &Group) {
    for in_flight in [RunInFlight::Stop, RunInFlight::Leave] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        let fake = Fake::new([]);
        let mgr = over_host(&fake, unbooted);

        let e = uninstall_absent(&mgr, &id, in_flight).expect_err("absent");

        assert!(matches!(e, Error::NotInstalled { .. }), "{in_flight:?}: {e:?}");
        assert!(fake.calls().is_empty(), "{in_flight:?}: {:?}", fake.calls());
    }
}

/// A host that shows nothing but whose `systemctl` says it ignored the request is a host with no manager too.
#[skuld::test]
fn uninstalling_an_absent_id_where_systemctl_says_it_asked_no_manager_is_not_installed(
    #[fixture(systemd_group)] _group: &Group,
) {
    for in_flight in [RunInFlight::Stop, RunInFlight::Leave] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        let fake = Fake::new([reply(
            &["show"],
            exited(0, "", "Running in chroot, ignoring command 'show'\n"),
        )]);
        let mgr = over(&fake);

        let e = uninstall_absent(&mgr, &id, in_flight).expect_err("absent");

        assert!(matches!(e, Error::NotInstalled { .. }), "{in_flight:?}: {e:?}");
        assert_eq!(calls_of(&fake), [read_call(&id)], "{in_flight:?}");
    }
}

/// An id that is installed asks the manager as every `uninstall` does: no manager is the refusal, not an
/// answer of "not installed".
#[skuld::test]
fn uninstalling_an_installed_id_where_no_manager_can_be_asked_is_refused(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    installed(&id, None);
    let fake = Fake::new([]);
    let mgr = over_host(&fake, unbooted);
    let snapshot = marked(&mgr, &id);

    let e = mgr
        .uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect_err("no manager");

    assert!(matches!(e, Error::NoManager { .. }), "{e:?}");
    assert!(unit_path(&id, UnitKind::Service).exists(), "nothing was removed");
}

/// systemd holds a definition loaded from goetia's own path whose file is gone (a `Leave` uninstall whose
/// reload failed): the reload is made before the answer, whichever the choice, and nothing is stopped or
/// written for it, whatever state it is in.
#[skuld::test]
fn uninstalling_an_absent_id_whose_definition_systemd_still_holds_reloads_and_nothing_else(
    #[fixture(systemd_group)] _group: &Group,
) {
    for in_flight in [RunInFlight::Stop, RunInFlight::Leave] {
        for (active, sub) in [
            ("active", "running"),
            ("activating", "start"),
            ("activating", "auto-restart"),
            ("inactive", "dead"),
        ] {
            let id = fresh_id("systemd");
            let _left = Leftovers::new(&id);
            let fake = read_then_gate([state(&id, active, sub)], [reload()]);
            let mgr = over(&fake);

            let e = uninstall_absent(&mgr, &id, in_flight).expect_err("absent");

            assert!(matches!(e, Error::NotInstalled { .. }), "{e:?}");
            assert_eq!(
                calls_of(&fake),
                [read_call(&id), reload_call()],
                "{in_flight:?} {active} {sub}"
            );
            assert_eq!(standin_text(&id), None);
        }
    }
}

/// A reload that fails is the call's error: "not installed" would say the definition is gone.
#[skuld::test]
fn a_failed_reload_for_a_held_definition_is_the_calls_error(#[fixture(systemd_group)] _group: &Group) {
    for in_flight in [RunInFlight::Stop, RunInFlight::Leave] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        let fake = read_then_gate(
            [state(&id, "active", "running")],
            [reply(&["daemon-reload"], exited(1, "", "Failed to reload"))],
        );
        let mgr = over(&fake);

        let e = uninstall_absent(&mgr, &id, in_flight).expect_err("the reload failed");

        assert!(matches!(e, Error::Command { .. }), "{in_flight:?}: {e:?}");
    }
}

/// Only a definition loaded from goetia's own path counts: one from another path, or not loaded, is not
/// ours to reload.
#[skuld::test]
fn a_definition_from_another_path_or_none_is_not_reloaded(#[fixture(systemd_group)] _group: &Group) {
    for (load, fragment) in [
        ("loaded", "/usr/lib/systemd/system/x.service"),
        ("loaded", "/run/systemd/system/x.service"),
        ("not-found", ""),
        ("masked", "/dev/null"),
    ] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        let fake = read_then_gate([unit_state("active", "running", load, fragment, "15", "1min 30s")], []);
        let mgr = over(&fake);

        let e = uninstall_absent(&mgr, &id, RunInFlight::Leave).expect_err("absent");

        assert!(matches!(e, Error::NotInstalled { .. }), "{e:?}");
        assert_eq!(calls_of(&fake), [read_call(&id)], "{load} {fragment}");
    }
}

/// Held only when the file is gone: a definition loaded from the id's path whose file is there is not a
/// definition held for a file that is gone, and is not reloaded.
#[skuld::test]
fn a_definition_whose_file_is_there_is_not_held_for_a_file_that_is_gone(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    seed(&id, UnitKind::Service, "[Unit]\nDescription=somebody else's\n");
    let fake = read_then_gate([state(&id, "active", "running")], []);
    let mgr = over(&fake);

    let result = Backend::uninstall_absent(&mgr, &Id::try_from(id.as_str()).expect("an id"), RunInFlight::Leave);

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(calls_of(&fake), [read_call(&id)]);
}

/// A stand-in that stays, with the definition still held from goetia's path (the retry after a failed
/// reload of a `Leave` that wrote it): the reload is made and the stand-in and its run stay.
#[skuld::test]
fn a_retry_after_a_failed_reload_reloads_and_leaves_the_standin_and_its_run(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    seed_standin(&id, "15", "1min 30s");
    let fake = read_then_gate([state(&id, "activating", "start")], [reload()]);
    let mgr = over(&fake);

    let e = uninstall_absent(&mgr, &id, RunInFlight::Leave).expect_err("absent");

    assert!(matches!(e, Error::NotInstalled { .. }), "{e:?}");
    assert_eq!(calls_of(&fake), [read_call(&id), reload_call()]);
    assert_eq!(standin_text(&id), Some(default_standin(&id)));
}

/// With `Stop` the stand-in's run is stopped as rule 2 says, and the stand-in and the held definition make one
/// reload.
#[skuld::test]
fn stopping_an_absent_ids_standin_whose_definition_is_also_held_makes_one_reload(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    seed_standin(&id, "15", "1min 30s");
    let fake = read_then_gate(
        [state(&id, "active", "running")],
        [enqueued("stop", 3), reload(), removed_unit(false)],
    );
    let mgr = over(&fake);

    let e = uninstall_absent(&mgr, &id, RunInFlight::Stop).expect_err("absent");

    assert!(matches!(e, Error::NotInstalled { .. }), "{e:?}");
    assert_eq!(
        calls_of(&fake),
        [read_call(&id), stop_call(&id), reload_call(), read_call(&id)]
    );
    assert_eq!(standin_text(&id), None);
}

/// A stand-in removed and a definition held make one reload.
#[skuld::test]
fn a_removed_standin_and_a_held_definition_make_one_reload(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    seed_standin(&id, "15", "1min 30s");
    let fake = read_then_gate([state(&id, "inactive", "dead")], [reload(), removed_unit(false)]);
    let mgr = over(&fake);

    let e = uninstall_absent(&mgr, &id, RunInFlight::Leave).expect_err("absent");

    assert!(matches!(e, Error::NotInstalled { .. }), "{e:?}");
    assert_eq!(calls_of(&fake), [read_call(&id), reload_call(), read_call(&id)]);
    assert_eq!(standin_text(&id), None);
}

/// A held definition that is a restart waiting is reloaded and no more: no read after it, no `reset-failed`,
/// since the files were not removed by this call.
#[skuld::test]
fn a_held_definition_whose_restart_is_waiting_is_only_reloaded(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    let fake = read_then_gate([state(&id, "activating", "auto-restart")], [reload()]);
    let mgr = over(&fake);

    let e = uninstall_absent(&mgr, &id, RunInFlight::Leave).expect_err("absent");

    assert!(matches!(e, Error::NotInstalled { .. }), "{e:?}");
    assert_eq!(calls_of(&fake), [read_call(&id), reload_call()]);
}

/// A file at the stand-in's path that is not goetia's is not goetia's to stop or remove: the read is made, the
/// file is untouched.
#[skuld::test]
fn an_absent_ids_foreign_runtime_unit_is_left_alone(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    seed_foreign_at(&id);

    for in_flight in [RunInFlight::Stop, RunInFlight::Leave] {
        let fake = read_then_gate([not_loaded()], []);
        let mgr = over(&fake);

        let e = uninstall_absent(&mgr, &id, in_flight).expect_err("absent");

        assert!(matches!(e, Error::NotInstalled { .. }), "{e:?}");
        assert_eq!(calls_of(&fake), [read_call(&id)], "{in_flight:?}: no stop, no removal");
        assert_eq!(standin_text(&id).as_deref(), Some(seed_foreign()));
    }
}

// The clearing after the reload =======================================================================================

/// A timer alone's job unit is somebody's or nobody's, never a file this call removed: a `failed` run of it is
/// neither read after the reload nor cleared, while the timer, which was removed, is.
#[skuld::test]
fn a_timer_alone_clears_its_failed_timer_and_never_touches_the_job_unit(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    let spec = task_spec(&id, "/bin/a", SCHEDULE);
    let snapshot = timer_alone(&id, &spec);
    let fake = gate_then([
        disabled(),
        state(&id, "failed", "failed"),
        reload(),
        removed_unit(true),
        reset_failed(),
    ]);
    let mgr = over(&fake);

    mgr.uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect("uninstall");

    assert_eq!(
        calls_of(&fake),
        [
            disable_timer_call(&id),
            read_call(&id),
            reload_call(),
            timer_read_call(&id),
            timer_reset_call(&id)
        ]
    );
}

/// What the error says to do, one hint after another.
fn advice(e: &Error) -> String {
    let hints: Vec<String> = e.hints().iter().map(ToString::to_string).collect();
    hints.join(". ")
}

/// The hint for a service unit whose listing is not known.
fn clearing_of_a_service(id: &str) -> String {
    format!(
        "If `systemctl list-units --all {id}.service` lists it as failed, run `systemctl reset-failed {id}.service`. \
         If as activating `auto-restart` or `auto-restart-queued`, run `systemctl stop {id}.service`"
    )
}

/// The words of the error a failed clearing is: the daemon is uninstalled, the unit is named with the command
/// that clears it by hand, and a re-run of the uninstall, which removes nothing and so clears nothing, is not
/// offered.
fn assert_failed_state_left(e: &Error, id: &str, unit: &str) {
    let Error::Step { what, .. } = e else {
        panic!("a step that could not finish: {e:?}");
    };
    assert!(what.contains(&format!("`{id}` is uninstalled")), "{what}");
    assert!(!what.contains("systemctl"), "{what}");
    let advice = advice(e);
    assert!(advice.contains(&format!("`systemctl reset-failed {unit}`")), "{advice}");
    assert!(!advice.contains("again"), "{advice}");
}

/// A `reset-failed` that fails is the call's error, with the daemon uninstalled: its files are gone and the
/// reload was made. The error is led by what is true and names the command that clears the unit.
#[skuld::test]
fn a_failed_reset_failed_is_the_calls_error_and_the_daemon_is_uninstalled(#[fixture(systemd_group)] _group: &Group) {
    for in_flight in [RunInFlight::Stop, RunInFlight::Leave] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        installed(&id, None);
        let first = match in_flight {
            RunInFlight::Stop => enqueued("stop", 3),
            RunInFlight::Leave => state(&id, "failed", "failed"),
        };
        let refused = reply(
            &["reset-failed"],
            exited(1, "", "Failed to reset failed state of unit x.service: Access denied"),
        );
        let fake = gate_then([first, reload(), removed_unit(true), refused]);
        let mgr = over(&fake);
        let snapshot = marked(&mgr, &id);

        let e = mgr
            .uninstall_units(snapshot, in_flight, &mut held(&mgr))
            .expect_err("the clearing failed");

        assert_failed_state_left(&e, &id, &format!("{id}.service"));
        assert!(
            matches!(&e, Error::Step { source, .. } if matches!(**source, Error::Command { .. })),
            "{e:?}"
        );
        assert_eq!(calls_of(&fake).last(), Some(&reset_call(&id)), "{in_flight:?}");
        assert!(paths(&id).iter().all(|p| !p.exists()), "{in_flight:?}: uninstalled");
    }
}

/// A stop of a waiting restart left with no file that fails is reported as a failed clearing is: the daemon is
/// uninstalled, and the error names what clears the unit by hand, `reset-failed` too, since the restart's timer may
/// have failed it before the stop.
#[skuld::test]
fn a_refused_stop_of_a_waiting_restart_is_the_calls_error_and_the_daemon_is_uninstalled(
    #[fixture(systemd_group)] _group: &Group,
) {
    for sub in ["auto-restart", "auto-restart-queued"] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        seed(&id, UnitKind::Service, &units_of(&service_spec(&id)).service);
        let refused = reply(&["stop"], exited(1, "", "Failed to stop x.service: Access denied"));
        let fake = gate_then([
            state(&id, "activating", sub),
            disabled(),
            reload(),
            restarting(sub, 0),
            refused,
        ]);
        let mgr = over(&fake);
        let snapshot = marked(&mgr, &id);

        let e = mgr
            .uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
            .expect_err("the stop failed");

        let Error::Step { what, source, .. } = &e else {
            panic!("{sub}: a step that could not finish: {e:?}");
        };
        assert!(what.contains(&format!("`{id}` is uninstalled")), "{what}");
        assert_eq!(e.hints(), [Hint::new(clearing_of_a_service(&id))], "{sub}");
        assert!(matches!(**source, Error::Command { .. }), "{e:?}");
        assert_eq!(calls_of(&fake).last(), Some(&stop_call(&id)), "{sub}");
        assert!(!unit_path(&id, UnitKind::Service).exists(), "{sub}: uninstalled");
    }
}

/// A waiting restart that the read after its stop still shows waiting, with no file and no process, is the call's
/// error: the daemon is uninstalled, the unit may still be listed, and the error names the commands that unlist it, the
/// restart's timer having perhaps failed it meanwhile. The stop is sent once.
#[skuld::test]
fn a_stop_of_a_waiting_restart_that_did_not_take_is_the_calls_error(#[fixture(systemd_group)] _group: &Group) {
    for sub in ["auto-restart", "auto-restart-queued"] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        seed(&id, UnitKind::Service, &units_of(&service_spec(&id)).service);
        let fake = gate_then([
            state(&id, "activating", sub),
            disabled(),
            reload(),
            restarting(sub, 0),
            enqueued("stop", 7),
            restarting(sub, 0),
        ]);
        let mgr = over(&fake);
        let snapshot = marked(&mgr, &id);

        let e = mgr
            .uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
            .expect_err("the restart still waits");

        let Error::Step { what, source, .. } = &e else {
            panic!("{sub}: a step that could not finish: {e:?}");
        };
        assert!(what.contains(&format!("`{id}` is uninstalled")), "{what}");
        assert!(what.contains("may still be listed as activating"), "{what}");
        assert_eq!(e.hints(), [Hint::new(clearing_of_a_service(&id))], "{sub}");
        assert!(matches!(**source, Error::StopUnconfirmed { .. }), "{e:?}");
        assert_eq!(
            calls_of(&fake)[3..],
            [read_call(&id), stop_call(&id), read_call(&id)],
            "{sub}: one stop"
        );
        assert!(!unit_path(&id, UnitKind::Service).exists(), "{sub}: uninstalled");
    }
}

/// A `reset-failed` or a stop of the clearing whose `systemctl` was lost may have reached the manager: the error
/// stays in doubt (exit 4), and says the unit may still be listed, never that it is. After a stop, the restart's
/// timer may have failed the unit first, so `reset-failed` is named too.
#[skuld::test]
fn a_clearing_in_doubt_says_the_unit_may_still_be_listed(#[fixture(systemd_group)] _group: &Group) {
    for verb in ["reset-failed", "stop"] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        seed(&id, UnitKind::Service, &units_of(&service_spec(&id)).service);
        let read = match verb {
            "reset-failed" => removed_unit(true),
            _ => restarting("auto-restart", 0),
        };
        let fake = gate_then([
            state(&id, "activating", "auto-restart"),
            disabled(),
            reload(),
            read,
            fail(&[verb], lost(false)),
        ]);
        let mgr = over(&fake);
        let snapshot = marked(&mgr, &id);

        let e = mgr
            .uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
            .expect_err("the clearing was lost");

        assert!(matches!(e, Error::RequestInDoubt { .. }), "{verb}: {e:?}");
        let message = e.to_string();
        assert!(message.contains(&format!("`{id}` is uninstalled")), "{message}");
        assert!(message.contains("may still be listed"), "{message}");
        let clearing = match verb {
            "reset-failed" => format!("Run `systemctl reset-failed {id}.service` to clear it"),
            _ => clearing_of_a_service(&id),
        };
        assert_eq!(e.hints(), [Hint::new(clearing)], "{verb}");
        assert!(!message.contains("stays listed"), "{message}");
    }
}

/// A read that fails after the reload is the same error: goetia cannot tell whether the unit is failed. The unit
/// after it is still read and cleared, and both failures are reported.
#[skuld::test]
fn a_failed_read_after_the_reload_is_the_calls_error_and_the_other_unit_is_still_cleared(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    installed(&id, SCHEDULE);
    let unreadable = reply(&["show"], exited(1, "", "Failed to connect to bus"));
    let refused = reply(&["reset-failed"], exited(1, "", "Access denied"));
    let fake = gate_then([
        disabled(),
        enqueued("stop", 3),
        reload(),
        unreadable,
        removed_unit(true),
        refused,
    ]);
    let mgr = over(&fake);
    let snapshot = marked(&mgr, &id);

    let e = mgr
        .uninstall_units(snapshot, RunInFlight::Stop, &mut held(&mgr))
        .expect_err("the clearing failed");

    let calls = calls_of(&fake);
    assert_eq!(
        calls[calls.len() - 3..],
        [read_call(&id), timer_read_call(&id), timer_reset_call(&id)],
        "the timer is read and cleared though the job's read failed"
    );
    let Error::Both { first, then } = &e else {
        panic!("both failures are the error: {e:?}");
    };
    assert_failed_state_left(first, &id, &format!("{id}.service"));
    assert!(
        advice(first).contains(&format!("`systemctl stop {id}.service`")),
        "a service's remedy names the stop of a waiting restart: {first:?}"
    );
    assert_failed_state_left(then, &id, &format!("{id}.timer"));
    assert!(paths(&id).iter().all(|p| !p.exists()), "uninstalled");
}

/// The read after the stop of a waiting restart that fails is a failed read too: the stop was made, and the timer
/// may have failed the unit before it, so the error names what clears that.
#[skuld::test]
fn a_failed_read_after_the_stop_of_a_waiting_restart_is_the_calls_error(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    seed(&id, UnitKind::Service, &units_of(&service_spec(&id)).service);
    let fake = gate_then([
        state(&id, "activating", "auto-restart-queued"),
        disabled(),
        reload(),
        restarting("auto-restart-queued", 0),
        enqueued("stop", 7),
        reply(&["show"], exited(1, "", "Failed to connect to bus")),
    ]);
    let mgr = over(&fake);
    let snapshot = marked(&mgr, &id);

    let e = mgr
        .uninstall_units(snapshot, RunInFlight::Leave, &mut held(&mgr))
        .expect_err("the read failed");

    assert_failed_state_left(&e, &id, &format!("{id}.service"));
    assert_eq!(
        calls_of(&fake)[3..],
        [read_call(&id), stop_call(&id), read_call(&id)],
        "the stop was made before the read that failed"
    );
}

/// A reload that fails is the call's error: no unit is read or cleared after it, since the manager may still hold
/// what the removal was meant to drop. A re-run finds nothing to remove and clears nothing, so the error says what
/// was removed and names the commands that clear each removed unit by hand once the manager has reloaded. A reload
/// in doubt stays in doubt (exit 4).
#[skuld::test]
fn a_failed_reload_names_what_clears_each_removed_unit_and_nothing_is_cleared_after_it(
    #[fixture(systemd_group)] _group: &Group,
) {
    for in_doubt in [false, true] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        installed(&id, SCHEDULE);
        let failed = if in_doubt {
            fail(&["daemon-reload"], lost(false))
        } else {
            reply(&["daemon-reload"], exited(1, "", "Failed to reload"))
        };
        let fake = gate_then([disabled(), enqueued("stop", 3), failed]);
        let mgr = over(&fake);
        let snapshot = marked(&mgr, &id);

        let e = mgr
            .uninstall_units(snapshot, RunInFlight::Stop, &mut held(&mgr))
            .expect_err("the reload failed");

        if in_doubt {
            assert!(matches!(e, Error::RequestInDoubt { .. }), "{e:?}");
        } else {
            assert!(
                matches!(&e, Error::Step { source, .. } if matches!(**source, Error::Command { .. })),
                "{e:?}"
            );
        }
        let message = e.report().to_string();
        assert!(message.contains(&format!("`{id}` is uninstalled")), "{message}");
        assert_eq!(e.hints()[0], Hint::new("Run `systemctl daemon-reload` first"));
        for unit in [format!("{id}.service"), format!("{id}.timer")] {
            assert!(
                message.contains(&format!("`systemctl reset-failed {unit}`")),
                "{message}"
            );
        }
        assert!(message.contains(&format!("`systemctl stop {id}.service`")), "{message}");
        assert!(!message.contains(&format!("`systemctl stop {id}.timer`")), "{message}");
        assert_eq!(calls_of(&fake).last(), Some(&reload_call()), "in doubt: {in_doubt}");
        assert!(paths(&id).iter().all(|p| !p.exists()), "in doubt: {in_doubt}: removed");
    }
}

/// A removal of the job that fails after the timer's file was removed ends the call there, with no reload: the
/// error says the timer's file is gone and names the commands that clear the timer by hand, which a re-run does not.
/// It says the job's removal failed, and claims nothing of what the job's path holds: the removal's own error does.
#[skuld::test]
fn a_failed_removal_of_the_job_after_the_timers_names_what_clears_the_timer(#[fixture(systemd_group)] _group: &Group) {
    for case in ["ours", "foreign", "vanished"] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        installed(&id, SCHEDULE);
        let job = unit_path(&id, UnitKind::Service);
        let replaced = job.clone();
        let other = units_of(&service_spec(&id)).service;
        let fake = gate_then([
            disabled(),
            enqueued("stop", 3).then(move || match case {
                "ours" => std::fs::write(&replaced, other).expect("replace the job with another of goetia's"),
                "foreign" => std::fs::write(&replaced, seed_foreign()).expect("replace the job with a stranger's"),
                _ => std::fs::remove_file(&replaced).expect("remove the job"),
            }),
        ]);
        let mgr = over(&fake);
        let snapshot = marked(&mgr, &id);

        let e = mgr
            .uninstall_units(snapshot, RunInFlight::Stop, &mut held(&mgr))
            .expect_err("the job changed");

        assert!(
            matches!(e.cause(), Error::ConcurrentChange { path: Some(path), .. } if *path == job),
            "{case}: {e:?}"
        );
        let message = e.report().to_string();
        assert!(
            message.contains(&format!("`{id}.timer` is removed")),
            "{case}: {message}"
        );
        assert!(
            message.contains(&format!("the removal of the file of `{id}.service` failed")),
            "{case}: {message}"
        );
        assert!(
            !message.contains("still installed"),
            "{case}: no guess at the job: {message}"
        );
        assert_eq!(e.hints()[0], Hint::new("Run `systemctl daemon-reload` first"), "{case}");
        assert!(
            message.contains(&format!("`systemctl reset-failed {id}.timer`")),
            "{case}: {message}"
        );
        assert!(
            !message.contains(&format!("reset-failed {id}.service")),
            "{case}: only the timer was removed: {message}"
        );
        assert!(
            !unit_path(&id, UnitKind::Timer).exists(),
            "{case}: the timer's file is gone"
        );
        assert_eq!(calls_of(&fake).last(), Some(&stop_call(&id)), "{case}: no reload");
    }
}

/// A stand-in removed by an `install` or the sweep of an absent id is no uninstalled daemon: the words say what
/// was removed.
#[skuld::test]
fn a_failed_clearing_of_a_removed_standin_does_not_say_the_daemon_is_uninstalled(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    seed_standin(&id, "15", "1min 30s");
    let refused = reply(&["reset-failed"], exited(1, "", "Access denied"));
    let fake = read_then_gate([read_of(&id, true)], [reload(), removed_unit(true), refused]);

    let e = uninstall_absent(&over(&fake), &id, RunInFlight::Leave).expect_err("the clearing failed");

    let Error::Step { what, .. } = &e else {
        panic!("a step that could not finish: {e:?}");
    };
    assert_eq!(
        e.hints(),
        [Hint::new(format!(
            "Run `systemctl reset-failed {id}.service` to clear it"
        ))]
    );
    assert!(!what.contains("is uninstalled"), "{what}");
    assert_eq!(standin_text(&id), None);
}

/// An uninstall that left a drop-in directory behind is not a whole one: a clearing that fails beside it does not
/// say the daemon is uninstalled.
#[skuld::test]
fn a_failed_clearing_beside_a_failed_removal_does_not_say_the_daemon_is_uninstalled(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    installed(&id, None);
    // `remove_dir_all` of a regular file fails.
    let blocked = dropin_dir(&id, UnitKind::Service);
    let _blocked = FileGuard::new(blocked.clone());
    std::fs::write(&blocked, "not a directory").expect("seed");
    let refused = reply(&["reset-failed"], exited(1, "", "Access denied"));
    let fake = gate_then([enqueued("stop", 3), reload(), removed_unit(true), refused]);
    let mgr = over(&fake);
    let snapshot = marked(&mgr, &id);

    let e = mgr
        .uninstall_units(snapshot, RunInFlight::Stop, &mut held(&mgr))
        .expect_err("the removal and the clearing failed");

    let report = e.report().to_string();
    assert!(report.contains(&blocked.display().to_string()), "{report}");
    assert!(
        report.contains(&format!("`systemctl reset-failed {id}.service`")),
        "{report}"
    );
    assert!(report.contains(&format!("`{id}` is partly uninstalled")), "{report}");
    assert!(!report.contains("is uninstalled"), "{report}");
}

/// An `install` over a stand-in goes on when the clearing after its reload fails, whether the read or the
/// `reset-failed` is what failed: the stand-in is removed and the units are written, as the install was asked.
#[skuld::test]
fn an_install_whose_clearing_fails_still_writes_its_units(#[fixture(systemd_group)] _group: &Group) {
    let unreadable = || reply(&["show"], exited(1, "", "Failed to connect to bus"));
    let refused = || reply(&["reset-failed"], exited(1, "", "Access denied"));
    for clearing in [vec![unreadable()], vec![removed_unit(true), refused()]] {
        let id = fresh_id("systemd");
        let _left = Leftovers::new(&id);
        let spec = task_spec(&id, "/bin/a", SCHEDULE);
        seed_standin(&id, "15", "1min 30s");
        let mut steps = vec![read_of(&id, true), reload()];
        steps.extend(clearing);
        steps.push(reload());
        let fake = gate_then(steps);
        let mgr = over(&fake);

        let outcome = install(&mgr, &spec);

        assert_eq!(outcome, Outcome::Create);
        assert_eq!(standin_text(&id), None);
        assert_eq!(
            text_of(&id, UnitKind::Service),
            Some(units_of(&spec).service),
            "the unit is written"
        );
    }
}

/// An `install` whose reload after removing a stand-in fails is that error, and writes no unit: the manager may still
/// hold the stand-in's definition.
#[skuld::test]
fn an_install_whose_reload_after_the_standin_fails_is_that_error_and_writes_no_unit(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    let spec = task_spec(&id, "/bin/a", SCHEDULE);
    seed_standin(&id, "15", "1min 30s");
    let fake = gate_then([
        read_of(&id, false),
        reply(&["daemon-reload"], exited(1, "", "Failed to reload")),
    ]);
    let mgr = over(&fake);

    let e = try_install(&mgr, &spec).expect_err("the reload failed");

    assert!(matches!(e.cause(), Error::Command { .. }), "{e:?}");
    assert_eq!(calls_of(&fake), [read_call(&id), reload_call()]);
    assert_eq!(standin_text(&id), None, "the stand-in was removed");
    assert_eq!(text_of(&id, UnitKind::Service), None, "no unit is written");
    assert_eq!(text_of(&id, UnitKind::Timer), None, "no unit is written");
}

/// The clearing failure an `install` goes on past is handed back for its warning, which names the unit, the
/// command that clears it, and what the call removed.
#[skuld::test]
fn an_installs_failed_clearing_is_handed_back_as_its_warning(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    seed_standin(&id, "15", "1min 30s");
    let refused = reply(&["reset-failed"], exited(1, "", "Access denied"));
    let fake = read_then_gate([read_of(&id, true)], [reload(), removed_unit(true), refused]);
    let mgr = over(&fake);

    let warning = mgr
        .release_standin(&id, false, &mut held(&mgr))
        .expect("the stand-in is released")
        .expect("the clearing failed");

    let Error::Step { what, .. } = &warning else {
        panic!("a step that could not finish: {warning:?}");
    };
    assert_eq!(
        warning.hints(),
        [Hint::new(format!(
            "Run `systemctl reset-failed {id}.service` to clear it"
        ))]
    );
    assert!(what.contains("stand-in"), "{what}");
    assert_eq!(calls_of(&fake).last(), Some(&reset_call(&id)));
    assert_eq!(standin_text(&id), None);
}

// An absent id with a stand-in is not installed =======================================================================

/// The stand-in is a fragment under `/run/systemd/system`, and goetia reads fragments in `/etc/systemd/system`
/// alone: `read`, `list` and `install`'s ownership check all see an id nobody installed.
#[skuld::test]
fn an_absent_id_with_a_standin_reads_as_not_installed_everywhere(#[fixture(systemd_group)] _group: &Group) {
    let id = fresh_id("systemd");
    let _left = Leftovers::new(&id);
    let spec = task_spec(&id, "/bin/a", SCHEDULE);
    seed_standin(&id, "15", "1min 30s");
    let mgr = over(&gate_then([]));

    assert!(
        matches!(
            Backend::read(&mgr, &Id::try_from(id.as_str()).unwrap()),
            Ok(ReadOutcome::Absent)
        ),
        "read"
    );
    let scan = Backend::scan(&mgr);
    assert!(scan.entries.iter().all(|(name, _)| *name != id), "list's entries");
    assert!(
        scan.reported.iter().all(|entry| !format!("{entry:?}").contains(&id)),
        "list's reports: {:?}",
        scan.reported
    );
    assert_eq!(
        flow::preview(&mgr, &spec).expect("preview"),
        Outcome::Create,
        "install's ownership check"
    );
}
