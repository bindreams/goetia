//! A task's `run`: starts one run of the job and follows the process it is.
//!
//! launchd names a run's process only once it is running, and a process that exits at once is gone before
//! anything can be registered for its exit (measured). So `run` holds the launch: `launchctl debug
//! --start-suspended` makes the job's next launch start stopped, `kickstart -p` starts it and names the
//! pid, and the pid is watched ([`Watch`]) before `SIGCONT`, by label, lets it go. The exit status comes
//! from the watch, and the output, where the task has `logs`, from the file after the length it had while
//! the launch was held: that length is before everything this run writes, and the first marker after it is
//! this run's.
//!
//! `kickstart -p` names the pid of the job's process, which is the launch `debug` held only if no other
//! launch got there first: a scheduled run can be in flight, or can have taken a pending hold. So a pass
//! tells what the pid is from the kernel, not from `print`, which lags the launch ([`super::proc`]). The
//! pid is registered for its exec and exit, and its start time is read at once (it is read of a process
//! that is still `xpcproxy` too). Then it is told whether the process is the job's launch, before any signal
//! or follow, and its first exec is waited for ([`super::launch`]): a pid is a number, and what it names can
//! have changed between `kickstart -p` printing it and goetia reading it. The rule that decides from the reads
//! is [`launch_of`], with `ta` the time read after the `launchctl debug` process was reaped:
//!
//! | process | started | the launch is | `run` |
//! | --- | --- | --- | --- |
//! | gone at the registration, or at the read of its start | | not known: this run's, or a scheduled run's | ends: [`run_vanished`], in doubt |
//! | not the job's launch | | another process's: not known whose launch ended | ends: [`run_vanished`], in doubt |
//! | gone at a later read, or exited before its exec | after `ta` | ours, which ended before goetia could follow it | ends: [`run_ended_unfollowed`] |
//! | stopped | after `ta` | the one `debug` held | resumes it, and follows it |
//! | running | after `ta` | our own `kickstart`'s, with no hold | ends: [`run_unfollowed`] |
//! | gone, as above | at or before `ta` | an older one, that is over | starts another pass |
//! | stopped | at or before `ta` | an older one that took a hold | resumes it, waits for its exit, starts another pass |
//! | running | at or before `ta` | a run in flight | waits for its exit, starts another pass |
//!
//! A launch of ours of a task without `logs` whose program cannot be started ends here too, as one that
//! ended before goetia could follow it (a task with `logs` runs `/bin/sh` first, which starts).
//!
//! Another pass is a fresh `debug`: a hold the older launch took is gone, and one it did not take is still
//! pending and the `debug` is refused as pending (exit 37), which is the same hold. No pass count is
//! limited: a pass that does not end the `run` waited for a launch some other `run` or the timer made, and
//! it has now ended. Each pass reserves before its first request.
//!
//! A launch that took a hold before launchd handled our `debug` started before `debug` returned, so its
//! start is at or before `ta`; one of ours is after it. Measured (macOS CI, root): 0 of 3957 older launches
//! started after `ta`, and 1850 of 1850 of ours did, by at least 4.4 ms (KB, "macOS - A launch that took a
//! hold before our debug can have a start time inside the debug call"). That an older launch never starts
//! after `ta` is this measured fact and not something launchd promises.
//!
//! From before the job is loaded to the `SIGCONT`, SIGINT, SIGTERM and SIGHUP are held back
//! ([`Deferred`]): ending goetia after the `debug` would leave a launch held and stopped. A signal is an
//! interrupt exactly when its handler has run, and not if it was ignored when the window opened. The
//! check immediately before each `SIGCONT` decides, the one that resumes our launch and the one that
//! releases an older launch which took the hold: an interrupt recorded by then ends the `run` as
//! [`stranded_hold`] and that `SIGCONT` is not sent. The `SIGCONT` is a `launchctl` subprocess and signals
//! are not blocked around it, so one recorded after the check is held back until `begin_run` returns, as one
//! after the resume of our own launch is. The waits for an older launch's exit, another launch's exit and
//! `xpcproxy`'s exec end on an interrupt too, and a pass that follows one starts nothing. Each of these ends
//! the `run` from one read of the record, which also names the signals in its error. A failure in the
//! window carries the same end: a launch that took the hold waits stopped until `goetia daemon stop` ends
//! it, and a hold no launch has taken is consumed by the next `goetia daemon run`.
//!
//! [`launch_of`]: crate::backend::launchd::state::launch_of
//! [`run_vanished`]: crate::backend::launchd::refuse::run_vanished
//! [`run_ended_unfollowed`]: crate::backend::launchd::refuse::run_ended_unfollowed
//! [`run_unfollowed`]: crate::backend::launchd::refuse::run_unfollowed

use std::io::Write;
use std::path::PathBuf;

use super::interrupts::{Deferred, Interrupts};
use super::launch::{FollowOutcome, Seen, kernel, seen, then_of};
use super::proc;
use super::watch::{Added, Registered, Watch, Woke};
use super::{KickstartOutcome, Launchd, Plist, SignalOutcome, never_expires};
use crate::backend::bounded::Reservation;
use crate::backend::launchd::generate::run_marker;
use crate::backend::launchd::refuse::{
    run_ended_without_status, run_interrupted, run_lost, run_unresumed, stranded_hold,
};
use crate::backend::launchd::state::{Evidence, Launch, PrintedJob, exit_of, launch_of, launch_unknown};
use crate::backend::{OutputSource, RunHandle};
use crate::error::{Error, Result};
use crate::manager::{Budget, Exit, Step, flow, output};
use crate::spec::Id;

/// A run of a task that [`Launchd::begin_task_run`] resumed: the process it is, watched.
pub(crate) struct Run {
    id: Id,
    pid: u32,
    /// The pid, registered for its exit before it was resumed.
    registered: Registered,
    /// The task's `logs` file and its length while the launch was held, where it has one.
    logs: Option<(PathBuf, u64)>,
}

impl RunHandle for Run {
    fn output(&self) -> OutputSource {
        match &self.logs {
            Some((path, offset)) => OutputSource::LogFile {
                path: path.clone(),
                offset: *offset,
                marker: Some(run_marker(self.pid)),
            },
            None => OutputSource::None,
        }
    }

    /// Blocks on the watch, under no bound: the run lasts as long as it lasts. A wait that failed has lost
    /// the run, which may still be going ([`run_lost`]). An exit the kernel reported without a status is
    /// the run's end with its result unknown ([`run_ended_without_status`]).
    fn wait(self) -> Result<Exit> {
        let exited = never_expires(
            self.registered
                .wait(Budget::Unbounded.start())
                .map_err(|e| run_lost(&self.id, e))?,
        );
        match exited.status {
            Some(status) => Ok(exit_of(status)),
            None => Err(run_ended_without_status(&self.id)),
        }
    }
}

impl Launchd {
    /// Holds the job's next launch, starts it, and follows its pid to the end; see the module doc.
    ///
    /// In this order: interrupts are deferred, which makes the pipe that wakes a wait on one; the kqueue is
    /// made, so that failing to make it holds nothing, and after the deferral, so that a signal that came
    /// before it, and that the earlier disposition handled or ignored, is none of this run's interrupts, and
    /// so that the pipe is there to register on it; the job is loaded; then passes
    /// until one follows a launch. A pass is `debug`, `kickstart -p`, the registration and the kernel's
    /// account of the pid, and then one of: the log's length read and `SIGCONT` of the held launch,
    /// `SIGCONT` of an older launch that took a hold and a wait for its exit, a wait for a run's exit, or
    /// the end of the `run`. The first pass draws on `reservation` (made for [`Step::Start`], which the
    /// longest first pass stays within: the load, `debug`, `kickstart -p`, `launchctl procinfo` and
    /// `SIGCONT`), each later one on its own. A failure of the first `debug`, and an interrupt recorded
    /// before it (while the job is loaded), are their own errors: no hold exists. Any later failure is
    /// [`stranded_hold`].
    ///
    /// The window is opened here, before the watch, which only joins it: the signals are taken over before
    /// the queue is made, and the window's pipe is there to register on it. It has three kinds of holder:
    /// the opening `window`, dropped once the watch has joined; the watch, which the record is read
    /// through, until this function returns; and each launch's registration, which joins the watch's
    /// window. The launch that is resumed lets go of its hold as it becomes the [`Run`], so the window ends
    /// when this function returns, not when the run does.
    pub(super) fn begin_task_run(
        &self,
        snapshot: Plist,
        reservation: &mut Reservation,
        notes: &mut dyn Write,
    ) -> Result<Run> {
        let path = snapshot.job()?.location.path.clone();
        let Plist { id, blob, .. } = snapshot;
        let logs = blob.map_err(Error::Kept)?.spec.common().logs.clone();
        let window = Deferred::begin()?;
        let watch = Watch::new_interruptible(&window)?;
        drop(window);
        self.launchctl.load_job(id.as_str(), &path, reservation)?;

        let mut attempt = Attempt {
            launchd: self,
            id: &id,
            watch: &watch,
            logs,
            notes,
        };
        let mut own: Option<Reservation> = None;
        loop {
            let first = own.is_none();
            let draws = match own.as_mut() {
                Some(own) => own,
                None => &mut *reservation,
            };
            if let Some(run) = attempt.pass(draws, first)? {
                return Ok(run);
            }
            own =
                Some(flow::reserved(self, &id, &[Step::Start], Budget::Immediate).map_err(|e| stranded_hold(&id, e))?);
        }
    }
}

/// What one `run` holds across its passes.
struct Attempt<'a> {
    launchd: &'a Launchd,
    id: &'a Id,
    watch: &'a Watch,
    logs: Option<PathBuf>,
    notes: &'a mut dyn Write,
}

impl Attempt<'_> {
    /// One pass, which `reservation` covers: `Some` is the launch `debug` held, resumed. `None` is a launch
    /// that is over or has ended and was not this run's, and another pass is to be made. `first` is whether
    /// it is the first pass: before its `debug` no hold exists, so a failure of the `debug` and an interrupt
    /// recorded before it are their own errors, and any other failure is [`stranded_hold`].
    fn pass(&mut self, reservation: &mut Reservation, first: bool) -> Result<Option<Run>> {
        let id = self.id;
        let name = id.as_str();
        let strand = |e: Error| stranded_hold(id, e);
        let before_debug = |e: Error| if first { e } else { strand(e) };
        // An interrupt recorded while the job loaded, or that arrived while an earlier pass waited and its
        // exit came with it: nothing is started after it.
        if let Some(interrupts) = self.watch.recorded() {
            let (received, left) = if first {
                ("before goetia armed a hold", "no hold was armed")
            } else {
                ("before goetia began another pass", "a hold may be pending")
            };
            return Err(before_debug(self.interrupted(interrupts, received, left)));
        }

        let ta = self
            .launchd
            .launchctl
            .debug_start_suspended(name, reservation)
            .map_err(before_debug)?;
        let issuing = Budget::Unbounded.start();
        let kickstart = never_expires(
            self.launchd
                .launchctl
                .kickstart(name, Budget::Unbounded, issuing, Evidence::Queued, reservation)
                .map_err(strand)?,
        );
        let pid = match kickstart {
            KickstartOutcome::Confirmed(pid) => pid,
            KickstartOutcome::NoPid => {
                let why = "launchctl kickstart -p printed no whole pid".to_string();
                return Err(strand(unestablished(id, why)));
            }
            KickstartOutcome::Stalled(job) => {
                let why = format!("no launch came of launchctl kickstart -p: {}", stall(job));
                return Err(strand(unestablished(id, why)));
            }
        };

        // Registered before anything reads the pid: what happens to it from here on is an event. A pid that
        // is gone at the registration is a launch with no start time.
        let Added::Watching(registered) = self.watch.add_launch(pid).map_err(strand)? else {
            return Err(launch_unknown(id, pid));
        };
        match self.read_launch(pid, ta, &registered, reservation)? {
            Launch::Ended => Ok(None),
            Launch::Held => self.resume(pid, registered, reservation).map(Some),
            Launch::TookHold => {
                self.unless_interrupted(
                    "before goetia released the launch that took the hold",
                    "that launch waits stopped",
                )?;
                // Whether the launch is still the label's does not matter: it is waited for either way.
                self.launchd
                    .launchctl
                    .signal(name, "SIGCONT", reservation)
                    .map_err(strand)?;
                self.wait_for_exit(registered)
            }
            Launch::InFlight => self.wait_for_exit(registered),
        }
    }

    /// The interrupt that ended the run: `interrupts` is what the decision was made on, and it alone is
    /// named; `received` and `left` say what the interrupt was received before and what is left
    /// ([`run_interrupted`]).
    fn interrupted(&self, interrupts: Interrupts, received: &str, left: &str) -> Error {
        run_interrupted(self.id, &interrupts.to_string(), received, left)
    }

    /// The end of the `run` as [`stranded_hold`] if an interrupt has been received by now, and no `Err`
    /// otherwise: `received` and `left` are for [`Self::interrupted`]. This check, made immediately before a
    /// `SIGCONT`, is what decides: one received by then ends the `run` and no `SIGCONT` is sent. The
    /// `SIGCONT` is a `launchctl` subprocess, so an interrupt can still arrive between the check and its
    /// effect; one received after the check is held back until `begin_run` returns, as one after the
    /// resume of our own launch is.
    fn unless_interrupted(&self, received: &str, left: &str) -> Result<()> {
        match self.watch.recorded() {
            Some(interrupts) => Err(stranded_hold(self.id, self.interrupted(interrupts, received, left))),
            None => Ok(()),
        }
    }

    /// The [`Launch`] `pid` is: its start time is read at once, and [`then_of`] says what became of it. A pid
    /// with no process at the start time's read has no start time. The wait for the exec is under no bound: the
    /// exec, or the exit, is certain to come (measured). A failure is the stranded hold.
    fn read_launch(&self, pid: u32, ta: u64, registered: &Registered, reservation: &mut Reservation) -> Result<Launch> {
        let id = self.id;
        let strand = |e: Error| stranded_hold(id, e);
        let Seen::Value(started) = seen(registered, || kernel(pid, proc::started)).map_err(strand)? else {
            return Err(launch_unknown(id, pid));
        };
        let unbounded = Budget::Unbounded.start();
        let launchctl = &self.launchd.launchctl;
        match then_of(launchctl, id, pid, registered, unbounded, reservation).map_err(strand)? {
            FollowOutcome::Then(then) => launch_of(started, then, ta, id, pid),
            FollowOutcome::Interrupted(interrupts) => Err(strand(self.interrupted(
                interrupts,
                "before goetia resumed or released the launch it waited to exec its program",
                "a launch may be held and stopped, or a hold pending",
            ))),
            FollowOutcome::Expired => unreachable!("a wait under an unbounded deadline never expires"),
        }
    }

    /// Says a scheduled run is in progress, then waits for the launch `registered` to exit, ending on an
    /// interrupt. `None`: it has ended, and another pass is to be made.
    fn wait_for_exit(&mut self, registered: Registered) -> Result<Option<Run>> {
        let id = self.id;
        self.note();
        match registered.exit().map_err(|e| stranded_hold(id, e))? {
            Woke::Interrupted(interrupts) => Err(stranded_hold(
                id,
                self.interrupted(
                    interrupts,
                    "by the time goetia stopped waiting for a scheduled run",
                    "a hold may be pending",
                ),
            )),
            Woke::Exited(_) | Woke::Exec => Ok(None),
        }
    }

    /// Writes the note that a scheduled run is waited for. The run does not depend on it: a note that
    /// cannot be written is a warning, as other failures of goetia's side channels are.
    fn note(&mut self) {
        let note = format!(
            "note: a scheduled run of `{}` is in progress; waiting for it to end before starting this run\n",
            self.id
        );
        if let Err(e) = output::show(self.notes, note.as_bytes()) {
            eprintln!(
                "warning: the note that a scheduled run is being waited for could not be written: {}",
                e.report()
            );
        }
    }

    /// Reads the log's length and resumes the held launch `pid`, which `registered` watches, by label. A
    /// launch that is gone by the `SIGCONT` is [`Error::RunUnrecorded`]: it was ended, and nothing is
    /// stranded. Any other failure is the stranded hold.
    fn resume(&mut self, pid: u32, registered: Registered, reservation: &mut Reservation) -> Result<Run> {
        let id = self.id;
        let strand = |e: Error| stranded_hold(id, e);
        // While the launch is held, launchd has opened the log and the program has written nothing.
        let logs = self
            .logs
            .clone()
            .map(|path| output::length_of(&path).map(|offset| (path, offset)))
            .transpose()
            .map_err(strand)?;
        self.unless_interrupted("before goetia resumed the launch it held", "that launch waits stopped")?;
        match self
            .launchd
            .launchctl
            .signal(id.as_str(), "SIGCONT", reservation)
            .map_err(strand)?
        {
            SignalOutcome::Sent => Ok(Run {
                id: id.clone(),
                pid,
                // Past the `SIGCONT` interrupts are no longer held back: the run outlives the window.
                registered: registered.leave_window(),
                logs,
            }),
            SignalOutcome::NoProcess => Err(run_unresumed(id)),
        }
    }
}

/// What `print` showed of the job that ended a `kickstart` ([`KickstartOutcome::Stalled`]).
fn stall(job: PrintedJob) -> String {
    match job {
        PrintedJob::HeldBack(held) => match held.launch_end() {
            Some(end) => end.to_string(),
            None => "launchd holds the job back, and does not say what for".to_string(),
        },
        PrintedJob::TearingDown => "launchd is unloading the job".to_string(),
        PrintedJob::Absent => "launchd no longer has the job loaded".to_string(),
        PrintedJob::Process(_) | PrintedJob::NoProcess { .. } => {
            unreachable!("a kickstart is not ended for a job that can still start: {job:?}")
        }
    }
}

/// What `run` could not establish of the launch it started, `why`: the start was accepted and its state is
/// not known, which is not a failure of the operating system.
fn unestablished(id: &Id, why: String) -> Error {
    Error::Step {
        what: why,
        source: Box::new(Error::StartUnconfirmed { id: id.to_string() }),
    }
}

#[cfg(test)]
#[path = "run_tasks_tests.rs"]
mod run_tasks_tests;
