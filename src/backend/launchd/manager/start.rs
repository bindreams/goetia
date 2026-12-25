//! A service's `start`: what launchd's own record, `launchctl print`, says of the launch it asked for.
//!
//! launchd starts `xpcproxy`, which execs the program, and `print` shows the job as `running` only after that exec.
//! A launch that is over has left how it ended, and `runs` tells whether that launch is one since the start began. What
//! to do after each read is [`start_step`]'s to say; this module does it. No launch is followed by its pid: one that
//! cannot run its program is over within milliseconds, before anything could be registered for it.
//!
//! - **What is sent.** A job that is stopped or held back is loaded again. Where launchd already holds a start, as it
//!   does through a restart delay, nothing is sent: that launch is the one waited for. A job that is unloaded meanwhile,
//!   by a `goetia daemon stop` for example, is not loaded again: the start ends and says so.
//! - **What launchd could not run.** A program or an account that is missing puts the job in launchd's penalty box:
//!   `print` says so and names it, and that is the reason given.
//! - **A start under `--no-timeout` ends** only because `print` says how a launch ended (`last exit code`,
//!   `last terminating signal`), counts the launches (`runs`), and lists `penalty box` among the job's properties, and
//!   a start of a stopped job sends its request only because `print` says `not running` or `exited`. A macOS that words
//!   any of these otherwise would make it wait.
//! - **A `print` that fails** is made once more. Two in a row end the start, also under `--no-timeout`: with the read's
//!   own error until a start has been asked for, which the load of a `restart: never` job does not do, and unconfirmed
//!   after that. After a refused `bootstrap` the refusal is the error.
//! - **The deadline** bounds the waits for a launch: for the `kickstart`'s answer, and for `print` to show something
//!   that decides. What sends a request is under none of it, the read that decides what to send and a
//!   [`Launchctl::reload`] with its wait for the old job included: a spent budget still reaches launchd, and never
//!   leaves the daemon unloaded.

use super::*;
use crate::backend::launchd::state::{StartVerdict, request_step, start_step};
use crate::error::StartDoubt;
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
        };
        match start.run(reservation)? {
            StartVerdict::Started | StartVerdict::Requested => Ok(()),
            StartVerdict::ExitCode78 => Err(unconfirmed(&id, StartDoubt::ExitCode78)),
            StartVerdict::NoState => Err(unconfirmed(&id, StartDoubt::NoState)),
            StartVerdict::Unloaded => Err(unconfirmed(&id, StartDoubt::Unloaded)),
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

fn unconfirmed(id: &Id, doubt: StartDoubt) -> Error {
    Error::StartUnconfirmed {
        id: id.to_string(),
        doubt,
    }
}

impl Start<'_> {
    fn run(&self, reservation: &mut Reservation) -> Result<StartVerdict> {
        let id = self.id.as_str();
        let mut asked = match self.launchctl.load_job(id, self.path, reservation)? {
            LoadOutcome::Loaded => LastRequest::Load,
            LoadOutcome::AlreadyLoaded => LastRequest::Nothing { past: None },
        };
        let job = self.first_read(asked, reservation)?;
        if let LastRequest::Nothing { past } = &mut asked {
            *past = job.past().and_then(|past| past.launches);
        }
        let mut step = self.first_step(job, asked);
        loop {
            step = match step {
                StartStep::Reload => {
                    self.launchctl.reload(id, self.path, reservation)?;
                    asked = LastRequest::Load;
                    let job = self.first_read(asked, reservation)?;
                    self.first_step(job, asked)
                }
                StartStep::Kick(evidence) => {
                    self.launchctl
                        .kickstart(id, self.budget, self.deadline, evidence, reservation)?
                        .ok_or_else(|| self.timed_out())?;
                    asked = LastRequest::Kickstart;
                    if self.budget.waits() {
                        self.read_until_decided(asked, reservation)?
                    } else {
                        StartStep::Done(StartVerdict::Requested)
                    }
                }
                StartStep::ReadAgain => self.read_until_decided(asked, reservation)?,
                StartStep::Done(verdict) => return Ok(verdict),
            };
        }
    }

    /// The first read after a load, or of a job found loaded. It decides what to send, so it is under no deadline.
    fn first_read(&self, asked: LastRequest, reservation: &mut Reservation) -> Result<PrintedJob> {
        let unbounded = Budget::Unbounded.start();
        Ok(never_expires(self.read(unbounded, Until::Answered, asked, reservation)?).job())
    }

    fn first_step(&self, job: PrintedJob, asked: LastRequest) -> StartStep {
        if self.budget.waits() {
            start_step(job, asked, self.restart)
        } else {
            request_step(job, asked, self.restart)
        }
    }

    /// Reads the job until `print` shows more than that its launch goes on, or the deadline.
    fn read_until_decided(&self, asked: LastRequest, reservation: &mut Reservation) -> Result<StartStep> {
        let restart = self.restart;
        let printed = self
            .read(
                self.deadline,
                Until::StartDecided { asked, restart },
                asked,
                reservation,
            )?
            .ok_or_else(|| self.timed_out())?;
        Ok(start_step(printed.job(), asked, restart))
    }

    /// Reads the job `until` that, or `deadline` (`Ok(None)`). Two failures in a row are the read's own error before a
    /// start of the job has been asked for, and leave it open whether the job runs after that.
    fn read(
        &self,
        deadline: Deadline,
        until: Until<'_>,
        asked: LastRequest,
        reservation: &mut Reservation,
    ) -> Result<Option<Printed>> {
        let kept = reservation
            .keep(Role::COUNTED_FILES)
            .map_err(|source| Error::Reservation { id: None, source })?;
        self.launchctl
            .wait_print(self.id.as_str(), deadline, &kept, until, FailedRead::Repeats)
            .map_err(|e| match asked {
                LastRequest::Nothing { .. } => e,
                // launchd starts no such job at its load.
                LastRequest::Load if self.restart == Restart::Never => e,
                LastRequest::Load | LastRequest::Kickstart => unconfirmed(self.id, StartDoubt::Unreadable(Box::new(e))),
            })
    }

    fn timed_out(&self) -> Error {
        budget::timed_out(self.id.as_str(), "running", self.budget)
    }
}

#[cfg(test)]
#[path = "start_tests.rs"]
mod start_tests;
