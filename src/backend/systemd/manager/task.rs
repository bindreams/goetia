//! A task is two artifacts, `<id>.service` (its job) and `<id>.timer` (its schedule); this module
//! keeps them as one.
//!
//! # The two artifacts and a crash between them
//!
//! No step of goetia is atomic over two files, so every order below is one whose interruption leaves
//! a state `read` classifies as goetia's and the next `install` repairs:
//!
//! - A create writes the job and then the timer: a crash leaves a job without a timer, which is ours
//!   and regenerates without one.
//! - An update replaces the job and then the timer. A crash between them leaves job B beside timer A,
//!   which regenerates from each artifact's own blob, so it is two unmodified artifacts, an `Update`
//!   and not a `Conflict`.
//! - An update to a definition with a timer, over an id that has none, creates the timer *first*: it
//!   is neither reloaded nor enabled, so it starts nothing, and a name something else holds is
//!   refused before the old job is disabled or replaced. A crash after it leaves a timer of goetia's
//!   (a task's blob) beside the old job (a service's, or a task's that had no schedule): both marked,
//!   so `read` reads the id as ours, regenerates each from its own blob, and the re-run is an `Update`
//!   that finishes the retype.
//! - A timer that is to go (a retype to a service, a schedule dropped) is disarmed and removed
//!   *before* the job is replaced: the other order leaves a timer starting a job that is no longer a
//!   task. A crash between them leaves a job and no timer, as above.
//! - A service that becomes a task is disabled *before* its job is replaced: its `[Install]` is still
//!   there to read, and the link it leaves would run the task at every boot.
//! - `uninstall` disarms the timer, stops the job, and removes the timer before the job: a crash
//!   leaves a job without a timer, still ours.
//! - An update that changes the schedule of a timer that is active or enabled disarms it with
//!   `disable --now` before the write, reloads, and arms it again if it was enabled: an install never
//!   enables a timer goetia reports as disabled. The schedule changes when the old timer's text, or
//!   the text to be written, does not contain the schedule part the generator renders
//!   ([`generate::timer_schedule`]: the `[Timer]` and `[Install]` sections, without `Description=` and
//!   `[X-Goetia]`), or when the update deletes a timer drop-in directory (read only when the schedule
//!   is unchanged). A reload alone would let systemd read a time between the timer's last elapse and
//!   now as missed, and start the job at once. A crash between the disarm and the re-arm leaves the
//!   task disabled: `status` shows it, and `enable` arms it. A failed disarm is armed again too, and
//!   so is any failure or lost race after it: each tries once before the update returns. If that fails
//!   too, the error says the task may not be armed, that `goetia daemon status <id>` shows which, and
//!   that `goetia daemon enable <id>` arms it. A task whose timer is neither active nor enabled has
//!   its changed timer only written, and so does a changed command or name.
//! - Every arm goes through `Systemctl::arm_timer`, which clears the stamp. Disarming clears nothing:
//!   a stamp left by `disable` or by `uninstall` is cleared by the next arm of that id.
//!
//! A timer without its job (a crash of an older goetia, or a hand removal) is ours and unusable: its
//! blob is the error `read` gives it, and `uninstall` removes it.

use std::path::Path;
use std::sync::Arc;

use crate::backend::systemd::generate::{self, Units};
use crate::backend::{Decoded, InstalledService, WriteOutcome};
use crate::blob::Blob;
use crate::decide::Outcome;
use crate::error::{Error, Hint, Result, status_hint};
use crate::manager::flow::NOTHING_TO_ARM;
use crate::manager::{Budget, DaemonStatus, RunInFlight, State, Status, TaskStatus};
use crate::spec::{DaemonKind, DaemonSpec, Id};

use super::discover::{self, foreign_timer_recovery, timer_is_foreign};
use super::standin::{
    self, Call, Clearing, Known, Standin, StandinFile, Target, remove_standin, standin_file, standin_path,
};
use super::systemctl::{Held, TimerArming};
use super::write::{
    CreateOutcome, ReplaceOutcome, create_unit, quarantine_if_still_ours, remove_verified, replace_unit_verified,
};
use super::{
    Systemd, UNIT_DIR, UnitKind, dropin_dir, identity_for, journal, remove_dir_if_present, remove_file_if_present,
    unit_name, unit_path,
};

// Fragment ============================================================================================================

/// A marked timer, as `read` saw it.
pub(super) struct Timer {
    /// The timer's own text, drop-ins not folded in: the identity its replacement and removal verify.
    pub(super) text: String,
    /// The timer's own metadata, which the timer is regenerated from while it decodes.
    pub(super) blob: Decoded,
}

/// What `read` saw of one id beyond its blob: the job's text, and the timer.
pub(super) struct Body {
    /// `None` where the job is missing, which leaves a timer alone at the id.
    pub(super) service: Option<String>,
    pub(super) timer: Option<Timer>,
}

/// A marked id as `read` saw it: its job, and its timer where it has one that is goetia's. The text
/// of each is the identity a later write or removal verifies the file against (see
/// [`replace_unit_verified`] and [`quarantine_if_still_ours`]): content, not inode, since the kernel
/// can reuse an inode number moments after its file is unlinked.
pub(crate) struct Fragment {
    id: Id,
    /// The job's metadata, or why there is none: it will not decode, or the job is missing.
    blob: Decoded,
    body: Body,
}

impl Fragment {
    pub(super) fn new(id: Id, blob: Decoded, body: Body) -> Self {
        Self { id, blob, body }
    }

    /// The job's own text, `None` where the job is missing.
    pub(super) fn service_text(&self) -> Option<&str> {
        self.body.service.as_deref()
    }

    pub(super) fn timer(&self) -> Option<&Timer> {
        self.body.timer.as_ref()
    }

    /// Which kind of daemon the job's metadata says it is: `None` where that is not known.
    pub(super) fn kind(&self) -> Option<DaemonKind> {
        self.blob.as_ref().ok().map(|blob| blob.spec.kind())
    }

    fn is_task(&self) -> bool {
        self.kind() == Some(DaemonKind::Task)
    }

    /// Whether the timer's slot is this id's to read and clear: a timer is there, or the job is a task
    /// that gets one. A service beside no timer of goetia's never reads `<id>.timer.d`.
    pub(super) fn owns_timer_slot(&self) -> bool {
        self.timer().is_some() || self.is_task()
    }
}

impl InstalledService for Fragment {
    fn id(&self) -> &Id {
        &self.id
    }

    fn blob(&self) -> std::result::Result<&Blob, &Arc<Error>> {
        self.blob.as_ref()
    }
}

// regenerate ==========================================================================================================

/// `spec` as `snapshot` would hold it, unmodified: the job from `spec`, and the timer from its own
/// metadata where that decodes (else from `spec`), so that a job and a timer left by two different
/// installs are each unmodified. A job beside no timer regenerates without one, so a missing timer is
/// not drift: install and enable write it.
///
/// Each spec goes through [`generate::units`], which refuses what cannot be written, so a timer is
/// never generated for a spec its job could not be.
pub(super) fn regenerate(spec: &DaemonSpec, snapshot: &Fragment) -> Result<Units> {
    let mut units = generate::units(spec, &identity_for(&spec.common().user)?)?;
    units.timer = match snapshot.timer() {
        None => None,
        Some(Timer { blob: Ok(blob), .. }) => {
            generate::units(&blob.spec, &identity_for(&blob.spec.common().user)?)?.timer
        }
        Some(_) => units.timer,
    };
    Ok(units)
}

// write ===============================================================================================================

/// What an update has to do to the id before the job is replaced.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Before {
    /// The old job is a service that is to become a task: disable it, so its boot link does not run
    /// the task at every boot.
    pub(super) disable_job: bool,
    /// A timer is installed and the new definition has none: disarm and remove it.
    pub(super) drop_timer: bool,
    /// The timer's schedule is to change, in its rendering or by losing its drop-in directory, and the
    /// timer is active or enabled: disarm it before the write (see [`Systemd::update_units`]).
    pub(super) disarm_timer: bool,
    /// The disarmed timer was enabled: arm it after the reload. One that was only active is left
    /// disarmed, as goetia reports it.
    pub(super) rearm_timer: bool,
}

/// What `update_units` has to do before it replaces the job. `timer_dropins`: the id's timer has a
/// drop-in in the directory the update deletes. `arming`: how the timer stands. Each is asked only when
/// the update replaces a timer by a timer; `timer_dropins` only when the schedule is unchanged, `arming`
/// only when the timer changes. `arming` reads a timer systemd has not loaded as not armed
/// ([`TimerArming::default`]): it was written and never loaded, so it cannot be active.
///
/// The timers are compared as the reload acts on them: the schedule is unchanged when the old timer's
/// text and the text to be written both contain [`generate::timer_schedule`], as launchd's
/// `changes_loaded_job` compares plists. A changed command or a goetia upgrade rewrites the timer's
/// metadata and not its schedule.
pub(super) fn before_replacing(
    old: &Fragment,
    new: &Units,
    spec: &DaemonSpec,
    timer_dropins: impl FnOnce() -> Result<bool>,
    arming: impl FnOnce() -> Result<TimerArming>,
) -> Result<Before> {
    let timer_changes = match (old.timer(), new.timer.as_deref(), generate::timer_schedule(spec)) {
        (Some(old), Some(new), Some(schedule)) => {
            !(old.text.contains(&schedule) && new.contains(&schedule)) || timer_dropins()?
        }
        _ => false,
    };
    // The catch-up a reload makes depends on the timer running; whether goetia arms it again, on
    // whether it reports it enabled.
    let timer = if timer_changes {
        arming()?
    } else {
        TimerArming::default()
    };
    Ok(Before {
        disable_job: old.kind() == Some(DaemonKind::Service) && spec.kind() == DaemonKind::Task,
        drop_timer: old.timer().is_some() && new.timer.is_none(),
        disarm_timer: timer.active || timer.enabled,
        rearm_timer: timer.enabled,
    })
}

impl Systemd {
    /// A create: the job, then the timer, each never replacing a file; then one reload.
    pub(super) fn create_units(&self, id: &str, units: &Units, held: &mut Held) -> Result<WriteOutcome> {
        if let CreateOutcome::Raced = create_unit(id, UnitKind::Service, &units.service)? {
            return Ok(WriteOutcome::Raced);
        }
        if let Some(timer) = &units.timer
            && let CreateOutcome::Raced = create_unit(id, UnitKind::Timer, timer)?
        {
            return Ok(WriteOutcome::Raced);
        }
        self.systemctl.daemon_reload_or_report(id, held)?;
        Ok(WriteOutcome::Done)
    }

    /// An update or a regeneration over `old`: see the module doc for the order and why.
    pub(super) fn update_units(
        &self,
        spec: &DaemonSpec,
        units: &Units,
        old: &Fragment,
        held: &mut Held,
    ) -> Result<WriteOutcome> {
        let id = spec.common().id.as_str();
        let old_job = old
            .service_text()
            .expect("an id `decide` chose to update has a job: one without is unusable");
        let before = before_replacing(
            old,
            units,
            spec,
            || {
                // The directory the update deletes; one under another root stays, and is no change.
                let found = discover::dropin_marker_in(&dropin_dir(id, UnitKind::Timer));
                Ok(!found.map_err(discover::unreadable_dropins)?.is_empty())
            },
            || {
                self.systemctl.require_supported(held)?;
                match self.systemctl.timer_arming(id) {
                    // A timer systemd reads as not found was written and never loaded: not active.
                    Err(Error::UnitNotLoaded { .. }) => Ok(TimerArming::default()),
                    other => other,
                }
            },
        )?;

        // A timer the id has none of yet is created first, with nothing else changed: it is not
        // reloaded or enabled, so it cannot start the old job, and a name something else holds stops
        // the update before the old job is disabled or replaced.
        if let Some(timer) = &units.timer
            && old.timer().is_none()
            && let CreateOutcome::Raced = create_unit(id, UnitKind::Timer, timer)?
        {
            return Ok(if timer_is_foreign(id)? {
                WriteOutcome::Refused(Outcome::RefuseForeign {
                    recovery: foreign_timer_recovery(id),
                })
            } else {
                WriteOutcome::Raced
            });
        }

        if before.drop_timer {
            let old_timer = old.timer().expect("a timer to drop is installed");
            self.systemctl.disable_timer(id, held)?;
            match quarantine_if_still_ours(id, UnitKind::Timer, &old_timer.text)? {
                Some(backup) => remove_file_if_present(&backup)?,
                None => return Ok(WriteOutcome::Raced),
            }
        }
        if before.disable_job {
            self.systemctl.disable_impl(id, held)?;
        }
        if !before.disarm_timer {
            return self.replace_and_reload(id, units, old, old_job, held);
        }
        let written = match self.systemctl.disable_timer(id, held) {
            Ok(()) => self.replace_and_reload(id, units, old, old_job, held),
            Err(disarming) => Err(disarming),
        };
        if !before.rearm_timer {
            return written;
        }
        // Whatever the disarming or the write came to, the timer is armed again once before this
        // returns: `disable --now` may have removed the link before it failed, and a task left disarmed
        // would not be re-armed by a retried install, which finds the files up to date.
        let armed = self.systemctl.arm_timer(id, held);
        match (written, armed) {
            (written, Ok(())) => written,
            (Ok(_), Err(arming)) => Err(left_disabled(id, None, arming)),
            (Err(cause), Err(arming)) => Err(left_disabled(id, Some(cause), arming)),
        }
    }

    /// The job and the timer replaced, each verified against what `read` saw, the drop-in directories
    /// cleared, and one reload. `Raced` where either file was not what `read` saw.
    fn replace_and_reload(
        &self,
        id: &str,
        units: &Units,
        old: &Fragment,
        old_job: &str,
        held: &mut Held,
    ) -> Result<WriteOutcome> {
        if let ReplaceOutcome::Raced = replace_unit_verified(id, UnitKind::Service, &units.service, old_job)? {
            return Ok(WriteOutcome::Raced);
        }
        if let Some(timer) = &units.timer
            && let Some(old_timer) = old.timer()
            && let ReplaceOutcome::Raced = replace_unit_verified(id, UnitKind::Timer, timer, &old_timer.text)?
        {
            return Ok(WriteOutcome::Raced);
        }

        // Only after the last write has committed: clearing a drop-in first would delete an admin's
        // overrides even on a path that turns out `Raced` and never writes anything.
        remove_dir_if_present(&dropin_dir(id, UnitKind::Service))?;
        if units.timer.is_some() || old.owns_timer_slot() {
            remove_dir_if_present(&dropin_dir(id, UnitKind::Timer))?;
        }
        self.systemctl.daemon_reload_or_report(id, held)?;
        Ok(WriteOutcome::Done)
    }
}

/// The error for an update that tried to disarm `id`'s timer and could not arm it again, whether the
/// disarming failed or a later step did: the task may not be armed, a retried install finds its files
/// up to date and arms nothing. `cause` is what ended
/// the update, where something did (a lost race is none).
fn left_disabled(id: &str, cause: Option<Error>, arming: Error) -> Error {
    let source = Error::both_all(cause.into_iter().chain([arming])).expect("the arming failure is one");
    Error::Step {
        what: format!(
            "the timer of `{id}` could not be armed again after this update disarmed it, or tried to, so the task may \
             not be armed"
        ),
        hints: vec![
            status_hint(id),
            Hint::new(format!("Run `goetia daemon enable {id}` to arm it")),
        ],
        source: Box::new(source),
    }
}

// uninstall ===========================================================================================================

impl Systemd {
    /// A task or service removed, with the run it has: see [`Systemd::settle`].
    pub(super) fn uninstall_units(&self, snapshot: Fragment, in_flight: RunInFlight, held: &mut Held) -> Result<()> {
        self.settle(snapshot.id.as_str(), in_flight, Target::Installed(&snapshot), held)
            .and_then(Settled::into_result)
    }

    /// The one executor of `uninstall` and `install` over a run and a stand-in. What is done is
    /// [`standin::plan`]'s, from what is known before the one read of the job's unit ([`Known`]) and what the
    /// read shows; this does it in one order, which each caller shares. `target` says which caller this is, and
    /// an installed id's snapshot is the files this removes.
    ///
    /// The version gate is passed before the first change: for an installed id, which always changes something,
    /// at the start; for the others, once the plan reloads, which every plan that changes anything does (a read
    /// asks no gate).
    ///
    /// No `systemctl enable` or `disable` comes between the first removal and the reload, since both reload the
    /// manager at once and a reload that finds the unit's file gone and no stand-in ends a run in its start job.
    ///
    /// Rule 8's clearing is returned apart from the rest ([`Settled`]): an `uninstall` fails on it, and an
    /// `install`, which was not asked for it, goes on. An `Err` is a step that ended the call where it failed. A
    /// reload that fails, or a removal that ends the call, after a file was removed names what clears each removed
    /// unit by hand: a re-run clears only the units whose files it removes itself. A removal of the job that ends the
    /// call after the timer's says the timer's file is removed and that the job's removal failed
    /// ([`job_unremoved`]); its own error says why.
    pub(super) fn settle(
        &self,
        id: &str,
        in_flight: RunInFlight,
        target: Target<'_>,
        held: &mut Held,
    ) -> Result<Settled> {
        let installed = match target {
            Target::Installed(snapshot) => Some(snapshot),
            Target::Sweep | Target::Install | Target::Update => None,
        };
        let file = standin_file(id)?;
        let known = Known {
            in_flight,
            call: target.call(),
            file: &file,
        };
        if known.blocked() {
            return Err(Error::StandinBlocked {
                id: id.to_string(),
                path: standin_path(id),
            });
        }

        // Before the first change, whichever the choice and whether or not there is a timer to disarm: a refusal
        // met first at the final reload would come after the files are gone.
        if installed.is_some() {
            self.systemctl.require_supported(held)?;
        }
        if let Some(snapshot) = installed
            && snapshot.timer().is_some()
        {
            self.systemctl.disable_timer(id, held)?;
        }
        let seen = match self.look(id, &known) {
            // Nothing can be asked, so nothing is held: as before a held definition could be asked about.
            Err(Error::NoManager { .. }) if known.call == Call::Sweep => {
                return Ok(Settled {
                    done: Ok(()),
                    cleared: Ok(()),
                });
            }
            seen => seen?,
        };
        let plan = standin::plan(&known, seen.as_ref());
        // Before the first change, on every path: a plan that reloads is one that changes something, and the
        // absent path's read was no change.
        if plan.reload {
            self.systemctl.require_supported(held)?;
        }

        if plan.stop {
            // `Budget::Unbounded`: `uninstall` has no `--timeout`, and bounding the stop would fail the
            // uninstall of a slow-stopping service.
            self.systemctl
                .stop_impl(id, Budget::Unbounded, Budget::Unbounded.start(), held)?;
        }
        // A task's job has no `[Install]`: there is nothing to disable.
        if let Some(snapshot) = installed
            && snapshot.service_text().is_some()
            && !snapshot.is_task()
        {
            self.systemctl.disable_impl(id, held)?;
        }
        if let Standin::Write {
            kill_signal,
            stop_timeout,
        } = &plan.standin
        {
            self.write_standin(id, &file, kill_signal, stop_timeout)?;
        }

        // A verified removal of the timer or the job that fails aborts here with its own error. A stand-in this
        // call wrote stays: whether it is stale would take a second, racy look at the job's path, and the README
        // says what removes it. Past them the removals are all attempted and every failure is reported together,
        // so the reload still runs.
        let mut removed = Ok(());
        // The units whose file this call removed, which rule 8 of the plan clears once the manager has reloaded.
        let mut gone = Vec::new();
        if let Some(snapshot) = installed {
            // Verified removals, mirroring `replace_unit_verified`: the gap since `read` saw each file spans
            // `systemctl` round-trips, wide enough for something else to have replaced it.
            if let Some(timer) = snapshot.timer() {
                remove_verified(Path::new(UNIT_DIR), id, UnitKind::Timer, &timer.text)?;
                gone.push(UnitKind::Timer);
            }
            if let Some(job) = snapshot.service_text() {
                remove_verified(Path::new(UNIT_DIR), id, UnitKind::Service, job)
                    .map_err(|e| unreloaded(&job_unremoved(id), id, &gone, e))?;
                gone.push(UnitKind::Service);
            }
            removed = remove_dir_if_present(&dropin_dir(id, UnitKind::Service));
            if snapshot.owns_timer_slot() {
                removed = both(removed, remove_dir_if_present(&dropin_dir(id, UnitKind::Timer)));
            }
        }
        if plan.standin == Standin::Remove {
            let StandinFile::Ours(text) = &file else {
                unreachable!("a stand-in is removed only where one of ours was read");
            };
            match remove_standin(id, text) {
                // Under an installed job file the unit stays defined, and is none this call removed.
                Ok(true) if !known.call.outranks_standin() => {
                    debug_assert!(
                        !gone.contains(&UnitKind::Service),
                        "a call that removed the job file outranks the stand-in"
                    );
                    gone.push(UnitKind::Service);
                }
                Ok(_) => {}
                Err(e) => removed = both(removed, Err(e)),
            }
        }
        let whole = removed.is_ok();
        let reloaded = if plan.reload {
            self.systemctl
                .daemon_reload(held)
                .map_err(|e| unreloaded(&done_of(id, known.call, whole), id, &gone, e))
        } else {
            Ok(())
        };
        let reload_failed = reloaded.is_err();
        let done = match both(removed, reloaded) {
            Err(e @ Error::Both { .. }) if installed.is_some() => Err(Error::Step {
                what: format!("uninstall for `{id}` partially failed, and the unit fragment is already gone"),
                hints: Vec::new(),
                source: Box::new(e),
            }),
            done => done,
        };
        let cleared = if reload_failed {
            Ok(())
        } else {
            self.clear_failed(id, known.call, whole, &gone, held)
        };
        Ok(Settled { done, cleared })
    }

    /// Rule 8 of the plan over the units in `gone`, each as [`standin::clearing`] says. Every unit is tried and every
    /// failure reported, each with what `call` has done (`whole`: every removal succeeded) and the command that clears
    /// the unit by hand.
    fn clear_failed(&self, id: &str, call: Call, whole: bool, gone: &[UnitKind], held: &mut Held) -> Result<()> {
        let done = done_of(id, call, whole);
        let mut cleared = Ok(());
        for kind in UnitKind::ALL.into_iter().filter(|kind| gone.contains(kind)) {
            cleared = both(cleared, self.clear(id, kind, &done, held));
        }
        cleared
    }

    /// One unit of [`Systemd::clear_failed`], read and sent what [`standin::clearing`] says until it says no more: a
    /// stop is sent once, so a unit is read at most twice.
    fn clear(&self, id: &str, kind: UnitKind, done: &str, held: &mut Held) -> Result<()> {
        let unit = unit_name(id, kind);
        let mut stopped = false;
        loop {
            let run = self
                .systemctl
                .run_of(id, kind)
                .map_err(|e| failed_state_unread(done, &unit, kind, e))?;
            match standin::clearing(kind, &run, stopped) {
                Clearing::Stop => {
                    // The restart's timer may have failed the unit before the stop was refused.
                    self.systemctl
                        .stop_impl(id, Budget::Unbounded, Budget::Unbounded.start(), held)
                        .map_err(|e| left_listed(done, &unit, "listed", clearing_by_hand(&unit, kind), e))?;
                    stopped = true;
                }
                Clearing::ResetFailed => {
                    return self.systemctl.reset_failed(id, kind, held).map_err(|e| {
                        let remedy = Hint::new(format!("Run `systemctl reset-failed {unit}` to clear it"));
                        left_listed(done, &unit, "listed as failed", remedy, e)
                    });
                }
                Clearing::StillWaiting => {
                    let shown =
                        format!("systemd still lists `{unit}` as activating, its restart waiting, after the stop");
                    let source = Error::StopUnconfirmed {
                        id: id.to_string(),
                        shown,
                        hints: Vec::new(),
                    };
                    // The restart's timer may fail the unit before a stop by hand reaches it.
                    let remedy = clearing_by_hand(&unit, kind);
                    return Err(left_listed(done, &unit, "listed as activating", remedy, source));
                }
                Clearing::Nothing => return Ok(()),
            }
        }
    }
}

/// How a call of [`Systemd::settle`] ended past the steps that end it where they fail.
pub(super) struct Settled {
    /// The removals and the reload: every failure among them.
    pub done: Result<()>,
    /// Rule 8's clearing: `Ok` too where there was nothing to clear, or the reload failed and nothing was read.
    pub cleared: Result<()>,
}

impl Settled {
    /// Every failure, the clearing's last: what an `uninstall` reports.
    pub(super) fn into_result(self) -> Result<()> {
        both(self.done, self.cleared)
    }
}

/// What the call has done by the time it clears a failed unit: the daemon's uninstall (`whole`: every removal
/// succeeded, else a drop-in directory or goetia's stand-in unit is left), or the removal of the stand-in an earlier
/// `uninstall --no-stop` left (the sweep of an absent id, an `install`).
fn done_of(id: &str, call: Call, whole: bool) -> String {
    match call {
        Call::Job | Call::TimerAlone if whole => format!("`{id}` is uninstalled"),
        Call::Job | Call::TimerAlone => {
            format!("`{id}` is partly uninstalled (a drop-in directory or goetia's stand-in unit is left)")
        }
        Call::Sweep | Call::Install | Call::Update => {
            format!("the stand-in unit that `uninstall --no-stop` left for `{id}` is removed")
        }
    }
}

/// The error for a unit the clearing could not unlist, after `done`: `listed` is how systemd lists it (`listed as
/// failed`), and `remedy` the hint that clears it by hand. Running the call again would remove nothing, so the remedy is
/// the commands. A request in doubt may have cleared the unit, and stays in doubt.
fn left_listed(done: &str, unit: &str, listed: &str, remedy: Hint<'static>, source: Error) -> Error {
    match source {
        e @ Error::RequestInDoubt { .. } => {
            e.in_doubt_context(format!("{done}, but `{unit}` may still be {listed}"), vec![remedy])
        }
        source => {
            // An indeterminate source (a stop accepted that has not yet unlisted the unit) knows no outcome.
            let state = if source.is_indeterminate() {
                "may still be"
            } else {
                "stays"
            };
            Error::Step {
                what: format!("{done}, but `{unit}` {state} {listed}"),
                hints: vec![remedy],
                source: Box::new(source),
            }
        }
    }
}

/// The error for a `kind` unit whose state could not be read after the call removed it, after `done`.
fn failed_state_unread(done: &str, unit: &str, kind: UnitKind, source: Error) -> Error {
    Error::Step {
        what: format!("{done}, but goetia could not read `{unit}`"),
        hints: vec![clearing_by_hand(unit, kind)],
        source: Box::new(source),
    }
}

/// What an uninstall has done when the removal of `id`'s job ends it after the timer's file was removed: only that.
/// What became of the job is the removal's own error, chained after it; nothing here guesses at it.
fn job_unremoved(id: &str) -> String {
    format!("the file of `{id}.timer` is removed, and the removal of the file of `{id}.service` failed")
}

/// The error for a reload that failed, or a removal that ended the call, after `done` and the removal of the files
/// of `gone`: the manager may still hold them, and nothing was cleared. With nothing removed, `source` as it is.
fn unreloaded(done: &str, id: &str, gone: &[UnitKind], source: Error) -> Error {
    if gone.is_empty() {
        return source;
    }
    let clearing = UnitKind::ALL
        .into_iter()
        .filter(|kind| gone.contains(kind))
        .map(|kind| clearing_by_hand(&unit_name(id, kind), kind));
    let hints = [Hint::new("Run `systemctl daemon-reload` first")]
        .into_iter()
        .chain(clearing)
        .collect();
    match source {
        e @ Error::RequestInDoubt { .. } => {
            e.in_doubt_context(format!("{done}, but the manager may not have reloaded"), hints)
        }
        source => Error::Step {
            what: format!("{done}, but the manager was not reloaded"),
            hints,
            source: Box::new(source),
        },
    }
}

/// What clears a removed `kind` unit by hand, by what systemd lists of it: a failed one, and for a service a restart
/// left waiting with no file (rule 8 of the plan).
fn clearing_by_hand(unit: &str, kind: UnitKind) -> Hint<'static> {
    let failed =
        format!("If `systemctl list-units --all {unit}` lists it as failed, run `systemctl reset-failed {unit}`");
    Hint::new(match kind {
        UnitKind::Service => {
            format!("{failed}. If as activating `auto-restart` or `auto-restart-queued`, run `systemctl stop {unit}`")
        }
        UnitKind::Timer => failed,
    })
}

/// `first` and `then`, both settled: the first failure when one failed, and both when both did.
fn both(first: Result<()>, then: Result<()>) -> Result<()> {
    match (first, then) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(e), Ok(())) | (Ok(()), Err(e)) => Err(e),
        (Err(first), Err(then)) => Err(Error::Both {
            first: Box::new(first),
            then: Box::new(then),
        }),
    }
}

// enable and disable ==================================================================================================

impl Systemd {
    /// A service as it always was. A task arms its schedule. A snapshot whose blob does not decode
    /// acts on the units present.
    pub(super) fn enable_units(&self, snapshot: &Fragment, held: &mut Held) -> Result<()> {
        let id = snapshot.id.as_str();
        match snapshot.kind() {
            Some(DaemonKind::Service) => self.systemctl.enable_impl(id, held),
            Some(DaemonKind::Task) => self.arm(snapshot, held),
            None => {
                if snapshot.service_text().is_some() {
                    self.systemctl.enable_impl(id, held)?;
                }
                if snapshot.timer().is_some() {
                    self.systemctl.arm_timer(id, held)?;
                }
                Ok(())
            }
        }
    }

    /// The task's timer, written first where it is missing (a task installed without one, or its
    /// timer lost), then reloaded and enabled now.
    fn arm(&self, snapshot: &Fragment, held: &mut Held) -> Result<()> {
        let id = snapshot.id.as_str();
        if snapshot.timer().is_none() {
            let blob = snapshot.blob().expect("a task is a snapshot whose blob decoded");
            // Through `units`, which refuses what cannot be written, so a timer is never written for
            // a job that could not be.
            let units = generate::units(&blob.spec, &identity_for(&blob.spec.common().user)?)?;
            let timer = units
                .timer
                .ok_or_else(|| crate::spec::invalid(snapshot.id(), NOTHING_TO_ARM))?;
            match create_unit(id, UnitKind::Timer, &timer)? {
                CreateOutcome::Created => self.systemctl.daemon_reload_or_report(id, held)?,
                CreateOutcome::Raced => {
                    return Err(Error::ConcurrentChange {
                        id: id.to_string(),
                        path: Some(unit_path(id, UnitKind::Timer)),
                    });
                }
            }
        }
        self.systemctl.arm_timer(id, held)
    }

    /// A service as it always was. A task's is its timer's, and a run in flight goes on: a task
    /// with no timer has nothing to disable.
    pub(super) fn disable_units(&self, snapshot: &Fragment) -> Result<()> {
        let id = snapshot.id.as_str();
        let held = &mut Held::default();
        match snapshot.kind() {
            Some(DaemonKind::Service) => self.systemctl.disable_impl(id, held),
            Some(DaemonKind::Task) => self.disarm(snapshot, held),
            None => {
                if snapshot.service_text().is_some() {
                    self.systemctl.disable_impl(id, held)?;
                }
                self.disarm(snapshot, held)
            }
        }
    }

    fn disarm(&self, snapshot: &Fragment, held: &mut Held) -> Result<()> {
        match snapshot.timer() {
            Some(_) => self.systemctl.disable_timer(snapshot.id.as_str(), held),
            None => Ok(()),
        }
    }
}

// status ==============================================================================================================

impl Systemd {
    /// A service's status from its unit; a task's from three places: the state of its job, whether the
    /// timer is enabled and when it elapses next, and its last run from the journal. A journal that
    /// cannot be read is the error, never a task that has not run. That includes an account that may
    /// not read the system journal (not root and not in `systemd-journal`): the task's whole status
    /// read is the error then, its state and next run lost with its last run. A service's status needs
    /// no journal. A run the manager failed with no exit recorded has a start and no result
    /// (`last_run` set, `last_result` `None`). A unit still `Running` whose own invocation is the
    /// newest run in the journal, with its terminal entry already there, has ended: it is `Idle`.
    pub(super) fn status_of(&self, snapshot: &Fragment) -> Result<Status> {
        let id = snapshot.id.as_str();
        let job = unit_name(id, UnitKind::Service);
        if !snapshot.is_task() {
            return self.systemctl.status_from_unit(&job).map(Status::Service);
        }
        let job_state = self.systemctl.task_state(&job)?;
        let (enabled, next_run) = match snapshot.timer() {
            None => (false, None),
            Some(_) => (
                self.systemctl.timer_arming(id)?.enabled,
                self.busctl.next_elapse(&unit_name(id, UnitKind::Timer))?,
            ),
        };
        let last = journal::last_run(self.journal.as_ref(), &job)
            .map_err(|e| last_run_unread(id, cosca::elevation::is_elevated(), e))?;
        // PID 1 journals a run's terminal entry before the unit leaves `activating` or `deactivating`,
        // so a state read before the journal can pair a run still in flight with that run's result. The
        // run the journal's newest entry belongs to is the unit's own, and it has ended: the state is
        // the one the unit is about to have.
        let ended = job_state.state == State::Running
            && last.ended
            && last.invocation.is_some()
            && last.invocation == job_state.invocation;
        let (state, pid) = if ended {
            (State::Idle, None)
        } else {
            (job_state.state, job_state.pid)
        };
        Ok(Status::Task(TaskStatus {
            common: DaemonStatus { state, pid, enabled },
            last_result: last.exit,
            last_run: last.started,
            next_run,
        }))
    }
}

/// The error of a status whose last run could not be read. Only an account that is not root (`elevated`) can lack the
/// right to read the system journal.
fn last_run_unread(id: &str, elevated: bool, source: Error) -> Error {
    Error::Step {
        what: format!("could not read the last run of `{id}` from the system journal"),
        hints: if elevated {
            Vec::new()
        } else {
            vec!["Run the command as root or as a member of `systemd-journal`".into()]
        },
        source: Box::new(source),
    }
}

#[cfg(test)]
#[path = "task_tests.rs"]
pub(super) mod task_tests;
