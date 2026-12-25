//! A thread that serves one share of work: made before the work exists and parked until handed it,
//! or made at the point of use; and [`within`], which puts a deadline on work that takes none.

use std::fmt;
use std::io;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;

use crate::manager::budget::Deadline;

/// A thread that serves one share of work, made in one of two ways.
///
/// Made before the work it serves ([`Standby::new`], [`Standby::with`]), it is parked until handed
/// its share with [`Standby::hand`], so a refusal to make it is known before the work starts. Handed
/// nothing — the child was never spawned, or needed nothing of it — it ends.
///
/// Made at the point of use ([`Standby::run_now`]), it is handed its item at once. That can fail, for
/// want of a thread, and the item then comes back unserved.
pub(crate) struct Standby<T>(mpsc::Sender<T>);

impl<T> fmt::Debug for Standby<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Standby")
    }
}

impl<T: Send + 'static> Standby<T> {
    /// Make the thread through `make` (the caller's way of making a thread, which may refuse) and park
    /// it until it is handed a share, which `serve` then runs on. The handle is the thread's, to join
    /// or drop.
    pub(crate) fn with(
        name: &str,
        make: impl FnOnce(&str, Box<dyn FnOnce() + Send>) -> io::Result<JoinHandle<()>>,
        serve: impl FnOnce(T) + Send + 'static,
    ) -> io::Result<(Standby<T>, JoinHandle<()>)> {
        let (tx, rx) = mpsc::channel::<T>();
        let thread = make(
            name,
            Box::new(move || {
                if let Ok(share) = rx.recv() {
                    serve(share);
                }
            }),
        )?;
        Ok((Standby(tx), thread))
    }

    /// Hand the thread its share. It is parked in `recv` until then, so this cannot fail; were it
    /// to, the share comes back.
    pub(crate) fn hand(self, share: T) -> Result<(), T> {
        self.0.send(share).map_err(|mpsc::SendError(share)| share)
    }
}

impl<T: Send + 'static> Standby<T> {
    /// A standby on a `std::thread`, whose handle is dropped: a failure to make it is `io::Error`,
    /// and under test the hook may refuse it.
    pub(crate) fn new(name: &str, serve: impl FnOnce(T) + Send + 'static) -> io::Result<Standby<T>> {
        #[cfg(test)]
        test_hook::make()?;
        let (standby, _thread) = Standby::with(
            name,
            |name, run| std::thread::Builder::new().name(name.to_string()).spawn(run),
            serve,
        )?;
        Ok(standby)
    }

    /// Make a thread now and run `serve` on `item` there, for work with no earlier moment to make
    /// the thread in. With no thread to be had `item` comes back, still unserved.
    #[cfg_attr(not(unix), allow(dead_code, reason = "only a unix child is reaped on a thread"))]
    pub(crate) fn run_now(name: &str, item: T, serve: impl FnOnce(T) + Send + 'static) -> Result<(), T> {
        match Standby::new(name, serve) {
            Ok(standby) => standby.hand(item),
            Err(_) => Err(item),
        }
    }
}

/// `ask`'s answer, or `TimedOut` once `deadline` has passed. What it asks takes no time limit (the open of a file, the
/// lookup of an account), so it runs on a thread, which is left to end by itself when the system gives up. `what` says
/// what the answer is waited for, as in "the file was read".
pub(crate) fn within<T: Send + 'static>(
    deadline: Deadline,
    what: &str,
    ask: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let ran_out = || io::Error::new(io::ErrorKind::TimedOut, format!("the wait ran out before {what}"));
    let Some(remaining) = deadline.remaining() else {
        return ask();
    };
    if remaining.is_zero() {
        return Err(ran_out());
    }
    let (answer, answered) = mpsc::channel();
    let asker = Standby::new("goetia timed look", move |()| {
        // Nobody listens once the deadline has passed.
        _ = answer.send(ask());
    })?;
    // A thread that is gone has dropped `answer`, which the wait sees.
    _ = asker.hand(());
    answered.recv_timeout(remaining).unwrap_or_else(|e| {
        Err(match e {
            RecvTimeoutError::Timeout => ran_out(),
            RecvTimeoutError::Disconnected => io::Error::other(format!(
                "the thread that was asked ended without an answer before {what}"
            )),
        })
    })
}

/// Makes thread creation fail on demand, on this thread only, so the paths that must refuse to send
/// anything when it does are testable.
#[cfg(test)]
pub(crate) mod test_hook {
    use std::cell::Cell;
    use std::io;

    use crate::backend::test_allowance::{Allowance, spend};

    thread_local! {
        static THREADS: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// Let this thread make only `n` more threads, until the returned guard drops.
    pub(crate) fn threads(n: usize) -> Allowance {
        Allowance::set(&THREADS, n)
    }

    pub(super) fn make() -> io::Result<()> {
        spend(&THREADS, "no thread may be made (test hook)")
    }
}

#[cfg(test)]
#[path = "standby_tests.rs"]
mod standby_tests;
