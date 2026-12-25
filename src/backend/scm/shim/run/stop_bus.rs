//! The stop signal shared between the SCM control-handler callback and the
//! service thread, and the composition that lets that thread block on either
//! "the child exited" or "a stop was requested" without polling.
//!
//! Process-tree waiting is `cosca::Child`'s job (`service.rs` spawns and
//! contains the daemon with it); this module supplies the piece `cosca` does not: a way to
//! interrupt a blocking `child.wait()` when SCM delivers `Stop`. It also
//! performs the actual tree teardown once a stop is observed — see
//! [`Supervisor::wait_for_child_or_stop`]'s doc comment for why that has to
//! happen here rather than back in the caller.
//!
//! The thread that performs that blocking wait is made before the daemon is
//! spawned, never after — see [`Waiter`].
//!
//! [`StopBus`] is only the gate. [`Supervisor`] holds it with the [`Os`] and [`Log`] the run uses.

use std::io;
use std::process::ExitStatus;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use cosca::CtrlEvent;
use cosca::containment::TreeDrain;
use cosca::stop::SendOutcome;

use crate::backend::scm::exit_status::Reported;

use super::logging::Log;
use super::os::{AskError, Os, Spawned};
use crate::backend::standby::Standby;
use crate::error::{log_line, os_error_in};
use crate::spec::{DaemonSpec, StopRequest};

/// How the run ends, decided once under the [`StopBus`] mutex: a stop accepted before the exit is
/// decided wins over any failure; an exit decided first is reported whatever stop follows. SCM
/// acknowledges that later stop anyway, and restarts the service if the restart policy covers the
/// exit.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Fate {
    #[default]
    Open,
    /// A stop was accepted: the run reports clean (or the incomplete-stop record).
    Stopped,
    /// A failure was decided: a later stop does not change it.
    Failed,
}

#[derive(Default)]
struct Gate {
    fate: Fate,
    /// Set by the waiter when its `child.wait()` returns. Reset by [`Supervisor::wait_for_child_or_stop`]
    /// before each wait.
    child_done: bool,
    /// Set by the waiter when its `child.wait()` failed: the OS error code, if the failure has one.
    /// `Some` means the daemon's fate is unknown and nothing else is watching it.
    wait_failure: Option<Option<i32>>,
}

/// The gate between the SCM control handler, the service thread and the waiter thread. It holds
/// the gate and nothing else, so the control handler needs no [`Os`] and no [`Log`]. Only
/// [`Supervisor::new`] makes one outside this module's tests, so a run's bus is the one its
/// waiters report to.
pub(crate) struct StopBus {
    state: Mutex<Gate>,
    cvar: Condvar,
}

/// What ended [`Supervisor::wait_for_child_or_stop`]'s wait, as [`StopEvent::Began`] tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitEnd {
    /// A stop was accepted (even if the daemon exited as well: the stop wins).
    Stop,
    /// The daemon exited, or its wait failed, with no stop accepted.
    Exit,
}

/// What [`Supervisor::wait_for_child_or_stop`] tells its observer of the stop: `Began` once, then `Progress` any number
/// of times, never before `Began`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopEvent {
    /// The wait has ended, by `WaitEnd`, and nothing has been asked, waited for or torn down yet.
    Began(WaitEnd),
    /// The stop is going on: an ask-and-wait plan has waited a slice of its time for the tree, or paused between asks
    /// with time left, and goes on. Never after the wait for the tree has ended, and never for another plan.
    Progress,
}

/// What an accepted stop does before the teardown. One function runs it
/// ([`Supervisor::wait_for_child_or_stop`]); a plan only says how much of it. A run derives its plan once, from its
/// spec ([`StopPlan::of`]), and hands it to everything that needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopPlan {
    /// Ask the daemon to exit with `ask`, then wait for its whole tree for `timeout` (`None`: as long as it
    /// takes), counted from when the supervisor saw the stop. A service whose `send-signal` asks.
    AskAndWait { ask: AskWith, timeout: Option<Duration> },
    /// No ask, no wait: the teardown at once. `send-signal: kill`.
    AtOnce,
    /// No ask; wait for the daemon's own exit with no cap of goetia's, then the teardown. For a task, whose stop is
    /// the console close event; see the module doc of `shim::run::task`.
    WaitOnly,
}

/// What a stop asks the daemon with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskWith {
    /// A console event, sent through cosca's proxy to every process on the daemon's console.
    Console(CtrlEvent),
    /// `WM_CLOSE`, posted by the shim itself to the visible, unowned top-level windows of the daemon's tree.
    CloseWindows,
}

impl AskWith {
    /// What the log calls it.
    fn name(self) -> &'static str {
        match self {
            AskWith::Console(CtrlEvent::CtrlC) => "Ctrl+C",
            AskWith::Console(CtrlEvent::CtrlBreak) => "Ctrl+Break",
            AskWith::CloseWindows => "WM_CLOSE",
        }
    }
}

impl StopPlan {
    /// The plan a daemon's stop runs.
    pub(super) fn of(spec: &DaemonSpec) -> StopPlan {
        match spec {
            DaemonSpec::Task(_) => StopPlan::WaitOnly,
            DaemonSpec::Service(service) => {
                let ask = match service.stop_action.send_signal.request() {
                    Some(StopRequest::CtrlC) => AskWith::Console(CtrlEvent::CtrlC),
                    Some(StopRequest::CtrlBreak) => AskWith::Console(CtrlEvent::CtrlBreak),
                    Some(StopRequest::WmClose) => AskWith::CloseWindows,
                    // `kill`, and a native signal, which `install` refuses on Windows.
                    None | Some(StopRequest::Native) => return StopPlan::AtOnce,
                };
                StopPlan::AskAndWait {
                    ask,
                    timeout: service.stop_action.timeout,
                }
            }
        }
    }

    /// What the plan asks the daemon with, if it asks.
    pub(super) fn ask_with(self) -> Option<AskWith> {
        match self {
            StopPlan::AskAndWait { ask, .. } => Some(ask),
            StopPlan::AtOnce | StopPlan::WaitOnly => None,
        }
    }

    /// Whether the stop sends a console event, which goes through cosca's proxy: that needs a host that called
    /// `init_helpers`, and a shim that does not ignore Ctrl+C.
    pub(super) fn needs_proxy(self) -> bool {
        matches!(
            self,
            StopPlan::AskAndWait {
                ask: AskWith::Console(_),
                ..
            }
        )
    }
}

/// What a stop saw of the root's own exit: the fact the teardown is chosen by.
pub enum RootExit {
    /// The root was not seen to exit before the teardown (or the waiter's wait failed, so it is not known to have).
    NotSeen,
    /// The root exited by itself, when the stop was seen or during its plan, and a read of the process gave its
    /// status.
    Status(ExitStatus),
    /// The root exited by itself and no read gave its status: the waiter's `wait()` has it.
    Unread,
}

pub enum WaitOutcome {
    ChildExited,
    /// The waiter's `child.wait()` failed, so whether the daemon ended was unknown. The tree kill was
    /// sent, so the shim may report a restartable failure. `os_error` is the
    /// failure's OS error code. When the kill could not be sent the outcome is
    /// [`WaitOutcome::DaemonMayRun`] or [`WaitOutcome::TreeMayRun`] instead.
    WaitFailed {
        os_error: Option<i32>,
    },
    /// A stop was requested, and its plan ran: the ask and the wait it made, then the teardown, whose
    /// tree kill was sent (or the daemon had exited, and its tree was ended).
    Stopping(RootExit),
    /// The daemon may still be running: `send_kill_tree` and the direct-child fallback both failed, after
    /// a stop or a failed wait. See [`Supervisor::wait_for_child_or_stop`] for why this is a return
    /// rather than a wait, and `Reported::incomplete_stop` for what the caller reports for it.
    DaemonMayRun,
    /// `send_kill_tree` failed, after a stop or a failed wait, and the direct child was killed and reaped:
    /// its descendants may still be running. The caller reports `Reported::incomplete_stop` for it
    /// too.
    TreeMayRun,
}

// Waiter ==============================================================================================================

/// The thread [`Supervisor::wait_for_child_or_stop`]'s blocking `child.wait()` runs on, made before
/// the daemon is spawned and parked until it is handed that daemon. Handed nothing — the spawn
/// failed, so there is nothing to wait on — it ends.
///
/// **Why it is made first, and never after.** This wait is the only thing that ever observes the
/// daemon exiting or tears its tree down on a stop. Making it after the spawn means a daemon can
/// be running before the shim knows whether anything can watch it, and the OS refusing a thread
/// there leaves that daemon orphaned: nothing waiting on it, nothing to stop it, no kill-tree
/// teardown — with SCM told, at best, that its service just died. `std::thread::Scope::spawn`
/// could not even report that refusal: it has no `Result` and panics, taking the service process
/// down with the daemon already up.
/// [`std::thread::Builder::spawn`] returns `io::Result`, which is what lets the refusal be a
/// clean start failure with nothing launched — see `service::launch`, the one caller that
/// enforces the order.
///
/// A [`Standby`] of the daemon the thread waits on.
pub struct Waiter {
    standby: Standby<Arc<dyn Spawned>>,
    thread: std::thread::JoinHandle<()>,
    /// The bus this waiter's thread reports the child's exit to, so
    /// [`Supervisor::wait_for_child_or_stop`] can check it is the bus that will
    /// be waiting for that report. A waiter handed to any other bus leaves
    /// that bus's `wait_while` with no waker at all in the no-stop case — the
    /// permanent hang this module exists to avoid, reached with no OS failure
    /// involved. One `Arc` clone per waiter is what makes that checkable
    /// rather than conventional.
    bus: Arc<StopBus>,
}

impl Waiter {
    fn new(os: &dyn Os, log: &Arc<Log>, bus: &Arc<StopBus>, id: &str) -> io::Result<Waiter> {
        let reporting_to = Arc::clone(bus);
        let bus = Arc::clone(bus);
        let log = Arc::clone(log);
        let id = id.to_string();
        let (standby, thread) = Standby::with(
            "goetia-shim-waiter",
            |name, run| os.thread(name, run),
            move |child: Arc<dyn Spawned>| {
                // A panic from here on reports as a failed wait, or `wait_while` would have no waker.
                let mut report = ReportOnPanic { bus: &bus, armed: true };
                // Notified on `Err` too: nothing else wakes `wait_while` in the no-stop case.
                let failure = child.wait().err().map(|e| {
                    log.failure(&id, &wait_failed(&e));
                    os_error_in(&e)
                });
                bus.report_done(failure);
                report.armed = false;
            },
        )?;
        Ok(Waiter {
            standby,
            thread,
            bus: reporting_to,
        })
    }

    /// End a waiter that is never handed a daemon, and wait for its thread, so that nothing of
    /// this run is left running when the launch fails.
    pub(super) fn stand_down(self) {
        drop(self.standby);
        // A panic of the thread is of nothing it was handed: it was handed nothing.
        let _ = self.thread.join();
    }

    /// Hand the thread the daemon to wait on, and give back its handle to join once that wait can
    /// return — see [`Supervisor::wait_for_child_or_stop`], which is the only place that joins it.
    fn watch(self, child: Arc<dyn Spawned>) -> std::thread::JoinHandle<()> {
        let handed = self.standby.hand(child);
        debug_assert!(
            handed.is_ok(),
            "the waiter thread ended before it was handed the daemon"
        );
        self.thread
    }
}

impl StopBus {
    fn new() -> StopBus {
        StopBus {
            state: Mutex::new(Gate::default()),
            cvar: Condvar::new(),
        }
    }

    /// Called from the SCM control handler (`service::control_handler`), on the dispatcher thread.
    /// Only ever sets a flag and wakes waiters — it never acts on the child
    /// itself. Acting directly from this callback (calling `send_kill_tree()`
    /// here) could not know whether the service thread has spawned the child
    /// yet, so a stop delivered in that gap could kill nothing and be silently
    /// lost. Routing the actual kill through the service thread, gated on this
    /// same flag re-checked at every wake-up, means a stop is never missed
    /// regardless of when it arrives.
    ///
    /// Returns whether the stop was accepted: not once [`StopBus::settle`] has decided a failure,
    /// which is then reported as it is. A stop accepted here makes `settle` report clean.
    pub fn request_stop(&self) -> bool {
        let mut g = self.state.lock().expect("StopBus mutex poisoned");
        if g.fate == Fate::Failed {
            return false;
        }
        g.fate = Fate::Stopped;
        self.cvar.notify_all();
        true
    }

    /// The one wait on the gate: until `until` holds of it, or, given a `pace`, until that has passed. Says whether
    /// `until` holds. A `pace` only spaces a loop that re-reads the real condition it waits for between calls: its
    /// expiry proves nothing.
    fn wait_until(&self, pace: Option<Duration>, until: impl Fn(&Gate) -> bool) -> bool {
        let g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let g = match pace {
            None => self
                .cvar
                .wait_while(g, |g| !until(g))
                .unwrap_or_else(PoisonError::into_inner),
            Some(pace) => {
                self.cvar
                    .wait_timeout_while(g, pace, |g| !until(g))
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
        };
        until(&g)
    }

    /// Waits until a stop has been accepted or `pace` has passed, and says whether one has.
    pub(super) fn stopped_within(&self, pace: Duration) -> bool {
        self.wait_until(Some(pace), |g| g.fate == Fate::Stopped)
    }

    /// Decide how the run ends when `candidate` is what the daemon's end amounts to. An accepted
    /// stop wins over any candidate (terminating the daemon's job makes it exit non-zero, which a
    /// commanded stop must not report as a failure) and the result is [`Reported::Clean`]. Otherwise
    /// the result is `candidate`, and a failure among those closes the bus to later stops.
    ///
    /// Check and decision are one critical section with [`StopBus::request_stop`], so a stop is
    /// either accepted before the exit is decided or arrives after it, never both.
    pub fn settle(&self, candidate: Reported) -> Reported {
        let mut g = self.state.lock().expect("StopBus mutex poisoned");
        match (g.fate, candidate) {
            (Fate::Stopped, _) => Reported::Clean,
            (_, Reported::Clean) => Reported::Clean,
            (_, failure) => {
                g.fate = Fate::Failed;
                failure
            }
        }
    }

    /// Close the bus to later stops: the exit is decided, and a later stop must not change it. A
    /// stop accepted already stays accepted.
    fn refuse_stops(&self) {
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if g.fate == Fate::Open {
            g.fate = Fate::Failed;
        }
    }

    /// Whether a stop has been accepted: for task mode's look right before its spawn.
    pub(super) fn stop_accepted(&self) -> bool {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).fate == Fate::Stopped
    }

    /// Whether the waiter has reported its wait over, and with what failure, if any.
    fn exit_report(&self) -> (bool, Option<Option<i32>>) {
        let g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        (g.child_done, g.wait_failure)
    }

    /// Waits until the waiter has reported its wait over or `pace` has passed, and says whether it has. The report
    /// is made for a failed wait too: [`StopBus::exit_report`] says which it was.
    fn exited_within(&self, pace: Duration) -> bool {
        self.wait_until(Some(pace), |g| g.child_done)
    }

    /// Blocks until the waiter has reported that its wait is over, whatever it ended in. For a caller that
    /// knows the root has exited, so the report is on its way.
    pub(super) fn await_exit_report(&self) {
        self.wait_until(None, |g| g.child_done);
    }

    /// The waiter's report that its wait is over, with the failure it ended in, if any.
    fn report_done(&self, failure: Option<Option<i32>>) {
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        g.wait_failure = failure;
        g.child_done = true;
        self.cvar.notify_all();
    }
}

// Supervisor ==========================================================================================================

/// What one run of the service supervises with: the [`Os`] it asks, the [`Log`] every failure of the
/// run goes to, and the [`StopBus`] gate the control handler shares. A run has one [`Log`], shared by
/// the clones of the supervisor's `Arc<Log>` (the [`Waiter`]'s thread holds one), so the daemon-log
/// path [`Log::set_daemon_log`] records is the one the waiter thread logs to too.
pub struct Supervisor {
    pub(crate) os: Arc<dyn Os>,
    pub(crate) log: Arc<Log>,
    pub(crate) bus: Arc<StopBus>,
    progress_period: Duration,
}

impl Supervisor {
    /// A supervisor whose spawns and threads go through `os`, and whose supervisor and waiter
    /// threads report failures to `log`. `progress_period` is the longest one slice of the wait for the tree is
    /// ([`PROGRESS_PERIOD`] in a run).
    pub fn new(os: Arc<dyn Os>, log: Arc<Log>, progress_period: Duration) -> Supervisor {
        Supervisor {
            os,
            log,
            bus: Arc::new(StopBus::new()),
            progress_period,
        }
    }

    /// The thread that will run the blocking `child.wait()` for the next wait, made before the
    /// daemon it will wait on is spawned. (The supervisor's own wait blocks on the gate's condvar;
    /// the [`Waiter`]'s thread is what blocks on the child.) See [`Waiter`] for why that order is
    /// the whole point, and `io::Result` rather than a panic the whole mechanism.
    pub fn waiter(&self, id: &str) -> io::Result<Waiter> {
        Waiter::new(&*self.os, &self.log, &self.bus, id)
    }

    /// Block until `child` exits or a stop is requested, returning which. On a stop, first runs `plan`
    /// (the ask and the wait of [`StopPlan::AskAndWait`], the wait for the daemon's own exit of
    /// [`StopPlan::WaitOnly`], or nothing), then tears the whole contained tree down (`send_kill_tree`, with a
    /// fallback to killing just the direct child — see below) before
    /// returning, and says in its return value whether that teardown
    /// succeeded.
    ///
    /// `observe` is told [`StopEvent::Began`] exactly once, as soon as the wait has ended for any reason (a stop,
    /// the child exiting, a failed wait) and before anything is asked, waited for or torn down, with no lock held,
    /// with a [`WaitEnd`] saying whether an accepted stop or the daemon's own end ended the wait. It is where the
    /// service reports `STOP_PENDING`, so that SCM never reads it as running while the daemon is being stopped,
    /// and where a task records the stop before the wait that may outlast the shim.
    ///
    /// It is told [`StopEvent::Progress`], from the calling thread and only after `Began`, while an ask-and-wait plan
    /// goes on: after each slice of the wait for the tree (at most the supervisor's period, [`PROGRESS_PERIOD`] in a run)
    /// that left members and had a next one, and after each pause of the re-ask loop whose deadline has not passed
    /// (another ask follows only if the daemon is still there).
    /// The service reports `STOP_PENDING` with a higher checkpoint in it, which is what keeps Windows from ending a
    /// service whose stop takes long at a shutdown. Nothing is told while an ask is being made: cosca's
    /// proxy has 20 s at most to answer ([`ASK_CAP`]), and its start and its end come on top.
    ///
    /// **The read** of the process, once, where the stop is seen and before `Began` (a read that fails counts as
    /// gone if the waiter has reported the exit): a root already gone is
    /// told as [`WaitEnd::Exit`], not [`WaitEnd::Stop`], and no plan runs for it. The status the read gives is the
    /// root's exit, whatever the waiter reports after it, and [`WaitOutcome::Stopping`] carries it.
    ///
    /// **The plan** runs only for a stop accepted with the daemon not yet read as gone. The
    /// `timeout` of an ask-and-wait is counted from when this call saw the stop. A daemon that exited
    /// before the plan is neither asked nor waited for, and the tree it left is ended as after any exit. A
    /// wait-only plan has no `timeout`: it waits as long as the daemon lives, so what ends the daemon is outside
    /// this call (a task's close event, which Windows follows by ending the shim).
    /// The ask's answers are mapped in one place ([`judge`]). The waiter stays in `child.wait()`
    /// throughout, which cosca supports beside `terminate_tree` and `wait_tree_timeout`.
    ///
    /// **Which teardown** is chosen by the status a read gave, the stop's or one the plan made, and with none by the
    /// waiter's report once the plan is over: after an exit, `terminate_exited_tree` (no direct-child fallback; its
    /// failure is [`WaitOutcome::TreeMayRun`]), otherwise `kill_for_stop`.
    ///
    /// **Not cosca's `graceful_shutdown_tree`**, which ends by waiting with no deadline for every member
    /// its sweep killed: the standing rule below against that wait would be broken.
    ///
    /// `waiter` is consumed here: it was made before `child` was spawned
    /// ([`Waiter`]), and this is where it is handed the daemon it was made
    /// for. Taking it by value is what makes "no waiter, no wait" checkable
    /// at the call site rather than a convention; the `debug_assert` below
    /// does the same for *which* bus it was made for, since a waiter that
    /// reports to another bus would leave this wait with no waker.
    ///
    /// **Why the teardown happens here, inside this call, rather than in the
    /// caller after it returns.** The [`Waiter`]'s thread performs the real,
    /// blocking `child.wait()`, and this call joins it before returning, so
    /// that wait must itself return before this function can. For a daemon
    /// that does not exit on its own — the ordinary `protocol: plain` case —
    /// nothing makes `child.wait()` return except killing the child. If the
    /// kill happened only after this call returned, the join would block
    /// forever waiting for a worker that is parked on a process nothing has
    /// told it to kill yet — a deadlock on every commanded stop of a running
    /// daemon, not a rare case. Killing first, then joining, is what lets
    /// that wait actually resolve.
    ///
    /// **Why it joins at all**, rather than leaving the waiter detached: the
    /// waiter thread holds an `Arc<dyn Spawned>`, so a detached one would keep the
    /// child alive past the caller's own drop. The one arm that does not join
    /// is the one that already knows that wait cannot complete, and says so
    /// in its return value — see below.
    ///
    /// **A panic between the hand-off and that join detaches the waiter**: a
    /// panic at one of the `expect`s below (or inside `send_kill_tree`/`kill`)
    /// drops the `JoinHandle` instead of joining it,
    /// and the detached thread still holds an `Arc<dyn Spawned>` clone — so the
    /// caller's own `Arc` going out of scope during unwind does not drop
    /// the last reference, and `cosca::Child::drop`'s kill-tree teardown
    /// does not run. The daemon's Job Object is `KILL_ON_JOB_CLOSE`, so the
    /// tree still dies once the shim process exits; what is lost is the
    /// teardown before that. Worth knowing before anyone makes one of those
    /// `expect`s recoverable.
    ///
    /// **`send_kill_tree` can itself fail to kill anything** — a refused job termination, or a refused
    /// handle kill, since `send_kill_tree` ends in the same direct-handle kill the fallback below
    /// re-issues. A refused `TerminateJobObject` is a `Containment` over the `Io` that holds the OS
    /// code, so the code sits down the `source()` chain and nothing should match on the top variant.
    /// (The daemon always has a Job Object: `service::launch` refuses any other containment, so
    /// `Unsupported` does not arrive here.)
    /// That is exactly the same deadlock at one remove: if nothing kills the
    /// child, the background thread's `wait()` still never returns.
    /// `child.kill()` — the direct process handle, no containment required —
    /// is the fallback that lets the wait below resolve anyway. On a
    /// contained child it is a second attempt rather than a new idea:
    /// `send_kill_tree` ends in that same handle kill as its own backstop, so
    /// what the fallback is really for is a refusal transient enough to
    /// clear between the two. It cannot reach
    /// any of the child's own descendants, so a `send_kill_tree` failure
    /// genuinely does mean a reduced guarantee (root killed, tree possibly
    /// not), not merely a doc footnote. Both failures are always logged.
    ///
    /// **If that fallback `kill` fails too, the waiter is left detached and
    /// this call returns [`WaitOutcome::DaemonMayRun`]** ([`kill_for_stop`]
    /// returning [`Teardown::Failed`] below — the one path that does not join). Two failed kills are
    /// positive evidence that nothing has told the child to exit, so the
    /// waiter's `child.wait()` cannot return and joining it would block for
    /// as long as that child lives: `run_service` would never reach
    /// `report_stopped`, SCM's stop would never complete, and the service —
    /// which reads `STOP_PENDING` throughout its own teardown ([`StopEvent::Began`]),
    /// accepting no stop — could then be neither stopped nor
    /// uninstalled for the daemon's whole remaining life. Skipping the join
    /// on that one arm bounds nothing and races nothing, because the wait it
    /// would wait for is already known not to resolve. What it gives up is the
    /// guarantee the join buys on every other path — the daemon is not reaped
    /// and may well still be running — so the outcome is a distinct one,
    /// reported as `Reported::incomplete_stop` rather than a clean one. The
    /// detached thread still holds its own `Arc<dyn Spawned>` clone, so this is
    /// memory-safe, and if the child ever does exit its `wait()` returns and
    /// that clone drops.
    ///
    /// **A failed wait is not evidence the daemon ended**, so the tree is killed as for a stop. The
    /// failure may be reported as one SCM restarts only if `send_kill_tree` succeeded; the daemon always
    /// runs in a Job Object (`service::launch` refuses any other containment), where `Ok` means
    /// `TerminateJobObject` succeeded. Otherwise (the tree kill failed, even if the direct child's
    /// fallback worked) the outcome is [`WaitOutcome::TreeMayRun`] (and [`WaitOutcome::DaemonMayRun`]
    /// when it failed too), and the bus refuses later
    /// stops: a refused termination leaves the members running indefinitely, and reporting a
    /// restartable failure over them would start a second copy beside them.
    ///
    /// **A stop whose tree kill failed** is [`WaitOutcome::TreeMayRun`] too, even when the direct
    /// child's fallback worked: its descendants may still run.
    ///
    /// **No drain after `send_kill_tree`.** It only sends the kill and never waits for a member:
    /// cosca's waiting call has no deadline, so a member stuck in a driver call would hold the stop
    /// for as long as it lives. Windows does not document `TerminateJobObject` as synchronous with
    /// member teardown, so members may still be exiting (holding a port or lock file) when STOPPED
    /// is reported.
    pub fn wait_for_child_or_stop(
        &self,
        waiter: Waiter,
        child: &Arc<dyn Spawned>,
        id: &str,
        plan: StopPlan,
        mut observe: impl FnMut(StopEvent),
    ) -> WaitOutcome {
        debug_assert!(
            Arc::ptr_eq(&waiter.bus, &self.bus),
            "this waiter was made for a different StopBus: it would report the child's exit to that one, \
             leaving this wait with no waker"
        );
        {
            let mut g = self.bus.state.lock().expect("StopBus mutex poisoned");
            g.child_done = false;
            g.wait_failure = None;
        }
        // After the reset, never before it: the waiter is parked until this
        // call, so nothing can report *this* child done until it is handed
        // one, and a reset afterwards could erase that report.
        let waiting = waiter.watch(Arc::clone(child));
        let g = self.bus.state.lock().expect("StopBus mutex poisoned");
        let g = self
            .bus
            .cvar
            .wait_while(g, |g| g.fate != Fate::Stopped && !g.child_done)
            .expect("StopBus mutex poisoned");
        let stopping = g.fate == Fate::Stopped;
        let wait_failure = g.wait_failure;
        // The `timeout` of an ask-and-wait is counted from here.
        let seen = Instant::now();
        // Release the lock before calling out — `observe` and `send_kill_tree`/`kill` need it
        // not, and holding it across a kernel call would block `request_stop()`/`settle()`
        // callers (e.g. a second, redundant SCM stop control) for no reason.
        drop(g);
        // The one read of the live process at the stop, before `Began`. Gone is decided here, once
        // ([`Supervisor::find_gone`]). A failed wait says nothing of the daemon: no read.
        let mut unreadable_told = false;
        let gone = if stopping && wait_failure.is_none() {
            self.find_gone(child.as_ref(), id, &mut unreadable_told)
        } else {
            None
        };
        observe(StopEvent::Began(if stopping && gone.is_none() {
            WaitEnd::Stop
        } else {
            WaitEnd::Exit
        }));
        let outcome = if !stopping && wait_failure.is_none() {
            WaitOutcome::ChildExited
        } else {
            // A failed wait says nothing of the daemon, and nothing is watching it: no ask, no wait.
            // The status a read of the process gave, which is the root's exit whatever the waiter reports later.
            let read_status = if !stopping || wait_failure.is_some() {
                None
            } else if let Some(gone) = gone {
                gone.status
            } else {
                let saw = SawStop {
                    at: seen,
                    unreadable_told,
                };
                self.run_plan(plan, child.as_ref(), id, saw, &mut || observe(StopEvent::Progress))
            };
            // By the waiter's report when no read gave a status: a daemon that exited, during the plan or before
            // it, is a tree to end, not a process to kill.
            let (exited, wait_failure) = match read_status {
                Some(_) => (true, None),
                None => self.bus.exit_report(),
            };
            let teardown = if exited && wait_failure.is_none() {
                if terminate_exited_tree(child.as_ref(), &self.log, id) {
                    Teardown::Tree
                } else {
                    Teardown::ExitedTreeLeft
                }
            } else {
                kill_for_stop(child.as_ref(), &self.log, id)
            };
            match (teardown, wait_failure) {
                // Returning here is what leaves `waiting` unjoined: nothing
                // can make the wait it holds return, so joining it would
                // block for the child's whole remaining life. See this
                // function's doc comment — this is the one path where the
                // return value does not mean "terminated".
                (Teardown::Failed, _) => {
                    if !stopping {
                        self.bus.refuse_stops();
                    }
                    return WaitOutcome::DaemonMayRun;
                }
                // Logged by `terminate_exited_tree`: the daemon itself exited.
                (Teardown::ExitedTreeLeft, _) => WaitOutcome::TreeMayRun,
                (Teardown::ChildOnly, _) => {
                    self.log.failure(id, &tree_unkilled());
                    if !stopping {
                        self.bus.refuse_stops();
                    }
                    WaitOutcome::TreeMayRun
                }
                _ if stopping => WaitOutcome::Stopping(match read_status {
                    Some(status) => RootExit::Status(status),
                    None if exited && wait_failure.is_none() => RootExit::Unread,
                    None => RootExit::NotSeen,
                }),
                (Teardown::Tree, os_error) => WaitOutcome::WaitFailed {
                    os_error: os_error.flatten(),
                },
            }
        };
        // Joined only now, after the kill above: the waiter's `child.wait()`
        // can return — the child exited on its own, or one of the two kills
        // reached it; the arm where neither is true returned above rather
        // than joining.
        if waiting.join().is_err() {
            self.log.failure(id, WAITER_PANICKED);
        }
        outcome
    }
}

// Stop plans ----------------------------------------------------------------------------------------------------------

/// How often the wait for the tree is cut, so that the stop can be reported as going on: the length of one slice.
pub(super) const PROGRESS_PERIOD: Duration = Duration::from_secs(5);

/// The longest an ask is given for cosca's proxy to answer, whatever the `timeout`. A call into the console host that
/// does not return hangs the proxy, and the stop reports no progress to Windows meanwhile; at a system shutdown Windows
/// ends a service whose checkpoint stays put for about 45 s, so an ask and the first [`PROGRESS_PERIOD`] after it have to
/// stay under that. A proxy that has not answered by then may have sent the event ([`Ask::MaySent`]): the daemon is
/// waited for.
const ASK_CAP: Duration = Duration::from_secs(20);

/// How long the asking pauses after the first answer to ask again ([`Ask::Again`]). Each console event starts a proxy
/// process, so the pause doubles ([`grown_pace`]) up to [`REASK_PACE_CEILING`]: the first re-ask is fast, which is the
/// case that matters (a daemon right after its start), and a program that can never be asked (a 32-bit GUI program
/// that cosca cannot read, or one that shows no window) is asked about once a second. A pause only spaces the re-asks
/// of a question each answer decides; a daemon's exit ends it at once.
const REASK_PACE_FIRST: Duration = Duration::from_millis(25);
const REASK_PACE_CEILING: Duration = Duration::from_secs(1);

/// The pause after `pace`: twice as long, up to the ceiling.
fn grown_pace(pace: Duration) -> Duration {
    pace.saturating_mul(2).min(REASK_PACE_CEILING)
}

/// What the supervisor knew when it saw an accepted stop, which the plan goes on from: when it saw it (the `timeout` of
/// an ask-and-wait counts from then), and whether a failed read of the process was told already.
#[derive(Clone, Copy)]
struct SawStop {
    at: Instant,
    unreadable_told: bool,
}

impl Supervisor {
    /// What an accepted stop does before the teardown, for a root that was not gone when the stop was seen
    /// ([`Supervisor::wait_for_child_or_stop`]). `saw` is what the supervisor knew of the stop. The status a read of the
    /// process gave, if one found the root gone during the plan.
    fn run_plan(
        &self,
        plan: StopPlan,
        child: &dyn Spawned,
        id: &str,
        saw: SawStop,
        on_progress: &mut impl FnMut(),
    ) -> Option<ExitStatus> {
        match plan {
            StopPlan::AtOnce => None,
            // No cap of goetia's: the stop that Windows delivered ends the program, or Windows ends the shim. The
            // waiter's report ends the wait, a failed wait's included ([`StopBus::exit_report`] says which).
            StopPlan::WaitOnly => {
                self.bus.await_exit_report();
                None
            }
            StopPlan::AskAndWait { ask, timeout } => self.ask_and_wait(child, id, ask, timeout, saw, on_progress),
        }
    }

    /// Ask the daemon's tree to exit, then wait for the whole tree to exit within what is left of `timeout`.
    ///
    /// The daemon's exit is read before every ask, and before the end of the asking ([`Supervisor::find_gone`]: the
    /// process itself, or the waiter's report when that read fails): one that has exited is neither asked (again) nor
    /// waited for. The first ask is told in the log before it is made, so that the line comes before whatever the daemon
    /// does in answer.
    ///
    /// The wait for an ask's answer is bounded by what is left of `timeout`, and by [`ASK_CAP`]. A tree is waited for after any answer that
    /// may mean `ask` was sent, whether or not the root has exited since: a launcher that was sent it can leave a worker
    /// shutting down. After an answer that nothing was sent there is no wait.
    ///
    /// **To delete when cosca ships it.** The two source tests ([`asking_again_can_help`]), when a `SendOutcome` of its
    /// own says so. This whole composition, when a graceful stop of cosca's asks again by itself, tells of its progress
    /// and does not drain.
    fn ask_and_wait(
        &self,
        child: &dyn Spawned,
        id: &str,
        ask: AskWith,
        timeout: Option<Duration>,
        saw: SawStop,
        on_progress: &mut impl FnMut(),
    ) -> Option<ExitStatus> {
        let SawStop {
            at: seen,
            mut unreadable_told,
        } = saw;
        let left = || timeout.map(|t| t.saturating_sub(seen.elapsed()));
        let spent = || timeout.is_some_and(|t| seen.elapsed() >= t);
        let mut asking_told = false;
        // The first answer to ask again on. A later one can be only that the `timeout` left no time to ask.
        let mut unasked = None;
        let mut pace = REASK_PACE_FIRST;
        loop {
            // Before the read, so that a daemon told as never asked was still running once its `timeout` was over.
            let over = spent();
            if let Some(gone) = self.find_gone(child, id, &mut unreadable_told) {
                if asking_told {
                    self.log.info(id, EXITED_UNASKED);
                }
                return gone.status;
            }
            if let Some(e) = &unasked
                && over
            {
                self.log.failure(id, &never_asked(ask, e));
                return None;
            }
            if !asking_told {
                asking_told = true;
                self.log.info(id, &asking(ask, left()));
            }
            let bound = left().map_or(ASK_CAP, |left| left.min(ASK_CAP));
            match judge(ask, child.terminate_tree(bound)) {
                Ask::Sent(None) => break,
                Ask::Sent(Some(e)) => {
                    self.log.warning(id, &sent_with_error(ask, &e));
                    break;
                }
                Ask::MaySent(e) => {
                    self.log.warning(id, &may_have_sent(ask, &e));
                    break;
                }
                Ask::NothingSent(e) => {
                    // It may have exited since the read above, which is then why nothing was sent. A console program in
                    // the last moments of its exit can still read as running and refuse the ask; its kill is then
                    // harmless.
                    if let Some(gone) = self.find_gone(child, id, &mut unreadable_told) {
                        self.log.info(id, EXITED_UNASKED);
                        return gone.status;
                    }
                    self.log.failure(id, &could_not_ask(ask, &e));
                    return None;
                }
                // Once the `timeout` is over a next turn ends the asking, after its read of the process.
                Ask::Again(e) => {
                    if !spent() {
                        if unasked.is_none() {
                            self.log.warning(id, &not_asked_yet(ask, &e));
                        }
                        if self.bus.exited_within(left().map_or(pace, |left| left.min(pace))) {
                            // A wait that failed is reported the same way, and told by its own failure line.
                            if self.bus.exit_report().1.is_none() {
                                self.log.info(id, EXITED_UNASKED);
                            }
                            return None;
                        }
                        pace = grown_pace(pace);
                        // Asked again after this pause, so the stop is still going on.
                        if !spent() {
                            on_progress();
                        }
                    }
                    unasked.get_or_insert(e);
                }
            }
        }
        let deadline = timeout.and_then(|timeout| seen.checked_add(timeout));
        match wait_for_tree(child, deadline, self.progress_period, on_progress) {
            // The job is empty, so the root has exited and its report is on its way.
            Ok(TreeDrain::AllMembersExited) => {
                self.log.info(id, EXITED_WITHIN_THE_WAIT);
                self.bus.await_exit_report();
            }
            Ok(TreeDrain::AllMarkersClosed) => self.log.warning(id, MARKERS_CLOSED),
            // Only a wait with a `timeout` ends with members left: one with none goes on.
            Ok(TreeDrain::MembersRemain) => {
                debug_assert!(timeout.is_some(), "a wait with no timeout ended with members left");
                if let Some(timeout) = timeout {
                    self.log.warning(id, &tree_not_seen_to_exit(timeout));
                }
            }
            Err(e) => self.log.failure(id, &wait_tree_failed(&e)),
        }
        None
    }

    /// The daemon's root, if it is gone: the process itself says it has exited (the waiter's report can lag the
    /// exit), with the status the read gave, or the read of it failed and the waiter has reported the exit, with no
    /// status. A failed read that the report does not settle says nothing, and is logged the first time it fails
    /// (`told` says it was); one that the report settles is not logged, since the exit is known.
    fn find_gone(&self, child: &dyn Spawned, id: &str, told: &mut bool) -> Option<Gone> {
        match child.try_wait() {
            Ok(status) => status.map(|status| Gone { status: Some(status) }),
            Err(e) => {
                let reported = self.bus.exit_report() == (true, None);
                if !reported && !std::mem::replace(told, true) {
                    self.log.warning(id, &exit_unreadable(&e));
                }
                reported.then_some(Gone { status: None })
            }
        }
    }
}

/// Wait for the whole tree to exit by `deadline` (`seen + timeout`, fixed when the wait begins; `None`: as long as it
/// takes), in slices that each re-check the tree: the period or what the clock says is left to the deadline, whichever
/// is shorter. After a slice that left members, the wait ends at the deadline if it has passed, and otherwise calls
/// `on_progress` and goes on, so the wait lasts the `timeout` plus the overshoot of its last slice. With no deadline
/// members left are no verdict, and the slices go on until the tree exits or the wait fails.
fn wait_for_tree(
    child: &dyn Spawned,
    deadline: Option<Instant>,
    period: Duration,
    on_progress: &mut impl FnMut(),
) -> Result<TreeDrain, cosca::error::Error> {
    loop {
        let slice = deadline.map_or(period, |deadline| {
            deadline.saturating_duration_since(Instant::now()).min(period)
        });
        match child.wait_tree_timeout(slice) {
            Ok(TreeDrain::MembersRemain) => {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Ok(TreeDrain::MembersRemain);
                }
                on_progress();
            }
            answer => return answer,
        }
    }
}

/// A root that is gone. Its exit status is the root's exit whatever the waiter reports after the read that found it.
#[derive(Clone, Copy)]
struct Gone {
    /// What the read of the process gave; `None` when the read failed and the waiter's report said it was gone.
    status: Option<ExitStatus>,
}

/// What the supervisor does about an ask's answer.
enum Ask {
    /// It was sent; the error, if any, is what a check after the send found.
    Sent(Option<cosca::error::Error>),
    /// It may have been sent, so the wait is made.
    MaySent(cosca::error::Error),
    /// Nothing was sent, and asking again cannot help.
    NothingSent(cosca::error::Error),
    /// Nothing was sent, and asking again can help.
    Again(cosca::error::Error),
}

/// What the answer to an ask with `ask` means.
fn judge(ask: AskWith, answer: Result<(), AskError>) -> Ask {
    match judge_outcome(answer) {
        Ask::NothingSent(e) if asking_again_can_help(ask, &e) => Ask::Again(e),
        judged => judged,
    }
}

/// An ask's answer, mapped by cosca's `SendOutcome`. An outcome it does not name (the enum is
/// non-exhaustive) is read as "may have been sent": ending a tree that may be shutting down is the worse mistake.
fn judge_outcome(answer: Result<(), AskError>) -> Ask {
    let Err(AskError { error, outcome }) = answer else {
        return Ask::Sent(None);
    };
    match outcome {
        SendOutcome::Sent => Ask::Sent(Some(error)),
        SendOutcome::NotSent => Ask::NothingSent(error),
        SendOutcome::NotYet => Ask::Again(error),
        _ => Ask::MaySent(error),
    }
}

/// Whether the error of an ask that was not sent is one that a later ask can be without, though cosca's outcome does
/// not say so. Of an `Unsupported` it is read from whether that has a source, which means the opposite for the two asks.
fn asking_again_can_help(ask: AskWith, e: &cosca::error::Error) -> bool {
    use cosca::error::Error::{TimedOut, Unsupported};
    match ask {
        // The ask's bound had passed before cosca started its proxy. The loop ends there if it was the `timeout`.
        AskWith::Console(_) if matches!(e, TimedOut { .. }) => true,
        // The source is the failed read of whether the daemon has finished starting. A 32-bit daemon right after its
        // start answers it, a 64-bit one in the middle of its exit can, and a 32-bit program with no console always does.
        AskWith::Console(_) => matches!(e, Unsupported { source: Some(_), .. }),
        // No window to ask. With a source, every window refused.
        AskWith::CloseWindows => matches!(e, Unsupported { source: None, .. }),
    }
}

// Waiter panic --------------------------------------------------------------------------------------------------------

/// Reports a panic in the waiter's closure as a failed wait. Without it the panic ends the thread
/// with `child_done` unset, and in the no-stop case nothing else would wake `wait_while`.
struct ReportOnPanic<'a> {
    bus: &'a StopBus,
    armed: bool,
}

impl Drop for ReportOnPanic<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.bus.report_done(Some(None));
        }
    }
}

// Teardown ============================================================================================================

/// What [`kill_for_stop`] reached.
pub(super) enum Teardown {
    /// `send_kill_tree` succeeded.
    Tree,
    /// `send_kill_tree` failed and the direct child was killed: its descendants were not reached.
    ChildOnly,
    /// The daemon had exited and `send_kill_tree` failed: its descendants may still be running.
    ExitedTreeLeft,
    /// Neither worked, so nothing has told the daemon to exit and no `child.wait()` on it can
    /// return.
    Failed,
}

/// Terminate the tree of a daemon that has already exited and is about to be reported `STOPPED`,
/// so that a restart or `start` never runs beside a tree nobody told to end. `true` is `send_kill_tree`
/// succeeding. `false` (logged) means the
/// tree may still be running and the stop must be reported as incomplete.
pub(super) fn terminate_exited_tree(child: &dyn Spawned, log: &Log, id: &str) -> bool {
    let Err(e) = child.send_kill_tree() else { return true };
    log.failure(id, &exited_tree_unkilled(&e));
    false
}

/// Kill the daemon: the whole contained tree, or failing that the direct child alone. Each failure
/// is logged as it happens; the [`Teardown`] says how far the kill reached.
pub(super) fn kill_for_stop(child: &dyn Spawned, log: &Log, id: &str) -> Teardown {
    let Err(e) = child.send_kill_tree() else {
        return Teardown::Tree;
    };
    log.failure(id, &send_kill_tree_failed(&e));
    let Err(e2) = child.kill() else {
        return Teardown::ChildOnly;
    };
    log.failure(id, &fallback_kill_failed(&e2));
    Teardown::Failed
}

// Failure reports -----------------------------------------------------------------------------------------------------

fn wait_failed(e: &cosca::error::Error) -> String {
    log_line("background wait on child: ", e, "")
}

const WAITER_PANICKED: &str = "the thread waiting on the child panicked";

fn send_kill_tree_failed(e: &cosca::error::Error) -> String {
    log_line(
        "terminating the daemon's process tree failed: ",
        e,
        "; falling back to killing the direct child only (its own descendants, if any, \
         cannot be reached without a containment mechanism)",
    )
}

/// What every report of a daemon that may still be running says SCM is told.
pub(super) const NOT_RESTARTED: &str = " — SCM is told the service stopped with Win32 exit code 0, so that it does not start a second copy beside it, and with service-specific exit code 1003 as the record of this failure";

fn fallback_kill_failed(e: &cosca::error::Error) -> String {
    log_line(
        "fallback kill: ",
        e,
        format!("; the daemon was neither killed nor reaped and may still be running{NOT_RESTARTED}"),
    )
}

fn could_not_ask(ask: AskWith, e: &cosca::error::Error) -> String {
    log_line(
        "the stop could not ask the daemon to exit: ",
        e,
        format!(
            "; nothing was sent, so what is left of the daemon is ended without being asked{}",
            remedy(ask, e)
        ),
    )
}

fn may_have_sent(ask: AskWith, e: &cosca::error::Error) -> String {
    log_line(
        format!("the stop may have sent {} to ask the daemon to exit: ", ask.name()),
        e,
        "; waiting for it as if it had been asked",
    )
}

fn sent_with_error(ask: AskWith, e: &cosca::error::Error) -> String {
    log_line(
        format!(
            "the stop sent {} to ask the daemon to exit, and then failed: ",
            ask.name()
        ),
        e,
        "; waiting for it as asked",
    )
}

fn exit_unreadable(e: &cosca::error::Error) -> String {
    log_line("could not read whether the daemon has exited: ", e, "")
}

/// What the first answer to ask again on is told as. For a window, goetia's own words: cosca's error names calls of its
/// API as the remedy.
fn not_asked_yet(ask: AskWith, e: &cosca::error::Error) -> String {
    match ask {
        AskWith::Console(_) => log_line(
            "the daemon could not be asked to exit, and may still be starting: ",
            e,
            "; asking again until it answers otherwise, the daemon exits or the timeout is over",
        ),
        AskWith::CloseWindows => "the daemon shows no window to send WM_CLOSE to: it may not have shown one yet, may have closed it and still be exiting, or may never show one; looking again until it shows one, exits or its timeout is over".to_string(),
    }
}

/// The end of [`not_asked_yet`] when the `timeout` is over.
fn never_asked(ask: AskWith, e: &cosca::error::Error) -> String {
    match ask {
        AskWith::Console(_) => log_line(
            "the daemon was never asked to exit: ",
            e,
            format!(
                "; its timeout is over, so it is ended without being asked{}",
                remedy(ask, e)
            ),
        ),
        AskWith::CloseWindows => "the daemon was never asked to exit: it showed no window before its timeout was over, so it is ended without being asked. For a console program write `send-signal: ctrl-c`; for one that never shows a window, `send-signal: kill`".to_string(),
    }
}

/// What to write in the manifest where an ask was not sent, to end the line with; empty for an error that is no
/// `Unsupported`. A console event's has other causes than a program with no console, and cosca's error does not say by
/// type which it is.
fn remedy(ask: AskWith, e: &cosca::error::Error) -> &'static str {
    match (ask, e) {
        (AskWith::Console(_), cosca::error::Error::Unsupported { .. }) => {
            ". If it is a program with no console, write `send-signal: wm-close` if it shows a window, or `send-signal: kill` if it does not"
        }
        (AskWith::CloseWindows, cosca::error::Error::Unsupported { .. }) => {
            ". If its windows always refuse, write `send-signal: kill`"
        }
        _ => "",
    }
}

/// The line before the first ask. `left` is what is left of the spec's `timeout`, which counts from when the stop was
/// seen, to the millisecond: the wait ends at the end of it.
fn asking(ask: AskWith, left: Option<Duration>) -> String {
    let ask = ask.name();
    match left {
        Some(left) => {
            let left = Duration::new(left.as_secs(), left.subsec_millis() * 1_000_000);
            format!(
                "asking the daemon to exit with {ask}; the daemon and what it started have {} to exit",
                humantime::format_duration(left)
            )
        }
        None => format!(
            "asking the daemon to exit with {ask}; the daemon and what it started are waited for with no time limit"
        ),
    }
}

const EXITED_UNASKED: &str = "the daemon exited before it could be asked";

const EXITED_WITHIN_THE_WAIT: &str = "the daemon and what it started exited within the wait";

/// What a wait that ended with members left says: its process tree had not been seen to exit, and the teardown that
/// follows is told by its own lines. The root may have exited, and a member may be finishing its exit.
fn tree_not_seen_to_exit(timeout: Duration) -> String {
    format!(
        "the daemon's process tree had not been seen to exit when its timeout of {} was over; it is being ended",
        humantime::format_duration(timeout)
    )
}

/// `TreeDrain::AllMarkersClosed` is advisory: no member is known to have exited. (A Job Object does not answer it.)
const MARKERS_CLOSED: &str = "the wait for the daemon's process tree ended when the last copy of its marker was closed, which is no proof that every process in it exited; it is being ended";

fn wait_tree_failed(e: &cosca::error::Error) -> String {
    log_line(
        "waiting for the daemon's tree to exit failed: ",
        e,
        "; the tree is ended now",
    )
}

fn tree_unkilled() -> String {
    format!(
        "the daemon's descendants were not killed: only the direct child was killed; the daemon may still be running{NOT_RESTARTED}"
    )
}

fn exited_tree_unkilled(e: &cosca::error::Error) -> String {
    log_line(
        "terminating the process tree after the daemon ended failed: ",
        e,
        format!("; its descendants may still be running{NOT_RESTARTED}"),
    )
}

#[cfg(test)]
#[path = "stop_bus_tests.rs"]
mod stop_bus_tests;
