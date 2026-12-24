//! What became of a launch launchd named by its pid: the one way `run` and `start` tell it.
//!
//! A pid is a number: between launchd giving it and goetia reading the process, the launch can end and the
//! number pass to another process. So the pid is registered first ([`Watch::add_launch`](super::watch::Watch::add_launch)), and a read of it
//! counts only if the watch shows no exit after it ([`seen`]): from the registration on it is one process. That it
//! is a launch of the job is told in one of two ways:
//!
//! - It runs `xpcproxy`, launchd's program that execs into the job's, and has the job's label among its
//!   arguments, as launchd starts it (measured on macOS 26). The arguments are read before the path, so a path that
//!   says `xpcproxy` says whose arguments they were.
//! - `launchctl procinfo` names it: launchd's own pid-to-job lookup, which names the launch from the `xpcproxy`
//!   stage on, with no lag, and never a descendant of it, a stranger or a dead pid (KB, "macOS - launchctl
//!   procinfo names a launch's job from the xpcproxy stage on, in every call"). It takes tens of milliseconds,
//!   and a launch that cannot exec is over in less, so it is asked only where the arguments do not tell.
//!
//! Where it is `xpcproxy` its first exec is waited for: the program runs from then on. The registration is older
//! than the read that said `xpcproxy`, so no exec after that read is missed, and an exit with no exec before it is
//! a launch whose program did not run.

use std::io;

use super::interrupts::Interrupts;
use super::watch::{Registered, Woke};
use super::{Launchctl, proc};
use crate::backend::bounded::Reservation;
use crate::backend::launchd::state::{LastSeen, Then};
use crate::error::{Error, Result};
use crate::manager::budget::Deadline;
use crate::spec::Id;

/// How following a launch ended.
#[derive(Debug)]
pub(super) enum FollowOutcome {
    Then(Then),
    /// An interrupt ended the wait for the exec: only for a registration on a watch that has a window.
    Interrupted(Interrupts),
    /// The deadline passed before the exec.
    Expired,
}

/// What `reads` made of the pid a [`Registered`] watches.
pub(super) enum Seen<T> {
    /// The read counts.
    Value(T),
    /// There is no such process, or the watch showed it exit after the read: with the `wait(2)` status the
    /// watch has for the exit by the time of the check, where it has one.
    Gone(Option<i32>),
}

/// What became of `pid`, which launchd gave for the job `id` and `registered` watches: see the module doc. The
/// wait for its exec ends at `deadline`, and nothing else is under it. Draws one call of `reservation` at most.
/// A read that fails is an `Err`.
pub(super) fn then_of(
    launchctl: &Launchctl,
    id: &Id,
    pid: u32,
    registered: &Registered,
    deadline: Deadline,
    reservation: &mut Reservation,
) -> Result<FollowOutcome> {
    let never = |status| {
        Ok(FollowOutcome::Then(Then::Gone {
            status,
            last_seen: LastSeen::Never,
        }))
    };
    let (arguments, path) = match seen(registered, || {
        let arguments = proc::arguments_of(pid);
        Ok(kernel(pid, proc::path_of)?.map(|path| (arguments, path)))
    })? {
        Seen::Value(read) => read,
        Seen::Gone(status) => return never(status),
    };
    let at_xpcproxy = path == launchctl.xpcproxy;
    let names_job = || arguments.is_some_and(|arguments| arguments.iter().any(|argument| argument == id.as_str()));
    if !(at_xpcproxy && names_job()) {
        match seen(registered, || {
            launchctl.names_launch(id.as_str(), pid, reservation).map(Some)
        })? {
            Seen::Value(true) => {}
            Seen::Value(false) => return Ok(FollowOutcome::Then(Then::Stranger)),
            Seen::Gone(status) => return never(status),
        }
    }
    if at_xpcproxy {
        until_exec(pid, registered, deadline)
    } else {
        after_exec(pid, registered).map(FollowOutcome::Then)
    }
}

/// What becomes of the launch `pid`, which was `xpcproxy` after it was `registered`.
fn until_exec(pid: u32, registered: &Registered, deadline: Deadline) -> Result<FollowOutcome> {
    Ok(match registered.first_exec(deadline)? {
        None => FollowOutcome::Expired,
        Some(Woke::Interrupted(interrupts)) => FollowOutcome::Interrupted(interrupts),
        Some(Woke::Exited(status)) => FollowOutcome::Then(Then::Gone {
            status,
            last_seen: LastSeen::BeforeExec { status },
        }),
        Some(Woke::Exec) => FollowOutcome::Then(after_exec(pid, registered)?),
    })
}

/// How the launch `pid` stands, which has run its program. Whether it is stopped is a fact of it only from the
/// exec on.
fn after_exec(pid: u32, registered: &Registered) -> Result<Then> {
    Ok(match seen(registered, || kernel(pid, proc::stopped))? {
        Seen::Value(stopped) => Then::Process { stopped },
        Seen::Gone(status) => Then::Gone {
            status,
            last_seen: LastSeen::AfterExec,
        },
    })
}

/// What `reads` say of the pid `registered` watches: [`Seen::Value`] where they count, and
/// [`Seen::Gone`] where there is no such process, and where the watch shows an exit of the pid after the
/// reads, as the pid may be another process's by then. The exit's status goes with it only where the
/// watch has the exit by the time of the check, whichever read it raced; a pid that no read found, and
/// no exit has been seen of yet, is gone with no status. The reads are made together and checked once:
/// an exit is no later than its event, and until the pid is reaped it names no other process, so a
/// check that shows none after the last read covers every read before it.
pub(super) fn seen<T>(registered: &Registered, reads: impl FnOnce() -> Result<Option<T>>) -> Result<Seen<T>> {
    let value = reads()?;
    if let Some(exited) = registered.exit_kept()? {
        return Ok(Seen::Gone(exited.status));
    }
    Ok(match value {
        Some(value) => Seen::Value(value),
        None => Seen::Gone(None),
    })
}

/// What the kernel shows of `pid` through `read`, a read of [`proc`].
pub(super) fn kernel<T>(pid: u32, read: impl FnOnce(u32) -> io::Result<Option<T>>) -> Result<Option<T>> {
    read(pid).map_err(|source| Error::os(format!("read what the kernel shows of process {pid}"), source))
}

#[cfg(test)]
#[path = "launch_tests.rs"]
mod launch_tests;
