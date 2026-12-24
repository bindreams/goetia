//! A service's `start`: confirms that the daemon's program ran, or says why it did not.
//!
//! launchd starts `xpcproxy`, which execs the program, and answers `kickstart -p` before the exec. So a pid is no
//! confirmation: the launch is followed to its exec ([`super::launch`]). A launch that ends before its exec did not
//! run the program, and `print` then says what launchd makes of it. What to do after each read and each launch is
//! [`start_step`]'s and [`followed`]'s to say; this module does it.
//!
//! - **What launchd waits for.** A program or an account that is missing puts the job in launchd's penalty box:
//!   `print` says so and names it, and that is the reason given. Where `print` has the launch's exit and not yet the
//!   box, the reason is "exit code 78" instead, which is true and says less.
//! - **A start of a job held back ends** under every budget only because `print` lists `penalty box` among the
//!   job's properties. A macOS that words it otherwise would make a start with `--no-timeout` wait.
//! - **The deadline** bounds the waits for a launch: for the `kickstart`'s answer, for the exec, and for `print` to
//!   have a launch's end. What sends a request is under none of it, a [`Launchctl::reload`] with its wait for the old
//!   job included: a spent budget still reaches launchd, and never leaves the daemon unloaded.

use super::launch::{FollowOutcome, then_of};
use super::watch::{Added, Watch};
use super::*;
use crate::backend::launchd::state::{LastRequest, LastSeen, PrintRead, StartStep, StartVerdict, followed, start_step};
use crate::manager::log_tail::with_log;
use crate::manager::{Excerpt, LogTail, NoLog};

/// One `start` of the service `id`, whose plist is at `path`.
struct Start<'a> {
    launchctl: &'a Launchctl,
    id: &'a Id,
    path: &'a Path,
    restart: Restart,
    budget: Budget,
    deadline: Deadline,
    /// `None` for a budget that does not wait, under which no launch is followed.
    watch: Option<Watch>,
}

impl Launchd {
    /// See the module doc. `Ok` means that the program ran, or, under a budget that does not wait, that launchd has
    /// the request.
    pub(super) fn start_service(&self, snapshot: Plist, budget: Budget, reservation: &mut Reservation) -> Result<()> {
        // First, so the wait is counted from the verb's entry (see `verb_deadline`).
        let deadline = verb_deadline(budget);
        let path = snapshot.job()?.location.path.clone();
        let Plist { id, blob, .. } = snapshot;
        let blob = blob.map_err(Error::Kept)?;
        let DaemonSpec::Service(service) = &blob.spec else {
            unreachable!("a daemon whose metadata decodes as a task is started by `start_task`");
        };
        let start = Start {
            launchctl: &self.launchctl,
            id: &id,
            path: &path,
            restart: service.restart,
            budget,
            deadline,
            // Before anything is sent, so that failing to make it sends nothing.
            watch: budget.waits().then(Watch::new).transpose()?,
        };
        match start.run(reservation)? {
            StartVerdict::Started | StartVerdict::Requested => Ok(()),
            StartVerdict::Unconfirmed => Err(Error::StartUnconfirmed { id: id.to_string() }),
            StartVerdict::NotStarted(end) => {
                let failed = Error::NotStarted {
                    id: id.to_string(),
                    account: StartAccount::Launch(end),
                };
                Err(with_log(failed, || LogTail(vec![Excerpt::NoLog(NoLog::BeforeProgram)])))
            }
        }
    }
}

impl Start<'_> {
    fn run(&self, reservation: &mut Reservation) -> Result<StartVerdict> {
        let id = self.id.as_str();
        let asked = match self.launchctl.load_job(id, self.path, reservation)? {
            LoadOutcome::Loaded => LastRequest::Load,
            LoadOutcome::AlreadyLoaded => LastRequest::Nothing,
        };
        let step = self.first_read(asked, reservation)?;
        self.go_on(step, asked, reservation)
    }

    /// Does `step` and those that follow from it, up to the verdict. `asked` is what the start has asked for by now.
    fn go_on(
        &self,
        mut step: StartStep,
        mut asked: LastRequest,
        reservation: &mut Reservation,
    ) -> Result<StartVerdict> {
        let id = self.id.as_str();
        loop {
            step = match step {
                StartStep::Reload => {
                    self.launchctl.reload(id, self.path, reservation)?;
                    asked = LastRequest::Load;
                    self.first_read(asked, reservation)?
                }
                StartStep::Kick(evidence) => {
                    let kickstart = self
                        .launchctl
                        .kickstart(id, self.budget, self.deadline, evidence, reservation)?;
                    asked = LastRequest::Kickstart;
                    self.kicked(self.in_time(kickstart)?, reservation)?
                }
                StartStep::Follow(pid) => self.follow(pid, reservation)?,
                StartStep::Record { pid, last_seen } => {
                    let printed = self.record(pid, reservation)?;
                    self.decide(PrintRead::After(last_seen), printed.job(), asked)
                }
                StartStep::Done(verdict) => return Ok(verdict),
            };
        }
    }

    fn decide(&self, read: PrintRead, job: PrintedJob, asked: LastRequest) -> StartStep {
        start_step(read, job, asked, self.restart, self.budget.waits())
    }

    /// The read that decides what to ask for, under no deadline.
    fn first_read(&self, asked: LastRequest, reservation: &mut Reservation) -> Result<StartStep> {
        let unbounded = Budget::Unbounded.start();
        let printed = self
            .launchctl
            .print(self.id.as_str(), unbounded, Role::Query, reservation)?;
        Ok(self.decide(PrintRead::First, never_expires(printed).job(), asked))
    }

    /// What follows a `kickstart`: the launch it named, or what `print` shows where it named none.
    fn kicked(&self, kickstart: KickstartOutcome, reservation: &mut Reservation) -> Result<StartStep> {
        if !self.budget.waits() {
            return Ok(StartStep::Done(StartVerdict::Requested));
        }
        let job = match kickstart {
            KickstartOutcome::Confirmed(pid) => return Ok(StartStep::Follow(pid)),
            KickstartOutcome::Stalled(job) => job,
            KickstartOutcome::NoPid => {
                let printed = self
                    .launchctl
                    .print(self.id.as_str(), self.deadline, Role::Query, reservation)?;
                self.in_time(printed)?.job()
            }
        };
        Ok(self.decide(PrintRead::After(LastSeen::Never), job, LastRequest::Kickstart))
    }

    fn follow(&self, pid: u32, reservation: &mut Reservation) -> Result<StartStep> {
        let watch = self.watch.as_ref().expect("a start that does not wait follows nothing");
        let Added::Watching(registered) = watch.add_launch(pid)? else {
            let last_seen = LastSeen::Never;
            return Ok(StartStep::Record { pid, last_seen });
        };
        match then_of(self.launchctl, self.id, pid, &registered, self.deadline, reservation)? {
            FollowOutcome::Then(then) => Ok(followed(pid, then)),
            FollowOutcome::Expired => Err(self.timed_out()),
            FollowOutcome::Interrupted(_) => unreachable!("this watch defers no interrupts"),
        }
    }

    /// Waits until `print` has the end of the launch `pid`: launchd records it after the process is gone.
    fn record(&self, pid: u32, reservation: &mut Reservation) -> Result<Printed> {
        let kept = reservation
            .keep(Role::COUNTED_FILES)
            .map_err(|source| Error::Reservation { id: None, source })?;
        let until = Until::Recorded { pid, held: None };
        self.in_time(
            self.launchctl
                .wait_print(self.id.as_str(), self.deadline, &kept, until)?,
        )
    }

    /// `waited`, or the start's timeout where the deadline came first.
    fn in_time<T>(&self, waited: Option<T>) -> Result<T> {
        waited.ok_or_else(|| self.timed_out())
    }

    fn timed_out(&self) -> Error {
        budget::timed_out(self.id.as_str(), "running", self.budget)
    }
}

#[cfg(test)]
#[path = "start_tests.rs"]
mod start_tests;
