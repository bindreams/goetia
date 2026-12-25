//! `Budget`/`Deadline`: the wait vocabulary shared by every backend's
//! `start`/`stop` wait path. `Budget` is how long a caller is willing to
//! wait; `Deadline` is the absolute instant [`Budget::start`] derives from
//! it. Pure Rust, no platform code.

use std::time::{Duration, Instant};

use crate::error::Hint;
use crate::spec::StopAction;

// Budget ==============================================================================================================

/// How long a caller is willing to wait for a service manager to report a
/// service running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Budget {
    /// Do not wait at all.
    Immediate,
    /// Wait up to this long.
    Bounded(Duration),
    /// Wait indefinitely.
    Unbounded,
}

impl Budget {
    /// How long a verb waits when no flag and no daemon says otherwise.
    pub const DEFAULT_WAIT: Duration = Duration::from_secs(10);
    pub const DEFAULT: Budget = Budget::Bounded(Self::DEFAULT_WAIT);

    /// The wait of a `stop` that names none: the daemon's own stop action, with
    /// [`StopAction::TEARDOWN_MARGIN`] to be torn down and recorded ([`StopAction::longest_stop`], which is
    /// that margin alone for `kill`, which sends nothing to answer); no bound for a stop action with no
    /// `timeout`.
    pub fn for_stop(action: &StopAction) -> Budget {
        action.longest_stop().map_or(Budget::Unbounded, Budget::Bounded)
    }

    /// Whether this budget permits any waiting at all. `false` for
    /// `Immediate` and for `Bounded(Duration::ZERO)` alike: a zero-length
    /// bound behaves as `Immediate` everywhere a caller branches on this, and
    /// folding it in here spares every call site from doing so. The one
    /// exception is a launchd task's `stop`, which matches on the budget itself:
    /// under every budget it waits for a queued start's pid and sends the run its
    /// first signal, as every backend's stop is issued. Under `Immediate` it
    /// returns `Ok` once it has sent the run its signal, without waiting for the
    /// exit; where launchd shows a pid the stop cannot reach, it reads again at
    /// once, and the same pid twice in a row ends it with nothing sent, as
    /// [`Error::StopUnconfirmed`](crate::Error::StopUnconfirmed). A zero bound is a bound that has run out, so after
    /// that signal it sends nothing more, does one reading (`read_up`), and
    /// returns `Ok` if the job is idle, else
    /// [`Error::WaitTimeout`](crate::Error::WaitTimeout), a pid launchd has
    /// not cleared included.
    pub fn waits(self) -> bool {
        !matches!(self, Budget::Immediate | Budget::Bounded(Duration::ZERO))
    }

    /// Start the clock: the absolute [`Deadline`] this budget resolves to
    /// starting now.
    ///
    /// `Immediate` yields an already-expired deadline (`Instant::now()`, not
    /// `now - something`, which can panic) so a caller that forgets to branch
    /// on [`Self::waits`] fails closed. `Bounded` uses `checked_add`, since
    /// `Instant + Duration` panics on overflow; a duration too large for the
    /// platform's clock is indistinguishable from `Unbounded`, and becomes it.
    pub fn start(self) -> Deadline {
        self.start_at(Instant::now())
    }

    /// This budget with `by` added to a bound: what a verb reports having waited when part of its wait was
    /// not counted against it, and, with `start_at` over the instant the verb began, its deadline.
    /// `Immediate` and `Unbounded` have no bound to move; a bound that overflows is [`Duration::MAX`], which
    /// no clock reaches, so its deadline never expires, as in [`Self::start`].
    pub fn extended(self, by: Duration) -> Budget {
        match self {
            Budget::Bounded(d) => Budget::Bounded(d.saturating_add(by)),
            other => other,
        }
    }

    /// [`Self::start`] as of `now`: a test can hold the instant fixed, and a verb that moves its budget
    /// ([`Self::extended`]) derives the deadline from the instant it began, so the two cannot drift.
    pub(crate) fn start_at(self, now: Instant) -> Deadline {
        match self {
            Budget::Immediate => Deadline(Some(now)),
            Budget::Bounded(d) => Deadline(now.checked_add(d)),
            Budget::Unbounded => Deadline(None),
        }
    }
}

/// The budget a *later* leg of a multi-step operation gets from a deadline
/// the earlier legs have been spending. `Deadline(None)` (unbounded) stays
/// `Unbounded`; a spent deadline becomes `Immediate`; otherwise
/// `Bounded(remaining)`. Normalises the zero case at the one place it is
/// manufactured, so it agrees with [`Budget::waits`] by construction.
///
/// `Immediate` means "do not wait", which a bounded budget that ran out is
/// not: a caller that must tell the two apart compares against the budget it
/// started from, as `cli::restart`'s `leg` does.
pub fn budget_for(deadline: Deadline) -> Budget {
    budget_for_at(deadline, Instant::now())
}

/// [`budget_for`] as of `now`, so a test can hold the instant fixed.
fn budget_for_at(deadline: Deadline, now: Instant) -> Budget {
    match deadline.remaining_at(now) {
        None => Budget::Unbounded,
        Some(Duration::ZERO) => Budget::Immediate,
        Some(remaining) => Budget::Bounded(remaining),
    }
}

// timed_out ===========================================================================================================

/// The one [`crate::Error::WaitTimeout`] constructor, so all three backends
/// word an expiry identically (as `decide::foreign_recovery` does for its
/// condition).
///
/// `awaited` is `"running"` or `"stopped"`, and nothing else.
///
/// Takes the `Budget` because a backend holds that, not the original
/// duration, and because only a `Bounded` budget can expire: `Immediate`
/// never waited, and `Unbounded` never ends. Reaching here with either is a
/// backend reporting an expiry that cannot have happened, hence the
/// `debug_assert!`. A zero-length bound is a bound: a backend that still waits
/// for something under it (a launchd task's `stop`, which waits for a queued
/// start's pid whatever the budget) reports its expiry here, though
/// [`Budget::waits`] folds it into `Immediate` for the callers that branch on it.
pub fn timed_out(id: &str, awaited: &'static str, budget: Budget) -> crate::Error {
    debug_assert!(
        matches!(budget, Budget::Bounded(_)),
        "only a Bounded budget can expire, got {budget:?}"
    );
    debug_assert!(
        matches!(awaited, "running" | "stopped"),
        "awaited is `running` or `stopped`, got {awaited:?}"
    );
    crate::Error::WaitTimeout {
        id: id.to_string(),
        awaited,
        waited: match budget {
            Budget::Bounded(d) => d,
            Budget::Immediate | Budget::Unbounded => Duration::ZERO,
        },
        note: "The request was not cancelled, so it may still get there".to_string(),
        hints: vec![
            crate::error::status_hint(id),
            "Wait longer with `--timeout <duration>` or `--no-timeout`".into(),
        ],
    }
}

/// The [`crate::Error::ProcessWaitTimeout`] constructor: a `stop` that SCM confirmed ran out of
/// `budget` waiting for the service's process `pid` to exit.
///
/// Takes the `Budget` for the reasons [`timed_out`] does. `terminate_failed` is why ending the
/// process failed, if it did; the error names it, and does not take it as its source.
pub fn process_timed_out(
    id: &str,
    pid: u32,
    budget: Budget,
    terminate_failed: Option<std::sync::Arc<std::io::Error>>,
) -> crate::Error {
    debug_assert!(
        matches!(budget, Budget::Bounded(d) if d > Duration::ZERO),
        "only a non-zero Bounded budget can expire, got {budget:?}"
    );
    crate::Error::ProcessWaitTimeout {
        id: id.to_string(),
        pid,
        waited: match budget {
            Budget::Bounded(d) => d,
            Budget::Immediate | Budget::Unbounded => Duration::ZERO,
        },
        terminate_failed,
        note: "The files it runs stay in use until it exits".to_string(),
        hints: vec![process_exit_hint(id, pid, "stop")],
    }
}

/// The hint of [`process_timed_out`] for a wait of `goetia daemon <subcommand>`.
pub(crate) fn process_exit_hint(id: &str, pid: u32, subcommand: &str) -> Hint<'static> {
    Hint::new(format!(
        "Wait until process {pid} has exited before you replace the files it runs. To have `goetia daemon {subcommand} {id}` wait longer \
         next time, pass `--timeout <duration>` or `--no-timeout`"
    ))
}

// Deadline ============================================================================================================

/// An absolute instant a [`Budget`] resolves to via [`Budget::start`].
/// `None` means unbounded — never expires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadline(Option<Instant>);

impl Deadline {
    /// The absolute instant this deadline expires at; `None` = unbounded.
    /// `bounded::wait_bounded` hands it straight to the deadline-native
    /// `cosca::Child::wait_deadline`; the unbounded case is a different call,
    /// not an invented timeout.
    pub fn at(&self) -> Option<Instant> {
        self.0
    }

    /// Time left until expiry, saturating at `Duration::ZERO` rather than
    /// going negative. `None` = unbounded, never expires.
    pub fn remaining(&self) -> Option<Duration> {
        self.remaining_at(Instant::now())
    }

    /// [`Self::remaining`] as of `now`, so a test can hold the instant fixed.
    fn remaining_at(&self, now: Instant) -> Option<Duration> {
        self.0.map(|deadline| deadline.saturating_duration_since(now))
    }

    pub fn expired(&self) -> bool {
        self.remaining() == Some(Duration::ZERO)
    }

    /// Whether this deadline comes before `other`; an unbounded one never does, and any bounded one comes
    /// before an unbounded one.
    pub fn ends_before(&self, other: Deadline) -> bool {
        match (self.0, other.0) {
            (Some(a), Some(b)) => a < b,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }

    /// This deadline of a start that has failed, for what goetia reads and looks at only to report the failure: at most
    /// [`Budget::DEFAULT`] from now, since the start itself is over.
    pub(crate) fn for_report(self) -> Deadline {
        let latest = Budget::DEFAULT.start();
        if self.ends_before(latest) { self } else { latest }
    }

    /// [`Self::remaining`] in whole milliseconds, rounded up, capped below
    /// `u32::MAX` (which means `INFINITE` to `SleepEx`). `None` = unbounded
    /// — pass `INFINITE` deliberately.
    pub fn remaining_millis_capped(&self) -> Option<u32> {
        self.remaining_millis_capped_at(Instant::now())
    }

    fn remaining_millis_capped_at(&self, now: Instant) -> Option<u32> {
        let remaining = self.remaining_at(now)?;
        let millis = millis_ceil(remaining);
        debug_assert!(millis < u32::MAX, "must never collide with SleepEx's INFINITE");
        debug_assert!(
            millis != 0 || remaining.is_zero(),
            "a Some(0) return must imply expired"
        );
        Some(millis)
    }

    /// Calls `sleep` with [`Self::remaining_millis_capped`] until it returns
    /// `true` (woken) or the deadline passes (`false`). A `sleep` that returns
    /// `false` with time left (a capped interval) is called again with what is
    /// left.
    pub fn sleep_until_woken(&self, sleep: impl FnMut(Option<u32>) -> bool) -> bool {
        self.sleep_until_woken_at(Instant::now, sleep)
    }

    /// [`Self::sleep_until_woken`] reading the time from `now`, so a test can advance it.
    fn sleep_until_woken_at(
        &self,
        mut now: impl FnMut() -> Instant,
        mut sleep: impl FnMut(Option<u32>) -> bool,
    ) -> bool {
        loop {
            let remaining = self.remaining_millis_capped_at(now());
            if remaining == Some(0) {
                return false;
            }
            if sleep(remaining) {
                return true;
            }
        }
    }
}

/// `d` in whole milliseconds, rounded **up**, saturating at `u32::MAX - 1`.
///
/// Divides first and adjusts after: the obvious `(d + 999_999ns) / 1ms`
/// panics on `Duration::MAX`. This form is total over the whole `Duration`
/// range.
fn millis_ceil(d: Duration) -> u32 {
    // `as_millis` truncates; add one back iff anything was truncated. Whole
    // seconds contribute exact milliseconds, so only the sub-second part can
    // truncate.
    let ceil = d.as_millis() + u128::from(!d.subsec_nanos().is_multiple_of(1_000_000));
    u32::try_from(ceil).unwrap_or(u32::MAX).min(u32::MAX - 1)
}

#[cfg(test)]
#[path = "budget_tests.rs"]
mod budget_tests;
