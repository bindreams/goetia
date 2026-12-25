//! Pure orchestration tests for [`super::stop_via_notify`]/
//! [`super::start_via_notify`] against a scripted [`super::ScmActor`] — no
//! real SCM involved, so these run on every platform and need no elevation.
//! Expiry is driven by the script, never by the clock: nothing here waits. A scripted expiry is
//! reported only under a deadline that has passed ([`spent`]); the fakes assert it.

use std::collections::VecDeque;
use std::convert::Infallible;

#[cfg(windows)]
use skuld::temp_dir;

use super::*;
use crate::backend::scm::exit_status::{RecordedExit, Reported};
#[cfg(windows)]
use crate::backend::scm::manager::{Daemon, Runs};
use crate::backend::scm::test_support::{spent, unbounded};
#[cfg(windows)]
use crate::error::AccountKey;
use crate::error::Sink;
use crate::manager::budget::{Budget, Deadline};
#[cfg(windows)]
use crate::spec::Protocol;

/// What a person reads of `e`: the message and its hints.
fn told(e: &io::Error) -> String {
    let mut text = String::new();
    Pieces::new()
        .cause(e)
        .write_to(&mut Sink::new(&mut text, false))
        .expect("writing to a String cannot fail");
    text
}

fn id() -> Id {
    Id::try_from("frpc".to_string()).unwrap()
}

const IS_PAUSED: &str = "the service is paused. `sc.exe continue frpc` resumes it";
const IS_STOPPING: &str = "the service is still stopping. Run the command again once it has stopped";
const INCOMPLETE_STOP: &str = "the service stopped, but its daemon may still be running: goetia-shim could not end all of \
                               its processes (SCM recorded (0, 1003))";

/// What a wait over a service marked for deletion in `state` says.
fn marked(state: &str) -> String {
    format!("SCM refused to watch the service, which is marked for deletion; it is {state}, not the state waited for")
}

/// Records the granular SCM steps in call order and replays a scripted
/// outcome for each `wait_callback` — `None` being "the deadline expired
/// with no callback delivered". [`Self::arming`] reaches the *other* expiry,
/// the one a bounded [`ScmActor::arm`] reports when the SCM keeps answering
/// `ERROR_SERVICE_NOTIFY_CLIENT_LAGGING` past the deadline.
struct FakeScm {
    log: Vec<&'static str>,
    /// What the next `wait_callback` calls return, front to back.
    waits: VecDeque<Option<Observed>>,
    what_arm_reports: Waited,
    /// The Win32 error `start` fails with, if it does.
    start_fails: Option<i32>,
    /// What `start` answers when it does not fail.
    start_reply: StartReply,
    /// The deadline each `wait_callback` was handed, in call order.
    deadlines: Vec<Deadline>,
    /// The deadline each `arm` was handed, in call order.
    arm_deadlines: Vec<Deadline>,
    /// What SCM recorded for a `Stopped` the script delivers.
    recorded: RecordedExit,
    /// The `dwWaitHint` of a `Stopped` the script delivers.
    wait_hint: u32,
    /// Whether each notification the script delivers accepts `SERVICE_ACCEPT_STOP`, front to back;
    /// `true` once it runs out.
    accepts: VecDeque<bool>,
    /// What the notification `wait_callback` returned last accepted.
    last_accepts: bool,
    /// What each `control_stop` answers, front to back; `Ok` once it runs out.
    stop_replies: VecDeque<StopReply>,
    /// What `query_status` answers, front to back, the last answer repeating; empty fails the test, so
    /// a refused STOP's status is always scripted.
    queried: VecDeque<QueriedStatus>,
    /// The Win32 error every `query_status` fails with.
    query_fails: Option<i32>,
    /// The notification no `control_stop` has answered yet. `None` after a `control_stop` and after
    /// an expiry.
    unanswered: Option<(Observed, bool)>,
    /// Each `control_stop` that did not follow a `Running` or `Paused` notification accepting STOP.
    /// Only the settle tests read it; the stop and start waits send theirs without a notification.
    bad_stops: Vec<String>,
    /// Whether an `arm` that registered has been neither delivered nor expired. An `arm` over it
    /// cancels it by reopening the handles, so the next one is the first on a fresh handle.
    armed: bool,
    /// The service's state as SCM would hold it: `None` until the first notification is delivered,
    /// then the state that notification reported, moved by [`Self::drifting_after`].
    state: Option<QueriedState>,
    /// The states the latest `arm` registered for.
    mask: &'static [QueriedState],
    /// Whether no `arm` has been made on the current handle: the actor is fresh, or the last `arm`
    /// cancelled an unconsumed registration by reopening the handles.
    fresh_handle: bool,
    /// Whether the latest `arm` was the first on its handle.
    fresh_arm: bool,
    /// How many notifications have been delivered.
    deliveries: usize,
    /// States the service moves to after the n-th notification, before the next `arm`.
    drifts: Vec<(usize, QueriedState)>,
    /// Whether [`Self::starting_in`] made this a model of SCM that queues a fresh arm's delivery.
    modelled: bool,
    /// Whether [`Self::marked_after_a_registration`] made SCM silent about the state current at an arm.
    silent_at_arm: bool,
    /// The notification a fresh `arm` queued for the state current at the time: delivered by the next
    /// `wait_callback` whatever the service has done since, as SCM's APC is.
    at_once: Option<Observed>,
    /// States the service moves to as an action starts: `(step, state)`, applied once.
    shifts: Vec<(&'static str, QueriedState)>,
    /// The states in which SCM refuses an `arm` with 1072 (`ERROR_SERVICE_MARKED_FOR_DELETE`).
    refusing: &'static [QueriedState],
    /// The n-th `arm` (1-based) meets a service that is gone: opening its fresh handle failed with 1060.
    gone_at_arm: Option<usize>,
    /// Whether a refused STOP leaves the service no longer accepting STOP, in the status read after it.
    withdraws_stop_once_refused: bool,
    /// Whether the service does not accept STOP now: [`Self::accepting_no_stop`], or a STOP has been refused on
    /// one that [`Self::withdrawing_stop_once_refused`].
    stop_withdrawn: bool,
}

/// What a scripted `control_stop` answers.
#[derive(Debug, Clone, Copy)]
enum StopReply {
    Ok,
    /// `ERROR_SERVICE_NOT_ACTIVE`, which the real actor answers with `Ok(())`: the service was
    /// already `STOPPED` when the STOP arrived, so nothing is modelled as stopping.
    NotActive,
    Os(i32),
}

impl FakeScm {
    fn new(waits: impl IntoIterator<Item = Option<Observed>>) -> Self {
        Self {
            log: vec![],
            waits: waits.into_iter().collect(),
            what_arm_reports: Waited::Confirmed,
            start_fails: None,
            start_reply: StartReply::Accepted,
            deadlines: vec![],
            arm_deadlines: vec![],
            recorded: shim_failed(),
            wait_hint: 0,
            accepts: VecDeque::new(),
            last_accepts: true,
            stop_replies: VecDeque::new(),
            queried: VecDeque::new(),
            query_fails: None,
            unanswered: None,
            bad_stops: vec![],
            armed: false,
            state: None,
            mask: &[],
            fresh_handle: true,
            fresh_arm: false,
            deliveries: 0,
            drifts: vec![],
            modelled: false,
            silent_at_arm: false,
            at_once: None,
            shifts: vec![],
            refusing: &[],
            gone_at_arm: None,
            withdraws_stop_once_refused: false,
            stop_withdrawn: false,
        }
    }

    /// The service is in `state` before any action, and a fresh `arm` queues a notification of the
    /// state current in its mask (P20, P27 c, f), which the next `wait_callback` delivers whatever the
    /// service has done since: a delivery made at the arm is not a report on what follows.
    fn starting_in(mut self, state: QueriedState) -> Self {
        self.state = Some(state);
        self.modelled = true;
        self
    }

    /// The service was marked for deletion after a registration was made on it: SCM accepts every later
    /// `arm` and delivers nothing for the state current at it, a fresh handle's first one included
    /// (measured). Changes after the arm are delivered.
    fn marked_after_a_registration(mut self) -> Self {
        self.silent_at_arm = true;
        self
    }

    /// The service is in `state` as `step` runs: `control_stop`, `start`, `arm` (after its registration,
    /// before its read) or `wait`. A recovery restart that lands between goetia's arm and its request.
    fn shifting_at(mut self, step: &'static str, state: QueriedState) -> Self {
        self.shifts.push((step, state));
        self
    }

    /// SCM refuses an `arm` with 1072 while the service is in one of `states`: it is marked for
    /// deletion. Round 8 measured it for a re-arm excluding `STOPPED` in `STOPPED`; arms in `RUNNING` and
    /// the pending states returned 0 (P13, P22b, P22d), so a test of another state is a model, not a
    /// measurement.
    fn refusing_arms_in(mut self, states: &'static [QueriedState]) -> Self {
        self.refusing = states;
        self
    }

    /// The `n`-th `arm` (1-based) finds the service deleted: the cancel of the registration before it
    /// could not open a fresh handle (1060).
    fn gone_at_arm(mut self, n: usize) -> Self {
        self.gone_at_arm = Some(n);
        self
    }

    fn shift(&mut self, step: &'static str) {
        if let Some(at) = self.shifts.iter().position(|(s, _)| *s == step) {
            self.state = Some(self.shifts.remove(at).1);
        }
    }

    /// After the `n`-th notification the service moves on to `state`, before the next `arm`: a
    /// restart that runs its course while goetia's thread is between a callback and its re-arm.
    fn drifting_after(mut self, n: usize, state: QueriedState) -> Self {
        self.drifts.push((n, state));
        self
    }

    /// Whether SCM can deliver the notification `observed` under the latest `arm`'s mask: the state it
    /// reports is in the mask. `Pending` is `STOP_PENDING`, the one pending state a mask names. A failed
    /// delivery is not gated by the mask.
    fn mask_admits(&self, observed: Observed) -> bool {
        match self.state_of(observed) {
            Some(state) => self.mask.contains(&state),
            None => true,
        }
    }

    /// The state `observed` reports; `None` for a failed delivery, which reports none.
    fn state_of(&self, observed: Observed) -> Option<QueriedState> {
        match observed {
            Observed::Running => Some(QueriedState::Running),
            Observed::Paused => Some(QueriedState::Paused),
            Observed::Stopped => Some(QueriedState::Stopped),
            Observed::Pending => Some(QueriedState::StopPending),
            Observed::Failed(_) => None,
        }
    }

    /// SCM's rule, as far as it is measured: the first registration on a handle fires at once on a
    /// current state in its mask (P20, P27 c, f). A re-arm with the same context and buffer on the same
    /// handle does not fire on a state already current at the arm, whether or not it changed since the
    /// last delivery: P20 and P27 a measured the unchanged case, and the changed one is not measured,
    /// so it is modelled as silent. Later a registration fires only on a transition into the mask,
    /// which is the next scripted notification (P27 d, e). A wait with neither never returns; here it
    /// panics instead of hanging.
    /// Not applied before the first notification, when the state is not scripted.
    fn assert_something_can_fire(&self) {
        let Some(state) = self.state else { return };
        let fires_now = self.fresh_arm && !self.silent_at_arm && self.mask.contains(&state);
        let fires_later = match self.waits.front() {
            Some(Some(observed)) => self.mask_admits(*observed),
            Some(None) => true,
            None => false,
        };
        if fires_now || fires_later {
            return;
        }
        let mask = self.mask;
        if mask.contains(&state) {
            panic!(
                "lost wake-up: state {state:?} in mask {mask:?} was current at an arm that does not fire for it, and nothing is scripted to change it"
            );
        }
        panic!("lost wake-up: state {state:?} outside mask {mask:?}");
    }

    /// Notification `n` accepts `SERVICE_ACCEPT_STOP` iff `accepts[n]`.
    fn accepting(mut self, accepts: impl IntoIterator<Item = bool>) -> Self {
        self.accepts = accepts.into_iter().collect();
        self
    }

    /// A refused STOP leaves the service in its state but no longer accepting STOP: the status read after
    /// it shows `RUNNING` or `PAUSED` without `SERVICE_ACCEPT_STOP`.
    fn withdrawing_stop_once_refused(mut self) -> Self {
        self.withdraws_stop_once_refused = true;
        self
    }

    /// The service's status shows `RUNNING` or `PAUSED` without `SERVICE_ACCEPT_STOP` from the start.
    fn accepting_no_stop(mut self) -> Self {
        self.stop_withdrawn = true;
        self
    }

    /// The `control_stop` calls answer `replies` in order.
    fn stop_replies(mut self, replies: impl IntoIterator<Item = StopReply>) -> Self {
        self.stop_replies = replies.into_iter().collect();
        self
    }

    /// A `query_status` answers that the service is in `state`, accepting STOP iff `accepts_stop`.
    fn queried(mut self, state: QueriedState, accepts_stop: bool) -> Self {
        self.queried = [scripted(state, accepts_stop)].into();
        self
    }

    /// The next `query_status` after the scripted ones answers that the service is in `state`,
    /// accepting STOP iff `accepts_stop`: the service moved on between two reads.
    fn then_queried(mut self, state: QueriedState, accepts_stop: bool) -> Self {
        self.queried.push_back(scripted(state, accepts_stop));
        self
    }

    /// Every `query_status` fails with the Win32 error `code`.
    fn failing_query_status(mut self, code: i32) -> Self {
        self.query_fails = Some(code);
        self
    }

    fn stop_count(&self) -> usize {
        self.log.iter().filter(|step| **step == "control_stop").count()
    }

    /// A delivered `Stopped` carries the record `reported` leaves in SCM.
    fn stopped_after(mut self, reported: Reported) -> Self {
        let (win32, specific) = reported.scm_codes();
        self.recorded = RecordedExit { win32, specific };
        self
    }

    /// A delivered `Stopped` is SCM's own: it records `(0, 0)` and leaves `wait_hint` behind.
    fn stopped_by_scm_with_wait_hint(mut self, wait_hint: u32) -> Self {
        self.recorded = RecordedExit { win32: 0, specific: 0 };
        self.wait_hint = wait_hint;
        self
    }

    /// Every `arm` reports `reports` rather than `Waited::Confirmed`. `Waited::Expired` needs a deadline
    /// that has passed ([`spent`]): `arm` asserts it.
    fn arming(mut self, reports: Waited) -> Self {
        self.what_arm_reports = reports;
        self
    }

    /// `start` fails with the Win32 error `code`.
    fn rejecting_start(mut self, code: i32) -> Self {
        self.start_fails = Some(code);
        self
    }

    /// `start` answers `ERROR_SERVICE_ALREADY_RUNNING`, with `queried` as the
    /// follow-up query's state.
    fn already_running(mut self, queried: QueriedState) -> Self {
        self.start_reply = StartReply::AlreadyRunning(queried);
        self
    }

    fn arm_count(&self) -> usize {
        self.log.iter().filter(|step| step.starts_with("arm_")).count()
    }

    /// The status [`ScmActor::arm`] returns: the service's, or the scripted answer of a service not
    /// yet modelled.
    fn status_at_arm(&self) -> QueriedStatus {
        match (self.state, self.queried.front()) {
            (None, Some(scripted)) => *scripted,
            _ => self.model_status(),
        }
    }

    /// The status SCM would report now, from the model: the state, with `SERVICE_ACCEPT_STOP` in
    /// `RUNNING` and `PAUSED`, and the record and wait hint a delivered `Stopped` carries.
    fn model_status(&self) -> QueriedStatus {
        let state = self
            .state
            .expect("FakeScm: the state the service is in was not stated; see `starting_in`");
        QueriedStatus {
            state,
            accepts_stop: matches!(state, QueriedState::Running | QueriedState::Paused) && !self.stop_withdrawn,
            exit: self.recorded,
            wait_hint: self.wait_hint,
        }
    }
}

/// The notification of `state`; a pending state is [`Observed::Pending`].
fn observed_in(state: QueriedState) -> Observed {
    match state {
        QueriedState::Running => Observed::Running,
        QueriedState::Paused => Observed::Paused,
        QueriedState::Stopped => Observed::Stopped,
        _ => Observed::Pending,
    }
}

/// A status a script gives to `query_status`, with no exit record.
fn scripted(state: QueriedState, accepts_stop: bool) -> QueriedStatus {
    QueriedStatus {
        state,
        accepts_stop,
        exit: RecordedExit { win32: 0, specific: 0 },
        wait_hint: 0,
    }
}

impl ScmActor for FakeScm {
    fn arm(&mut self, want: WantState, deadline: Deadline) -> std::io::Result<Armed> {
        self.arm_deadlines.push(deadline);
        self.log.push(match want {
            WantState::Stopped => "arm_stopped",
            WantState::RunningPausedOrStopped => "arm_settle",
            WantState::StoppedOnly => "arm_stopped_only",
        });
        if Some(self.arm_count()) == self.gone_at_arm {
            self.armed = false;
            return Ok(Armed::Gone);
        }
        // An unconsumed registration is cancelled by reopening the handles, as `SystemScmActor` does.
        if std::mem::take(&mut self.armed) {
            self.fresh_handle = true;
        }
        if let Some(at) = self.drifts.iter().position(|(n, _)| *n == self.deliveries) {
            self.state = Some(self.drifts.remove(at).1);
        }
        self.mask = want.states();
        self.fresh_arm = std::mem::take(&mut self.fresh_handle);
        self.at_once = None;
        if self.what_arm_reports == Waited::Expired {
            assert!(
                deadline.expired(),
                "FakeScm: arm reported an expiry before its deadline passed"
            );
            return Ok(Armed::Expired);
        }
        // The status is read after the registration, so the service can move in between.
        let registered = self.state;
        self.shift("arm");
        let status = self.status_at_arm();
        if self.state.is_some() && self.refusing.contains(&status.state) {
            return Ok(Armed::Unwatchable(status));
        }
        self.armed = true;
        if let (true, true, Some(state)) = (self.modelled && !self.silent_at_arm, self.fresh_arm, registered)
            && self.mask.contains(&state)
        {
            self.at_once = Some(observed_in(state));
        }
        // The settle arm is the one whose read is acted on: the STOP that follows answers it.
        if want == WantState::RunningPausedOrStopped {
            self.unanswered = match status.state {
                QueriedState::Running => Some((Observed::Running, status.accepts_stop)),
                QueriedState::Paused => Some((Observed::Paused, status.accepts_stop)),
                _ => None,
            };
        }
        Ok(Armed::Registered(status))
    }
    fn control_stop(&mut self) -> std::io::Result<()> {
        self.log.push("control_stop");
        self.shift("control_stop");
        match self.unanswered.take() {
            Some((Observed::Running | Observed::Paused, true)) => {}
            other => self.bad_stops.push(format!("after {other:?}")),
        }
        match self.stop_replies.pop_front().unwrap_or(StopReply::Ok) {
            StopReply::Ok => {
                // The STOP is taken: a service not yet modelled is stopping.
                self.state.get_or_insert(QueriedState::StopPending);
                Ok(())
            }
            StopReply::NotActive => {
                self.state = Some(QueriedState::Stopped);
                Ok(())
            }
            StopReply::Os(code) => {
                self.stop_withdrawn |= self.withdraws_stop_once_refused;
                Err(std::io::Error::from_raw_os_error(code))
            }
        }
    }
    fn start(&mut self) -> std::io::Result<StartReply> {
        self.log.push("start");
        self.shift("start");
        if let Some(code) = self.start_fails {
            return Err(std::io::Error::from_raw_os_error(code));
        }
        // A start SCM accepts leaves a stopped service starting; one it answers 1056 leaves the state
        // the answer carries.
        match self.start_reply {
            StartReply::Accepted if matches!(self.state, None | Some(QueriedState::Stopped)) => {
                self.state = Some(QueriedState::StartPending);
            }
            StartReply::AlreadyRunning(queried) => {
                self.state.get_or_insert(queried);
            }
            StartReply::Accepted => {}
        }
        Ok(self.start_reply)
    }
    fn wait_callback(&mut self, deadline: Deadline) -> std::io::Result<Option<Observed>> {
        self.log.push("wait");
        self.shift("wait");
        // Delivered, or expired: an expiry closes and drains the actor's handles.
        self.armed = false;
        self.deadlines.push(deadline);
        let observed = match self.at_once.take() {
            // Queued at the arm, so it reports the state then, not the one the service is in now.
            Some(queued) => {
                self.deliveries += 1;
                Some(queued)
            }
            None => {
                self.assert_something_can_fire();
                let observed = self.waits.pop_front().expect("script ran dry");
                assert!(
                    observed.is_some() || deadline.expired(),
                    "FakeScm: wait reported an expiry before its deadline passed"
                );
                if let Some(observed) = observed {
                    assert!(
                        self.mask_admits(observed),
                        "FakeScm: {observed:?} scripted under the mask {:?}, which SCM does not fire it on",
                        self.mask
                    );
                    // A failed delivery reports no state: the service is where it was.
                    if let Some(state) = self.state_of(observed) {
                        self.state = Some(state);
                    }
                    self.deliveries += 1;
                }
                observed
            }
        };
        self.log.push(match observed {
            Some(Observed::Stopped) => "got_stopped",
            Some(Observed::Running) => "got_running",
            Some(Observed::Paused) => "got_paused",
            Some(Observed::Pending) => "got_pending",
            Some(Observed::Failed(_)) => "got_failed",
            None => "got_nothing",
        });
        self.last_accepts = self.accepts.pop_front().unwrap_or(true);
        self.unanswered = observed.map(|o| (o, self.last_accepts));
        Ok(observed)
    }
    fn query_status(&mut self) -> std::io::Result<QueriedStatus> {
        self.log.push("query_status");
        if let Some(code) = self.query_fails {
            return Err(std::io::Error::from_raw_os_error(code));
        }
        // The service's state once a notification has told it, else the scripted answer.
        if self.state.is_some() {
            return Ok(self.model_status());
        }
        let answer = if self.queried.len() > 1 {
            self.queried.pop_front()
        } else {
            self.queried.front().copied()
        };
        Ok(answer.expect("query_status was not scripted"))
    }
    fn delivered_exit(&self) -> RecordedExit {
        self.recorded
    }
    fn delivered_wait_hint(&self) -> u32 {
        self.wait_hint
    }
    fn delivered_controls_accepted(&self) -> u32 {
        // `SERVICE_ACCEPT_STOP` is the only control the fake models.
        if self.last_accepts { SERVICE_ACCEPT_STOP } else { 0 }
    }
}

/// The record of a service whose shim failed before launching the daemon.
fn shim_failed() -> RecordedExit {
    let (win32, specific) = Reported::shim_failure(None).scm_codes();
    RecordedExit { win32, specific }
}

#[skuld::test]
fn stop_via_notify_sends_the_stop_then_arms_stopped_and_gates_on_stopped() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), unbounded(), false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(fake.log, vec!["control_stop", "arm_stopped", "wait", "got_stopped"]);
}

#[skuld::test]
fn stop_re_arms_after_a_non_terminal_callback() {
    // A pending (intermediate) callback fires while waiting for STOPPED, then
    // STOPPED; the non-terminal callback must trigger a re-arm.
    let mut fake = FakeScm::new([Some(Observed::Pending), Some(Observed::Stopped)]);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), unbounded(), false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(
        fake.log,
        vec![
            "control_stop",
            "arm_stopped",
            "wait",
            "got_pending",
            "arm_stopped_only", // re-arm: only STOPPED is left to wait for; its status is read
            "wait",
            "got_stopped",
        ]
    );
}

/// A service in `STOP_PENDING` (a shim tearing the daemon down) refuses a second `STOP` with 1061
/// without reaching the handler (P18c). That stop is under way, so `stop` waits for it to end.
#[skuld::test]
fn stop_waits_out_a_stop_already_under_way() {
    let mut fake = FakeScm::new([Some(Observed::Pending), Some(Observed::Stopped)])
        .stop_replies([StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL)])
        .queried(QueriedState::StopPending, false);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), unbounded(), false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(
        fake.log,
        vec![
            "control_stop",
            "query_status",
            "arm_stopped",
            "wait",
            "got_pending",
            "arm_stopped_only",
            "wait",
            "got_stopped",
        ]
    );
}

/// The wait stays bounded by the caller's deadline: a stop under way that outlasts it expires.
#[skuld::test]
fn stop_over_a_stop_under_way_still_expires_on_the_deadline() {
    let mut fake = FakeScm::new([None])
        .stop_replies([StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL)])
        .queried(QueriedState::StopPending, false);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), spent(), false).unwrap(),
        Waited::Expired
    );
}

/// An `end` that nothing may call: the process is not held, or SCM has not confirmed `STOPPED`.
fn no_end(_: u32, _: Deadline) -> Result<EndProcessOutcome<u32>, ProcessWaitFailure> {
    panic!("a process is ended once SCM has confirmed the stop, and only a held one")
}

/// [`no_end`] in the shape an uninstall's `end` has, which takes no deadline.
#[cfg(windows)]
fn no_end_of(process: u32) -> Result<EndProcessOutcome<u32>, ProcessWaitFailure> {
    no_end(process, unbounded())
}

/// [`end_process`] over `terminate` and `exit`, in the shape [`stop_and_await_exit`] takes: the one
/// function both `stop` and `uninstall` end the process they held with.
fn ending(
    terminate: impl FnOnce(&u32) -> io::Result<()>,
    exit: impl FnOnce(&u32, Deadline, Option<&io::Error>) -> io::Result<Waited>,
) -> impl FnOnce(u32, Deadline) -> Result<EndProcessOutcome<u32>, ProcessWaitFailure> {
    move |process, deadline| {
        end_process(process, deadline, terminate, |process, by, terminate_failed| {
            let waited = exit(process, by, terminate_failed);
            assert!(
                !matches!(waited, Ok(Waited::Expired)) || by.expired(),
                "ending: the wait for the process reported an expiry before its deadline passed"
            );
            waited
        })
    }
}

/// SCM records `STOPPED` before the service's process exits, so a stop that held the process ends it
/// and then waits for its exit once SCM has confirmed, under the deadline the stop had.
#[skuld::test]
fn stop_and_await_exit_terminates_then_waits_for_the_held_process_after_stopped() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]);
    let deadline = Budget::Bounded(std::time::Duration::from_secs(3600)).start();
    let calls = std::cell::RefCell::new(vec![]);

    let outcome = stop_and_await_exit(
        &mut fake,
        &id(),
        deadline,
        &mut HoldOutcome::Held(7u32),
        false,
        ending(
            |process| {
                calls.borrow_mut().push(("terminate", *process, None));
                Ok(())
            },
            |process, by, _| {
                calls.borrow_mut().push(("wait", *process, Some(by)));
                Ok(Waited::Confirmed)
            },
        ),
    );

    assert!(matches!(outcome.unwrap(), StopAndAwaitExitOutcome::Stopped));
    assert_eq!(fake.log, vec!["control_stop", "arm_stopped", "wait", "got_stopped"]);
    assert_eq!(
        *calls.borrow(),
        vec![("terminate", 7, None), ("wait", 7, Some(deadline))]
    );
}

/// A process that outlasts the deadline is told apart from a service that does: the service is
/// stopped, and the process is the one that did not exit.
#[skuld::test]
fn stop_and_await_exit_names_the_process_that_outlasts_the_deadline() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]);

    let outcome = stop_and_await_exit(
        &mut fake,
        &id(),
        spent(),
        &mut HoldOutcome::Held(7u32),
        false,
        ending(|_| Ok(()), |_, _, _| Ok(Waited::Expired)),
    );

    assert!(matches!(
        outcome.unwrap(),
        StopAndAwaitExitOutcome::ProcessExpired {
            process: 7,
            terminate_failed: None
        }
    ));
}

#[skuld::test]
fn stop_and_await_exit_does_not_end_the_process_when_stopped_was_not_confirmed() {
    let mut fake = FakeScm::new([None]);

    let outcome = stop_and_await_exit(&mut fake, &id(), spent(), &mut HoldOutcome::Held(7u32), false, no_end);

    assert!(matches!(outcome.unwrap(), StopAndAwaitExitOutcome::ServiceExpired));
}

#[skuld::test]
fn stop_and_await_exit_without_a_held_process_is_the_stop() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]);

    let outcome = stop_and_await_exit(
        &mut fake,
        &id(),
        unbounded(),
        &mut HoldOutcome::<u32>::NoProcess,
        false,
        no_end,
    );

    assert!(matches!(outcome.unwrap(), StopAndAwaitExitOutcome::Stopped));
}

/// A process that could not be opened is not held, and the hold keeps why for the caller, which
/// knows where to report it; a process that was held is taken out of it.
#[skuld::test]
fn stop_and_await_exit_is_the_stop_alone_for_a_refused_process_and_leaves_its_reason() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]);
    let mut held = HoldOutcome::<u32>::Refused(io::Error::other("access denied"));

    let outcome = stop_and_await_exit(&mut fake, &id(), unbounded(), &mut held, false, no_end);

    assert!(matches!(outcome.unwrap(), StopAndAwaitExitOutcome::Stopped));
    let HoldOutcome::Refused(reason) = held else {
        panic!("the reason is kept: {held:?}");
    };
    assert_eq!(reason.to_string(), "access denied");

    let mut fake = FakeScm::new([Some(Observed::Stopped)]);
    let mut held = HoldOutcome::Held(7u32);
    let outcome = stop_and_await_exit(
        &mut fake,
        &id(),
        unbounded(),
        &mut held,
        false,
        ending(|_| Ok(()), |_, _, _| Ok(Waited::Confirmed)),
    );
    assert!(matches!(outcome.unwrap(), StopAndAwaitExitOutcome::Stopped));
    assert!(matches!(held, HoldOutcome::NoProcess), "{held:?}");
}

#[skuld::test]
fn stop_and_await_exit_reports_a_failed_wait_for_the_process() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]);

    let outcome = stop_and_await_exit(
        &mut fake,
        &id(),
        unbounded(),
        &mut HoldOutcome::Held(7u32),
        false,
        ending(|_| Ok(()), |_, _, _| Err(io::Error::other("wait failed"))),
    );

    let StopAndAwaitExitOutcome::ProcessWaitFailed(failure) = outcome.unwrap() else {
        panic!("the wait for the process failed");
    };
    assert_eq!(failure.wait_failed.to_string(), "wait failed");
    assert!(failure.terminate_failed.is_none());
}

/// A terminate that fails when it is called, as the OS can fail one for a handle it no longer
/// honours (`ERROR_INVALID_HANDLE`), which is not the 'already exiting' that `request_termination`
/// turns an access denial into.
fn terminate_fails(_: &u32) -> io::Result<()> {
    Err(io::Error::other("The handle is invalid. (os error 6)"))
}

// end_process ---------------------------------------------------------------------------------------------------------

/// SCM has confirmed `STOPPED`, so a terminate that fails is not a failure of the end: the shim exits
/// on its own just after it reports `STOPPED`, and the wait for the process decides.
#[skuld::test]
fn end_process_is_done_when_the_process_exits_after_a_failed_terminate() {
    let outcome = end_process(7u32, unbounded(), terminate_fails, |_, _, _| Ok(Waited::Confirmed));

    assert!(matches!(outcome.unwrap(), EndProcessOutcome::Exited));
}

/// The failed terminate is not lost: the wait is told of it, for its notice, and the process that
/// outlasts the deadline carries it, as the error it was.
#[skuld::test]
fn end_process_keeps_a_failed_terminate_for_the_wait_and_for_the_expiry() {
    let told = std::cell::RefCell::new(None);

    let outcome = ending(terminate_fails, |_, _, terminate_failed| {
        *told.borrow_mut() = terminate_failed.map(ToString::to_string);
        Ok(Waited::Expired)
    })(7u32, spent());

    let EndProcessOutcome::Lingers {
        process,
        terminate_failed,
    } = outcome.unwrap()
    else {
        panic!("the process outlasted the deadline");
    };
    assert_eq!(process, 7);
    assert_eq!(
        terminate_failed.expect("the failed terminate is kept").to_string(),
        "The handle is invalid. (os error 6)"
    );
    assert_eq!(
        told.into_inner().as_deref(),
        Some("The handle is invalid. (os error 6)")
    );
}

/// The wait goes on after a terminate that failed, and its failure is the error as the wait gave it,
/// its OS code and kind intact; the failed terminate is carried beside it, as the error it was: with
/// the process neither ended nor seen to exit, both are why.
#[skuld::test]
fn end_process_keeps_a_failed_wait_and_a_failed_terminate_each_as_it_was() {
    let outcome = end_process(7u32, unbounded(), terminate_fails, |_, _, _| {
        Err(io::Error::from_raw_os_error(6))
    });

    let failure = outcome.unwrap_err();
    assert_eq!(failure.wait_failed.raw_os_error(), Some(6));
    assert_eq!(failure.wait_failed.kind(), io::Error::from_raw_os_error(6).kind());
    assert_eq!(
        failure
            .terminate_failed
            .expect("the failed terminate is kept")
            .to_string(),
        "The handle is invalid. (os error 6)"
    );
}

/// The kind of a wait that failed survives, whatever it is.
#[skuld::test]
fn end_process_keeps_the_kind_of_a_failed_wait() {
    let outcome = end_process(7u32, unbounded(), terminate_fails, |_, _, _| {
        Err(io::Error::new(io::ErrorKind::TimedOut, "wait failed"))
    });

    assert_eq!(outcome.unwrap_err().wait_failed.kind(), io::ErrorKind::TimedOut);
}

/// A wait that fails after a terminate that succeeded is told as it is, with no terminate failure.
#[skuld::test]
fn end_process_reports_a_failed_wait_alone_after_a_terminate_that_succeeded() {
    let outcome = end_process(
        7u32,
        unbounded(),
        |_| Ok(()),
        |_, _, _| Err(io::Error::from_raw_os_error(6)),
    );

    let failure = outcome.unwrap_err();
    assert_eq!(failure.wait_failed.raw_os_error(), Some(6));
    assert!(failure.terminate_failed.is_none());
}

/// `stop` over a confirmed `STOPPED` fails the same way, with both.
#[skuld::test]
fn stop_and_await_exit_reports_a_failed_wait_after_a_failed_terminate_with_both() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]);

    let outcome = stop_and_await_exit(
        &mut fake,
        &id(),
        unbounded(),
        &mut HoldOutcome::Held(7u32),
        false,
        ending(terminate_fails, |_, _, _| Err(io::Error::from_raw_os_error(6))),
    );

    let StopAndAwaitExitOutcome::ProcessWaitFailed(failure) = outcome.unwrap() else {
        panic!("the wait for the process failed");
    };
    assert_eq!(failure.wait_failed.raw_os_error(), Some(6));
    assert!(failure.terminate_failed.is_some());
}

/// The terminate precedes the wait, and the wait is told of nothing when the terminate succeeded.
#[skuld::test]
fn end_process_terminates_then_waits_under_the_deadline() {
    let deadline = Budget::Bounded(std::time::Duration::from_secs(3600)).start();
    let calls = std::cell::RefCell::new(vec![]);

    let outcome = end_process(
        7u32,
        deadline,
        |process| {
            calls.borrow_mut().push(("terminate", *process, None, false));
            Ok(())
        },
        |process, by, terminate_failed| {
            calls
                .borrow_mut()
                .push(("wait", *process, Some(by), terminate_failed.is_some()));
            Ok(Waited::Confirmed)
        },
    );

    assert!(matches!(outcome.unwrap(), EndProcessOutcome::Exited));
    assert_eq!(
        *calls.borrow(),
        vec![("terminate", 7, None, false), ("wait", 7, Some(deadline), false)]
    );
}

/// `stop` ends its held process through [`end_process`] too: a failed terminate there is the same
/// success when the process exits, and the same expiry when it does not.
#[skuld::test]
fn stop_and_await_exit_ends_the_process_as_end_process_does_after_a_failed_terminate() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]);
    let outcome = stop_and_await_exit(
        &mut fake,
        &id(),
        unbounded(),
        &mut HoldOutcome::Held(7u32),
        false,
        ending(terminate_fails, |_, _, _| Ok(Waited::Confirmed)),
    );
    assert!(matches!(outcome.unwrap(), StopAndAwaitExitOutcome::Stopped));

    let mut fake = FakeScm::new([Some(Observed::Stopped)]);
    let outcome = stop_and_await_exit(
        &mut fake,
        &id(),
        spent(),
        &mut HoldOutcome::Held(7u32),
        false,
        ending(terminate_fails, |_, _, _| Ok(Waited::Expired)),
    );
    let StopAndAwaitExitOutcome::ProcessExpired {
        process,
        terminate_failed,
    } = outcome.unwrap()
    else {
        panic!("the process outlasted the deadline");
    };
    assert_eq!(process, 7);
    assert_eq!(
        terminate_failed.expect("the failed terminate is kept").to_string(),
        "The handle is invalid. (os error 6)"
    );
}

/// A hold that expired is sent the STOP all the same, and the stop is not confirmed, even when SCM
/// answers `STOPPED` at once: the process the STOP reached may be one SCM restarted since the pid it
/// still reported, which nothing holds. Nothing waits, and no process is waited for.
#[skuld::test]
fn stop_and_await_exit_after_an_expired_hold_sends_the_stop_and_is_unconfirmed() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]);

    let outcome = stop_and_await_exit(
        &mut fake,
        &id(),
        spent(),
        &mut HoldOutcome::<u32>::Expired { pid: 9 },
        false,
        no_end,
    );

    assert!(matches!(
        outcome.unwrap(),
        StopAndAwaitExitOutcome::Unconfirmed { pid: 9 }
    ));
    assert_eq!(fake.log, vec!["control_stop"]);
}

/// A STOP that finds the service stopped is not a confirmed stop either: the hold expired because
/// the held process died, SCM may have a recovery restart pending, and a restarted process may have
/// reported `STOPPED` and still be exiting. Which error SCM picks for it (`ERROR_SERVICE_NOT_ACTIVE`,
/// or a refusal, 1061 or 1052, over a `STOPPED` read) does not change the outcome.
#[skuld::test]
fn stop_and_await_exit_after_an_expired_hold_is_unconfirmed_whichever_way_the_stop_finds_the_service_stopped() {
    for (name, mut fake, log) in [
        (
            "ERROR_SERVICE_NOT_ACTIVE",
            FakeScm::new([]).stop_replies([StopReply::NotActive]),
            vec!["control_stop"],
        ),
        (
            "1061 over STOPPED",
            FakeScm::new([])
                .stop_replies([StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL)])
                .queried(QueriedState::Stopped, false),
            vec!["control_stop", "query_status"],
        ),
        (
            "1052 over STOPPED",
            FakeScm::new([])
                .stop_replies([StopReply::Os(ERROR_INVALID_SERVICE_CONTROL)])
                .queried(QueriedState::Stopped, false),
            vec!["control_stop", "query_status"],
        ),
    ] {
        let outcome = stop_and_await_exit(
            &mut fake,
            &id(),
            spent(),
            &mut HoldOutcome::<u32>::Expired { pid: 9 },
            false,
            no_end,
        );

        assert!(
            matches!(outcome.unwrap(), StopAndAwaitExitOutcome::Unconfirmed { pid: 9 }),
            "{name}"
        );
        assert_eq!(fake.log, log, "{name}");
    }
}

/// A STOP that is refused is an error, as for any stop: nothing was sent, so there is no stop to
/// leave unconfirmed.
#[skuld::test]
fn stop_and_await_exit_after_an_expired_hold_reports_a_refused_stop() {
    let mut fake = FakeScm::new([])
        .stop_replies([StopReply::Os(ERROR_INVALID_SERVICE_CONTROL)])
        .queried(QueriedState::Running, true);

    let outcome = stop_and_await_exit(
        &mut fake,
        &id(),
        spent(),
        &mut HoldOutcome::<u32>::Expired { pid: 9 },
        false,
        no_end,
    );

    assert!(outcome.is_err());
}

#[skuld::test]
fn a_stop_request_over_a_stop_under_way_is_accepted() {
    let mut fake = FakeScm::new([])
        .stop_replies([StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL)])
        .queried(QueriedState::StopPending, false);
    request_stop(&mut fake, &id()).unwrap();
    assert_eq!(fake.log, vec!["control_stop", "query_status"]);
}
/// What a refused STOP is told, by the state the status read after the refusal reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// A stop is under way (or done): `stop` waits for it, `request_stop` is done.
    UnderWay,
    /// The service was starting when the STOP was sent and accepts STOP now: not delivered, say so.
    NotDelivered,
    /// `RUNNING` or `PAUSED` with no `SERVICE_ACCEPT_STOP`: nothing is stopping it.
    DoesNotAccept(&'static str),
    /// `START_PENDING`: the STOP was dropped.
    Starting,
    /// Any other state: the OS error, code intact.
    Raw,
}

/// A STOP refused with 1052 or 1061 means what the service's status says, not what the code says:
/// no probe measured which code SCM gives a `RUNNING` service that accepts no STOP, and Microsoft
/// documents 1052 for it. Every code-by-state cell is decided by the status read after the refusal.
/// An error is not followed by a wait. A 1061 over `RUNNING` accepting STOP sends the STOP once more
/// (the tests after this one); each script has a second refusal for it.
#[skuld::test]
fn a_refused_stop_is_decided_by_the_status_read_after_it() {
    use QueriedState::{ContinuePending, PausePending, Paused, Running, StartPending, StopPending, Stopped};
    use Refusal::{DoesNotAccept, NotDelivered, Raw, Starting, UnderWay};
    for (code, state, accepts_stop, expected) in [
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, StopPending, false, UnderWay),
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, Stopped, false, UnderWay),
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, Running, true, UnderWay),
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, Paused, true, UnderWay),
        (
            ERROR_SERVICE_CANNOT_ACCEPT_CTRL,
            Running,
            false,
            DoesNotAccept("running"),
        ),
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, Paused, false, DoesNotAccept("paused")),
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, StartPending, false, Starting),
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, StartPending, true, Starting),
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, ContinuePending, false, Raw),
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, PausePending, false, Raw),
        (ERROR_INVALID_SERVICE_CONTROL, StopPending, false, UnderWay),
        (ERROR_INVALID_SERVICE_CONTROL, Stopped, false, UnderWay),
        (ERROR_INVALID_SERVICE_CONTROL, Running, true, NotDelivered),
        (ERROR_INVALID_SERVICE_CONTROL, Paused, true, NotDelivered),
        (ERROR_INVALID_SERVICE_CONTROL, Running, false, DoesNotAccept("running")),
        (ERROR_INVALID_SERVICE_CONTROL, Paused, false, DoesNotAccept("paused")),
        (ERROR_INVALID_SERVICE_CONTROL, StartPending, false, Starting),
        (ERROR_INVALID_SERVICE_CONTROL, StartPending, true, Starting),
        (ERROR_INVALID_SERVICE_CONTROL, ContinuePending, false, Raw),
        (ERROR_INVALID_SERVICE_CONTROL, PausePending, false, Raw),
    ] {
        let script = || {
            FakeScm::new([Some(Observed::Stopped)])
                .stop_replies([StopReply::Os(code), StopReply::Os(code)])
                .queried(state, accepts_stop)
        };
        let cell = format!("{code} then {state:?} accepting {accepts_stop}");
        let mut waiting = script();
        let mut immediate = script();
        let results = [
            stop_via_notify(&mut waiting, &id(), unbounded(), false).map(|waited| {
                assert_eq!(waited, Waited::Confirmed, "{cell}");
            }),
            request_stop(&mut immediate, &id()),
        ];
        if expected == UnderWay {
            for result in results {
                result.unwrap_or_else(|e| panic!("{cell}: {e}"));
            }
            assert!(waiting.log.contains(&"arm_stopped"), "{cell}: {:?}", waiting.log);
            continue;
        }
        assert_eq!(waiting.log, vec!["control_stop", "query_status"], "{cell}");
        assert_eq!(immediate.log, vec!["control_stop", "query_status"], "{cell}");
        for result in results {
            assert_told(expected, &result.expect_err(&cell), code, &cell);
        }
    }
}

/// Asserts that `err` says what a refusal of kind `expected` is told. `code` is the refusal's OS code,
/// which only [`Refusal::Raw`] keeps.
fn assert_told(expected: Refusal, err: &std::io::Error, code: i32, cell: &str) {
    let text = told(err);
    match expected {
        Refusal::DoesNotAccept(state) => assert_eq!(
            text,
            format!("the service is {state} and does not accept STOP. `goetia daemon kill frpc` ends its process"),
            "{cell}"
        ),
        Refusal::NotDelivered => assert_eq!(
            text, "the STOP was not delivered: the service did not accept it yet. Run the command again",
            "{cell}"
        ),
        Refusal::Starting => assert_eq!(
            text,
            "the STOP was not delivered: SCM is starting the service. Run the command again once the service is running",
            "{cell}"
        ),
        Refusal::Raw => assert_eq!(err.raw_os_error(), Some(code), "{cell}: {text}"),
        Refusal::UnderWay => unreachable!(),
    }
}

/// SCM refuses a STOP with 1061 to a service in `START_PENDING` (Microsoft documents it), even one that
/// already accepts STOP. If the service is `RUNNING` by the status read, that STOP was never delivered
/// and nothing is stopping it, so the STOP is sent once more and this one is delivered.
#[skuld::test]
fn a_stop_refused_in_start_pending_is_sent_again_once_running() {
    let script = || {
        FakeScm::new([Some(Observed::Stopped)])
            .stop_replies([StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL), StopReply::Ok])
            .queried(QueriedState::Running, true)
    };
    let mut waiting = script();
    assert_eq!(
        stop_via_notify(&mut waiting, &id(), unbounded(), false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(
        waiting.log,
        vec![
            "control_stop",
            "query_status",
            "control_stop",
            "arm_stopped",
            "wait",
            "got_stopped"
        ]
    );
    let mut immediate = script();
    request_stop(&mut immediate, &id()).unwrap();
    assert_eq!(immediate.log, vec!["control_stop", "query_status", "control_stop"]);
}

/// After one delivered STOP, SCM refuses further STOPs with 1061 itself while the service stays
/// `RUNNING` (P16a). The second STOP is refused too, so a STOP is under way: one more is not sent, and
/// the wait goes on until the service stops.
#[skuld::test]
fn a_stop_refused_after_a_delivered_stop_waits_for_it() {
    let script = || {
        FakeScm::new([Some(Observed::Stopped)])
            .stop_replies([
                StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL),
                StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL),
            ])
            .queried(QueriedState::Running, true)
    };
    let mut waiting = script();
    assert_eq!(
        stop_via_notify(&mut waiting, &id(), unbounded(), false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(
        waiting.log,
        vec![
            "control_stop",
            "query_status",
            "control_stop",
            "query_status",
            "arm_stopped",
            "wait",
            "got_stopped"
        ]
    );
    let mut immediate = script();
    request_stop(&mut immediate, &id()).unwrap();
    assert_eq!(immediate.stop_count(), 2);
}

/// The resent STOP's refusal is decided by a fresh status read through the table of
/// [`a_refused_stop_is_decided_by_the_status_read_after_it`], with no third STOP: the first read shows
/// `RUNNING` accepting STOP, then the service moves to `state` before the second read.
#[skuld::test]
fn a_resent_stop_that_is_refused_is_decided_by_a_fresh_status_read() {
    use QueriedState::{Paused, Running, StartPending, StopPending, Stopped};
    use Refusal::{DoesNotAccept, NotDelivered, Starting, UnderWay};
    for (code, state, accepts_stop, expected) in [
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, StopPending, false, UnderWay),
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, Stopped, false, UnderWay),
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, Running, true, UnderWay),
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, Paused, true, UnderWay),
        (
            ERROR_SERVICE_CANNOT_ACCEPT_CTRL,
            Running,
            false,
            DoesNotAccept("running"),
        ),
        (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, StartPending, false, Starting),
        (ERROR_INVALID_SERVICE_CONTROL, StopPending, false, UnderWay),
        (ERROR_INVALID_SERVICE_CONTROL, Running, true, NotDelivered),
        (ERROR_INVALID_SERVICE_CONTROL, Running, false, DoesNotAccept("running")),
        (ERROR_INVALID_SERVICE_CONTROL, StartPending, false, Starting),
    ] {
        let script = || {
            FakeScm::new([Some(Observed::Stopped)])
                .stop_replies([StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL), StopReply::Os(code)])
                .queried(Running, true)
                .then_queried(state, accepts_stop)
        };
        let cell = format!("1061, then {code} and {state:?} accepting {accepts_stop}");
        let mut waiting = script();
        let mut immediate = script();
        let results = [
            stop_via_notify(&mut waiting, &id(), unbounded(), false).map(|waited| {
                assert_eq!(waited, Waited::Confirmed, "{cell}");
            }),
            request_stop(&mut immediate, &id()),
        ];
        assert_eq!(waiting.stop_count(), 2, "{cell}: no third STOP: {:?}", waiting.log);
        assert_eq!(immediate.stop_count(), 2, "{cell}: no third STOP: {:?}", immediate.log);
        for result in results {
            if expected == UnderWay {
                result.unwrap_or_else(|e| panic!("{cell}: {e}"));
            } else {
                assert_told(expected, &result.expect_err(&cell), code, &cell);
            }
        }
        assert!(waiting.log.contains(&"arm_stopped") == (expected == UnderWay), "{cell}");
    }
}

/// A resent STOP refused for any other reason is that OS error.
#[skuld::test]
fn a_resent_stop_refused_with_another_code_is_the_os_error() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)])
        .stop_replies([StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL), StopReply::Os(5)])
        .queried(QueriedState::Running, true);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), unbounded(), false)
            .unwrap_err()
            .raw_os_error(),
        Some(5)
    );
    assert_eq!(fake.stop_count(), 2);
}

/// Any other refusal is an error that keeps its OS code, without a status read.
#[skuld::test]
fn a_stop_refused_with_another_code_is_the_os_error() {
    let script = || FakeScm::new([Some(Observed::Stopped)]).stop_replies([StopReply::Os(5)]);
    let mut waiting = script();
    let mut immediate = script();
    assert_eq!(
        stop_via_notify(&mut waiting, &id(), unbounded(), false)
            .unwrap_err()
            .raw_os_error(),
        Some(5)
    );
    assert_eq!(request_stop(&mut immediate, &id()).unwrap_err().raw_os_error(), Some(5));
    assert_eq!(
        waiting.log,
        vec!["control_stop"],
        "nothing is armed for a STOP that was not sent"
    );
}

/// A failure that races the stop goes `STOPPED (1066)`, and SCM restarts the service under its
/// restart policy. If the restart reaches `RUNNING` (or is `START_PENDING`) before the re-arm, no
/// notification will ever come: the re-arm is read, and the service is reported as not stopped.
/// Without the read the model panics with a lost wake-up, where a real wait would hang.
#[skuld::test]
fn a_stop_whose_service_restarted_before_the_re_arm_says_so_instead_of_waiting() {
    for (state, said) in [
        (QueriedState::Running, "is running again"),
        (QueriedState::StartPending, "is starting again"),
    ] {
        let mut fake = FakeScm::new([Some(Observed::Pending)]).drifting_after(1, state);
        let err = told(&stop_via_notify(&mut fake, &id(), unbounded(), false).unwrap_err());
        assert_eq!(
            err,
            format!("the service {said} after it began to stop. Run `goetia daemon stop frpc` again")
        );
        assert_eq!(fake.stop_count(), 1, "{state:?}: no second STOP is sent");
        assert_eq!(
            fake.log,
            vec!["control_stop", "arm_stopped", "wait", "got_pending", "arm_stopped_only"],
            "{state:?}"
        );
    }
}

/// A caller that has seen `STOP_PENDING` already is not waiting for a stop to begin: it arms for
/// `STOPPED` alone, and a first read of anything but `STOP_PENDING` or `STOPPED` is the failure.
#[skuld::test]
fn a_wait_after_a_seen_stop_pending_fails_on_a_first_read_that_is_neither_pending_nor_stopped() {
    for (state, said) in [
        (QueriedState::Running, "is running again"),
        (QueriedState::Paused, "is paused again"),
        (QueriedState::StartPending, "is starting again"),
    ] {
        let mut fake = FakeScm::new([]).starting_in(state);
        let err = wait_after_stop(&mut fake, unbounded(), None, StopSeen::Pending, false).unwrap_err();
        assert_eq!(told(&err), format!("the service {said} after it began to stop"));
        assert_eq!(fake.log, vec!["arm_stopped_only"], "{state:?}");
    }
}

/// The confirming path: `STOP_PENDING` read at the arm, then `STOPPED` delivered.
#[skuld::test]
fn a_wait_after_a_seen_stop_pending_waits_out_stop_pending_and_confirms_stopped() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]).starting_in(QueriedState::StopPending);
    assert_eq!(
        wait_after_stop(&mut fake, unbounded(), None, StopSeen::Pending, false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(fake.log, vec!["arm_stopped_only", "wait", "got_stopped"]);
}

/// The same race when the service has stopped and stayed so: the re-arm reports `STOPPED` at once.
#[skuld::test]
fn a_stop_whose_service_stopped_before_the_re_arm_is_confirmed_by_the_read() {
    let mut fake = FakeScm::new([Some(Observed::Pending)]).drifting_after(1, QueriedState::Stopped);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), unbounded(), false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(
        fake.log,
        vec!["control_stop", "arm_stopped", "wait", "got_pending", "arm_stopped_only"]
    );
}

/// `settle_and_stop` waits with the same loop after its accepted STOP. Its error does not advise
/// `stop`: `uninstall` words its own retry.
#[skuld::test]
fn uninstalls_stop_wait_also_reads_after_its_re_arm() {
    let mut fake = FakeScm::new([Some(Observed::Running), Some(Observed::Pending)])
        .starting_in(QueriedState::StartPending)
        .stop_replies([StopReply::Ok])
        .drifting_after(2, QueriedState::Running);
    let err = settle_and_stop(&mut fake, unbounded()).unwrap_err();
    assert_eq!(told(&err), "the service is running again after it began to stop");
}

/// A recovery restart can run between an arm and the STOP: the service fails to `STOPPED` just before
/// the arm, SCM restarts it, and the STOP lands on the new run. A `STOPPED` queued at an arm made before
/// the STOP is not the STOP's answer, and taking it confirms a stop of a running service.
#[skuld::test]
fn a_stop_is_not_confirmed_by_a_stopped_the_service_left_before_the_stop() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)])
        .starting_in(QueriedState::Stopped)
        .shifting_at("control_stop", QueriedState::Running);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), unbounded(), false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(fake.state, Some(QueriedState::Stopped), "confirmed on a stale STOPPED");
    assert_eq!(fake.log, vec!["control_stop", "arm_stopped", "wait", "got_stopped"]);
}

/// The arm follows the STOP, so a service that is already `STOPPED` is seen in the status the arm
/// returns, and nothing waits.
#[skuld::test]
fn a_stop_whose_service_stopped_before_the_arm_is_confirmed_by_the_read() {
    let mut fake = FakeScm::new([]).drifting_after(0, QueriedState::Stopped);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), unbounded(), false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(fake.log, vec!["control_stop", "arm_stopped"]);
}

/// The STOP is issued whatever is left of the budget; only the arm after it is bounded.
#[skuld::test]
fn a_stop_is_issued_even_when_the_arm_after_it_expires() {
    let mut fake = FakeScm::new([]).arming(Waited::Expired);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), spent(), false).unwrap(),
        Waited::Expired
    );
    assert_eq!(fake.log, vec!["control_stop", "arm_stopped"]);
}

// settle_and_stop ----

/// [`super::settle_and_stop`] for a caller that has nothing to do before the STOP.
fn settle_and_stop<A: ScmActor>(a: &mut A, deadline: Deadline) -> io::Result<Waited> {
    flat(super::settle_and_stop(a, deadline, false, |_| Ok::<(), Infallible>(())))
}

/// `ended` as the io result it is, for a hold that cannot fail.
fn flat(ended: Result<Waited, SettleError<Infallible>>) -> io::Result<Waited> {
    ended.map_err(|e| match e {
        SettleError::Hold { error, .. } => match error {},
        SettleError::Other(error) => error,
    })
}

/// The `hold` of a caller that logs it in the fake's own log, so that its place among the steps is
/// what the log says.
fn holding(fake: &mut FakeScm) -> io::Result<()> {
    fake.log.push("hold");
    Ok(())
}

/// Each settled state is acted on from the status the first arm returns.
#[skuld::test]
fn settle_and_stop_acts_on_the_state_of_a_marked_service_that_notifies_nothing_at_the_arm() {
    let mut stopped = FakeScm::new([])
        .starting_in(QueriedState::Stopped)
        .marked_after_a_registration();
    assert_eq!(
        super::settle_and_stop(&mut stopped, unbounded(), false, holding).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(stopped.log, ["arm_settle"]);

    for state in [QueriedState::Running, QueriedState::Paused] {
        let mut fake = FakeScm::new([Some(Observed::Stopped)])
            .starting_in(state)
            .marked_after_a_registration();
        assert_eq!(
            super::settle_and_stop(&mut fake, unbounded(), false, holding).unwrap(),
            Waited::Confirmed,
            "{state:?}"
        );
        assert_eq!(
            fake.log,
            [
                "arm_settle",
                "hold",
                "control_stop",
                "arm_stopped",
                "wait",
                "got_stopped"
            ],
            "{state:?}"
        );
        assert!(fake.bad_stops.is_empty(), "{state:?}: {:?}", fake.bad_stops);
    }
}

/// The caller's `hold` runs once the state is settled and before each STOP, not before the wait for
/// a state to settle: what it holds is the process of the service as it is now. A service that is already
/// stopped has no STOP and no hold.
#[skuld::test]
fn settle_and_stop_runs_the_callers_step_before_each_stop_it_sends() {
    let mut fake = FakeScm::new([Some(Observed::Running), Some(Observed::Stopped)])
        .starting_in(QueriedState::StartPending)
        .stop_replies([StopReply::Ok]);
    assert_eq!(
        super::settle_and_stop(&mut fake, unbounded(), false, holding).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(
        fake.log,
        [
            "arm_settle",
            "wait",
            "got_running",
            "hold",
            "control_stop",
            "arm_stopped",
            "wait",
            "got_stopped"
        ]
    );

    // A refused STOP is sent again after the re-arm, and the process is held again for it: the
    // service may have been restarted in between.
    let mut fake = FakeScm::new([Some(Observed::Running), Some(Observed::Stopped)])
        .starting_in(QueriedState::StartPending)
        .stop_replies([StopReply::Os(INVALID_SERVICE_CONTROL), StopReply::Ok]);
    assert_eq!(
        super::settle_and_stop(&mut fake, unbounded(), false, holding).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(
        fake.log,
        [
            "arm_settle",
            "wait",
            "got_running",
            "hold",
            "control_stop",
            "arm_settle",
            "hold",
            "control_stop",
            "arm_stopped",
            "wait",
            "got_stopped"
        ]
    );

    let mut fake = FakeScm::new([Some(Observed::Stopped)]).starting_in(QueriedState::StartPending);
    assert_eq!(
        super::settle_and_stop(&mut fake, unbounded(), false, holding).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(fake.log, ["arm_settle", "wait", "got_stopped"]);
}

/// A service found `STOP_PENDING` (stopped by someone else, or by a `stop` whose wait ran out) is
/// held once, before the wait for its `STOPPED`, with no STOP of ours: the process that is exiting is
/// the one the caller must wait for.
#[skuld::test]
fn settle_and_stop_holds_a_service_found_stop_pending_once_before_waiting() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]).starting_in(QueriedState::StopPending);
    assert_eq!(
        super::settle_and_stop(&mut fake, unbounded(), false, holding).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(fake.log, ["arm_settle", "hold", "wait", "got_stopped"]);
}

/// A hold that fails ends the settle with its error, as for a STOP.
#[skuld::test]
fn settle_and_stop_ends_with_the_error_of_a_hold_of_a_stop_pending_service() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]).starting_in(QueriedState::StopPending);

    let SettleError::Hold { error, stop } =
        super::settle_and_stop(&mut fake, unbounded(), false, |_| Err(io::Error::other("no hold"))).unwrap_err()
    else {
        panic!("a failed hold is a hold failure");
    };

    assert_eq!(error.to_string(), "no hold");
    assert_eq!(stop, StopSent::UnderWay);
    assert_eq!(fake.log, ["arm_settle"]);
}

/// A step that fails ends the settle with its error and no STOP: the service is left as it was.
#[skuld::test]
fn settle_and_stop_sends_no_stop_when_the_callers_step_fails() {
    let mut fake = FakeScm::new([Some(Observed::Running)]).starting_in(QueriedState::StartPending);

    let SettleError::Hold { error, stop } =
        super::settle_and_stop(&mut fake, unbounded(), false, |_| Err(io::Error::other("no hold"))).unwrap_err()
    else {
        panic!("a failed hold is a hold failure");
    };

    assert_eq!(error.to_string(), "no hold");
    assert_eq!(stop, StopSent::None);
    assert_eq!(fake.log, ["arm_settle", "wait", "got_running"]);
}

/// What one SCM interleaving must make [`settle_and_stop`] do.
enum Outcome {
    Confirmed,
    /// An error whose text contains this.
    Fails(&'static str),
}

/// One SCM interleaving over a service found starting: the notifications SCM delivers, whether each accepts STOP, what each STOP
/// is answered, and the steps the loop must take in response.
struct Row {
    name: &'static str,
    waits: Vec<Option<Observed>>,
    accepts: Vec<bool>,
    replies: Vec<StopReply>,
    outcome: Outcome,
    log: Vec<&'static str>,
}

const INVALID_SERVICE_CONTROL: i32 = 1052;
const CANNOT_ACCEPT_CTRL: i32 = 1061;

fn settle_rows() -> Vec<Row> {
    use Observed::{Paused, Pending, Running, Stopped};
    vec![
        Row {
            name: "starting, then stopped",
            waits: vec![Some(Stopped)],
            accepts: vec![],
            replies: vec![],
            outcome: Outcome::Confirmed,
            log: vec!["arm_settle", "wait", "got_stopped"],
        },
        Row {
            name: "running, the stop is accepted, then stopped",
            waits: vec![Some(Running), Some(Stopped)],
            accepts: vec![],
            replies: vec![StopReply::Ok],
            outcome: Outcome::Confirmed,
            log: vec![
                "arm_settle",
                "wait",
                "got_running",
                "control_stop",
                "arm_stopped",
                "wait",
                "got_stopped",
            ],
        },
        Row {
            name: "paused, the stop is accepted, then stopped",
            waits: vec![Some(Paused), Some(Stopped)],
            accepts: vec![],
            replies: vec![StopReply::Ok],
            outcome: Outcome::Confirmed,
            log: vec![
                "arm_settle",
                "wait",
                "got_paused",
                "control_stop",
                "arm_stopped",
                "wait",
                "got_stopped",
            ],
        },
        Row {
            name: "running, a restart began (1052), running again by the re-arm, the stop is accepted, then stopped",
            waits: vec![Some(Running), Some(Stopped)],
            accepts: vec![],
            replies: vec![StopReply::Os(INVALID_SERVICE_CONTROL), StopReply::Ok],
            outcome: Outcome::Confirmed,
            log: vec![
                "arm_settle",
                "wait",
                "got_running",
                "control_stop",
                "arm_settle",
                "control_stop",
                "arm_stopped",
                "wait",
                "got_stopped",
            ],
        },
        Row {
            name: "running, a stop was already delivered (1061), sent once more and refused again: under way, then stopped",
            waits: vec![Some(Running), Some(Stopped)],
            accepts: vec![],
            replies: vec![StopReply::Os(CANNOT_ACCEPT_CTRL), StopReply::Os(CANNOT_ACCEPT_CTRL)],
            outcome: Outcome::Confirmed,
            log: vec![
                "arm_settle",
                "wait",
                "got_running",
                "control_stop",
                "arm_settle",
                "control_stop",
                "arm_stopped",
                "wait",
                "got_stopped",
            ],
        },
        Row {
            name: "running, 1061 because the service was starting, the STOP sent once more is accepted, then stopped",
            waits: vec![Some(Running), Some(Stopped)],
            accepts: vec![],
            replies: vec![StopReply::Os(CANNOT_ACCEPT_CTRL), StopReply::Ok],
            outcome: Outcome::Confirmed,
            log: vec![
                "arm_settle",
                "wait",
                "got_running",
                "control_stop",
                "arm_settle",
                "control_stop",
                "arm_stopped",
                "wait",
                "got_stopped",
            ],
        },
        Row {
            name: "1052, 1061 and an accepted stop in a row",
            waits: vec![Some(Running), Some(Stopped)],
            accepts: vec![],
            replies: vec![
                StopReply::Os(INVALID_SERVICE_CONTROL),
                StopReply::Os(CANNOT_ACCEPT_CTRL),
                StopReply::Ok,
            ],
            outcome: Outcome::Confirmed,
            log: vec![
                "arm_settle",
                "wait",
                "got_running",
                "control_stop",
                "arm_settle",
                "control_stop",
                "arm_settle",
                "control_stop",
                "arm_stopped",
                "wait",
                "got_stopped",
            ],
        },
        Row {
            name: "running and STOP not accepted",
            waits: vec![Some(Running)],
            accepts: vec![false],
            replies: vec![],
            outcome: Outcome::Fails("the service is running and does not accept STOP"),
            log: vec!["arm_settle", "wait", "got_running"],
        },
        Row {
            name: "paused and STOP not accepted",
            waits: vec![Some(Paused)],
            accepts: vec![false],
            replies: vec![],
            outcome: Outcome::Fails("the service is paused and does not accept STOP"),
            log: vec!["arm_settle", "wait", "got_paused"],
        },
        Row {
            name: "running, then another error",
            waits: vec![Some(Running)],
            accepts: vec![],
            replies: vec![StopReply::Os(5)],
            outcome: Outcome::Fails("os error 5"),
            log: vec!["arm_settle", "wait", "got_running", "control_stop"],
        },
        Row {
            name: "running, the stop is accepted, stop pending, then stopped",
            waits: vec![Some(Running), Some(Pending), Some(Stopped)],
            accepts: vec![],
            replies: vec![StopReply::Ok],
            outcome: Outcome::Confirmed,
            log: vec![
                "arm_settle",
                "wait",
                "got_running",
                "control_stop",
                "arm_stopped",
                "wait",
                "got_pending",
                "arm_stopped_only",
                "wait",
                "got_stopped",
            ],
        },
    ]
}

/// Every interleaving ends, returns `Confirmed` only on a `Stopped` observation, and sends a STOP
/// only on a `Running` or `Paused` notification that accepts it. The fake runs dry, and panics, if
/// the loop asks for a notification the row did not script.
#[skuld::test]
fn settle_and_stop_handles_every_scm_interleaving() {
    for row in settle_rows() {
        let mut fake = FakeScm::new(row.waits.clone())
            .starting_in(QueriedState::StartPending)
            .accepting(row.accepts.clone())
            .stop_replies(row.replies.clone());
        let result = settle_and_stop(&mut fake, unbounded());
        match (&row.outcome, result) {
            (Outcome::Confirmed, Ok(Waited::Confirmed)) => {
                assert_eq!(
                    fake.log.last(),
                    Some(&"got_stopped"),
                    "{}: Confirmed without a Stopped observation: {:?}",
                    row.name,
                    fake.log
                );
            }
            (Outcome::Fails(text), Err(e)) => {
                assert!(e.to_string().contains(text), "{}: {e}", row.name);
            }
            (_, other) => panic!("{}: unexpected {other:?}", row.name),
        }
        assert_eq!(fake.log, row.log, "{}", row.name);
        assert!(fake.bad_stops.is_empty(), "{}: {:?}", row.name, fake.bad_stops);
        assert!(fake.waits.is_empty(), "{}: unconsumed notifications", row.name);
    }
}

/// After a 1052 the restart that began may be RUNNING again before the re-arm: the read says so and
/// the STOP is sent as for a notified RUNNING.
#[skuld::test]
fn settle_and_stop_sends_the_stop_again_when_the_read_after_a_1052_shows_running() {
    let mut fake = FakeScm::new([Some(Observed::Running), Some(Observed::Stopped)])
        .starting_in(QueriedState::StartPending)
        .stop_replies([StopReply::Os(INVALID_SERVICE_CONTROL), StopReply::Ok]);
    assert_eq!(settle_and_stop(&mut fake, unbounded()).unwrap(), Waited::Confirmed);
    assert_eq!(fake.stop_count(), 2);
    assert!(fake.bad_stops.is_empty(), "{:?}", fake.bad_stops);
}

/// The service may be STOPPED before the re-arm that follows a refused STOP, whichever code refused.
#[skuld::test]
fn settle_and_stop_is_confirmed_by_a_read_of_stopped_after_a_refused_stop() {
    for code in [INVALID_SERVICE_CONTROL, CANNOT_ACCEPT_CTRL] {
        let mut fake = FakeScm::new([Some(Observed::Running)])
            .starting_in(QueriedState::StartPending)
            .stop_replies([StopReply::Os(code)])
            .drifting_after(1, QueriedState::Stopped);
        assert_eq!(
            settle_and_stop(&mut fake, unbounded()).unwrap(),
            Waited::Confirmed,
            "{code}"
        );
        assert_eq!(
            fake.log,
            vec!["arm_settle", "wait", "got_running", "control_stop", "arm_settle"],
            "{code}"
        );
    }
}

/// A STOP the SCM accepted can be followed by `STOPPED` before the arm that waits for it: the shim
/// finishes its teardown first. The read after that arm confirms it.
#[skuld::test]
fn settle_and_stop_is_confirmed_by_a_read_of_stopped_after_an_accepted_stop() {
    let mut fake = FakeScm::new([Some(Observed::Running)])
        .starting_in(QueriedState::StartPending)
        .stop_replies([StopReply::Ok])
        .drifting_after(1, QueriedState::Stopped);
    assert_eq!(settle_and_stop(&mut fake, unbounded()).unwrap(), Waited::Confirmed);
    assert_eq!(
        fake.log,
        vec!["arm_settle", "wait", "got_running", "control_stop", "arm_stopped"]
    );
}

#[skuld::test]
fn settle_and_stop_names_the_state_that_refuses_a_stop() {
    let mut fake = FakeScm::new([Some(Observed::Paused)])
        .starting_in(QueriedState::StartPending)
        .accepting([false]);
    let err = settle_and_stop(&mut fake, unbounded()).unwrap_err();
    assert_eq!(told(&err), "the service is paused and does not accept STOP");
}

/// A service found settled and not accepting STOP is an error from the status the first arm returns: no STOP is
/// sent, and nothing is waited for.
#[skuld::test]
fn settle_and_stop_sends_no_stop_to_a_service_found_not_accepting_one() {
    for (state, named) in [(QueriedState::Running, "running"), (QueriedState::Paused, "paused")] {
        let mut fake = FakeScm::new([]).starting_in(state).accepting_no_stop();
        let err = settle_and_stop(&mut fake, unbounded()).unwrap_err();
        assert_eq!(told(&err), format!("the service is {named} and does not accept STOP"));
        assert_eq!(fake.log, ["arm_settle"], "{named}");
    }
}

/// A bounded wait that runs out is an expiry, never a confirmation.
#[skuld::test]
fn settle_and_stop_reports_each_kind_of_expiry() {
    let mut fake = FakeScm::new([]).arming(Waited::Expired);
    assert_eq!(settle_and_stop(&mut fake, spent()).unwrap(), Waited::Expired);
    assert_eq!(fake.log, vec!["arm_settle"]);

    let mut fake = FakeScm::new([None]).starting_in(QueriedState::StartPending);
    assert_eq!(settle_and_stop(&mut fake, spent()).unwrap(), Waited::Expired);

    let mut fake = FakeScm::new([Some(Observed::Running), None]).starting_in(QueriedState::StartPending);
    assert_eq!(settle_and_stop(&mut fake, spent()).unwrap(), Waited::Expired);
    assert_eq!(fake.stop_count(), 1);
}

#[skuld::test]
fn start_via_notify_starts_then_arms_running_and_gates_on_running() {
    let mut fake = FakeScm::new([Some(Observed::Running)]);
    assert_eq!(
        start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(fake.log, vec!["start", "arm_settle", "wait", "got_running"]);
}

/// A `RUNNING` current before the start is not the start's answer: the arm follows the start, so it
/// queues nothing for the old run, and what confirms is the notification the new run delivers.
#[skuld::test]
fn a_start_is_not_confirmed_by_a_running_the_service_left_before_the_start() {
    let mut fake = FakeScm::new([Some(Observed::Running)])
        .starting_in(QueriedState::Running)
        .shifting_at("start", QueriedState::Stopped);
    assert_eq!(
        start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap(),
        Waited::Confirmed
    );
    assert!(
        fake.waits.is_empty(),
        "the scripted RUNNING of the new run is what confirmed"
    );
    assert_eq!(fake.log, vec!["start", "arm_settle", "wait", "got_running"]);
}

/// The arm follows the start, so a service that is `RUNNING` by then is seen in the status the arm
/// returns and nothing waits.
#[skuld::test]
fn a_start_whose_service_is_running_before_the_arm_is_confirmed_by_the_read() {
    let mut fake = FakeScm::new([]).drifting_after(0, QueriedState::Running);
    assert_eq!(
        start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(fake.log, vec!["start", "arm_settle"]);
}

/// A service that stopped before the arm is judged like a notified `STOPPED`, with the exit record and
/// wait hint the read carries.
#[skuld::test]
fn a_start_whose_service_stopped_before_the_arm_is_judged_by_the_read() {
    type Script = fn(FakeScm) -> FakeScm;
    let cases: [(&str, ShimKind, Script, Option<&str>); 6] = [
        (
            "daemon ended",
            ShimKind::Shim,
            |f| f.stopped_after(Reported::from_daemon_code(7)),
            None,
        ),
        (
            "shim failed",
            ShimKind::Shim,
            |f| f.stopped_after(Reported::shim_failure(Some(2))),
            Some("the service stopped with exit code 2"),
        ),
        (
            "incomplete stop",
            ShimKind::Shim,
            |f| f.stopped_after(Reported::incomplete_stop()),
            Some(INCOMPLETE_STOP),
        ),
        (
            "refusal",
            ShimKind::Shim,
            |f| f.stopped_after(Reported::Refused),
            Some("goetia-shim refused to start it, and its log says why"),
        ),
        (
            "SCM's failed start, joined",
            ShimKind::Shim,
            |f| {
                f.already_running(QueriedState::StartPending)
                    .stopped_by_scm_with_wait_hint(2000)
            },
            Some("goetia-shim never connected to SCM"),
        ),
        (
            "managed",
            ShimKind::NotShim,
            |f| f.stopped_after(Reported::from_daemon_code(7)),
            Some("the service stopped with service-specific exit code 7"),
        ),
    ];
    for (name, kind, script, error) in cases {
        let mut fake = script(FakeScm::new([]).drifting_after(0, QueriedState::Stopped));
        let result = start_via_notify(&mut fake, &id(), unbounded(), kind);
        match error {
            None => assert_eq!(result.unwrap(), Waited::Confirmed, "{name}"),
            Some(text) => {
                assert_eq!(told(&result.unwrap_err()), text, "{name}");
            }
        }
        assert_eq!(fake.log, vec!["start", "arm_settle"], "{name}");
    }
}

#[skuld::test]
fn a_terminal_stopped_after_start_is_still_an_error_not_an_expiry() {
    // A service that stopped instead of reaching Running is a *failed
    // start*, not a wait that ran out of budget — the caller's remedy
    // differs, so the two must not collapse into one another.
    let mut fake = FakeScm::new([Some(Observed::Stopped)]);
    assert!(start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).is_err());
}

#[skuld::test]
fn a_daemon_that_exited_right_after_launch_is_a_started_service() {
    // `start` confirms the shim launched the daemon, as `systemctl start` confirms the exec: what
    // the daemon does next is not the start's to judge, and racing it would make the answer vary.
    for reported in [Reported::from_daemon_code(7), Reported::Clean] {
        let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_after(reported);
        assert_eq!(
            start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap(),
            Waited::Confirmed,
            "{reported:?}"
        );
    }
}

/// The shim's `(0, 1003)` says it could not show the daemon's tree gone: not a launch to confirm,
/// and the daemon may still be running. A `Stopped` notification can follow a `RUNNING` the wait
/// never saw, so the message claims neither when the record was made nor why.
#[skuld::test]
fn an_incomplete_stop_record_is_a_failed_start() {
    for joined in [None, Some(QueriedState::StartPending)] {
        let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_after(Reported::incomplete_stop());
        if let Some(queried) = joined {
            fake = fake.already_running(queried);
        }

        let err = start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap_err();

        assert_eq!(told(&err), INCOMPLETE_STOP, "{joined:?}");
    }
}

/// The shim's `(0, SHIM_REFUSED)` says it refused before it started a daemon: a failed start that says
/// so, never one that claims a daemon ran or may still be running.
#[skuld::test]
fn a_refusal_record_is_a_failed_start_with_no_daemon() {
    for joined in [None, Some(QueriedState::StartPending)] {
        let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_after(Reported::Refused);
        if let Some(queried) = joined {
            fake = fake.already_running(queried);
        }

        let err = start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap_err();

        assert_eq!(
            told(&err),
            "goetia-shim refused to start it, and its log says why",
            "{joined:?}"
        );
    }
}

/// A daemon that exits with code 1003 is `(1066, 1003)`, not the incomplete-stop record.
#[skuld::test]
fn a_daemon_exiting_1003_is_still_a_started_service() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_after(Reported::from_daemon_code(1003));

    assert_eq!(
        start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap(),
        Waited::Confirmed
    );
}

/// A `start` that lands as SCM's queued recovery start fires gets 1056 over `START_PENDING`. If
/// that attempt fails (missing ImagePath, broken account) SCM reports `STOPPED (0, 0)` with a
/// wait hint of 2000, and the shim never connected to SCM.
#[skuld::test]
fn a_failed_scm_recovery_start_that_a_start_joined_is_a_failed_start() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)])
        .already_running(QueriedState::StartPending)
        .stopped_by_scm_with_wait_hint(2000);

    let err = start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap_err();

    assert_eq!(told(&err), "goetia-shim never connected to SCM");
}

/// A managed service's own host ran, so its `STOPPED (0, 0)` with a leftover wait hint is a failed
/// start, but not one where "goetia-shim never connected to SCM".
#[skuld::test]
fn a_managed_stopped_with_a_wait_hint_that_a_start_joined_does_not_claim_nothing_ran() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)])
        .already_running(QueriedState::StartPending)
        .stopped_by_scm_with_wait_hint(2000);

    let err = start_via_notify(&mut fake, &id(), unbounded(), ShimKind::NotShim).unwrap_err();

    assert_eq!(told(&err), "the service stopped with exit code 0");
}

/// A start SCM accepted is ours, so `(0, 0)` with a wait hint is not SCM's failed attempt.
#[skuld::test]
fn a_stopped_with_a_wait_hint_after_an_accepted_start_is_a_started_service() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_by_scm_with_wait_hint(2000);

    assert_eq!(
        start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap(),
        Waited::Confirmed
    );
}

/// The shim's own report of a daemon's exit is not `(0, 0)`, so a leftover wait hint does not make
/// it a failed start.
#[skuld::test]
fn a_daemon_exit_record_with_a_wait_hint_that_a_start_joined_is_a_started_service() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)])
        .already_running(QueriedState::StartPending)
        .stopped_after(Reported::from_daemon_code(7));
    fake.wait_hint = 2000;

    assert_eq!(
        start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap(),
        Waited::Confirmed
    );
}

/// `(0, 0)` with no wait hint is the shim's clean report: the daemon ran and ended.
#[skuld::test]
fn a_clean_daemon_exit_that_a_start_joined_is_still_a_started_service() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)])
        .already_running(QueriedState::StartPending)
        .stopped_after(Reported::Clean);

    assert_eq!(
        start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap(),
        Waited::Confirmed
    );
}

#[skuld::test]
fn a_shim_failure_before_launch_is_a_failed_start() {
    for reported in [Reported::shim_failure(None), Reported::shim_failure(Some(2))] {
        let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_after(reported);
        let err = start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap_err();
        assert!(
            err.to_string().starts_with("the service stopped with "),
            "{reported:?} gave an error that does not say so: {err}"
        );
    }
}

#[skuld::test]
fn a_managed_service_that_stops_before_running_is_a_failed_start_whatever_it_recorded() {
    // A managed service speaks SCM itself: STOPPED with a service-specific code before RUNNING is
    // how it reports that it could not start. The shim's reading of a record (a daemon exit means
    // the daemon was launched) does not apply to it.
    for reported in [
        Reported::from_daemon_code(7),
        Reported::Clean,
        Reported::incomplete_stop(),
        Reported::Refused,
        Reported::shim_failure(Some(2)),
    ] {
        let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_after(reported);
        let err = start_via_notify(&mut fake, &id(), unbounded(), ShimKind::NotShim).unwrap_err();
        assert!(
            err.to_string().starts_with("the service stopped with "),
            "{reported:?} gave an error that does not say so: {err}"
        );
    }
}

/// A `STOPPED` before `RUNNING` and a start SCM tried and failed are told apart from every failure that does not say the
/// service did not start: a tree that may still run, a paused service, a refused start and a service that is gone.
#[skuld::test]
fn a_failed_start_is_its_own_outcome() {
    use crate::error::carried_composite;

    let after = |observed| FakeScm::new([Some(observed)]);
    let stopped = |reported| after(Observed::Stopped).stopped_after(reported);
    let rejected = |code| FakeScm::new([]).rejecting_start(code);
    let rows = [
        (ShimKind::Shim, stopped(Reported::shim_failure(Some(216))), Some("216")),
        (ShimKind::Shim, stopped(Reported::Refused), Some("refused to start it")),
        (
            ShimKind::Shim,
            after(Observed::Stopped)
                .already_running(QueriedState::StartPending)
                .stopped_by_scm_with_wait_hint(2000),
            Some("never connected"),
        ),
        (ShimKind::NotShim, stopped(Reported::from_daemon_code(7)), Some("7")),
        (ShimKind::NotShim, stopped(Reported::Clean), Some("exit code 0")),
        (ShimKind::Shim, stopped(Reported::incomplete_stop()), None),
        (ShimKind::Unknown, stopped(Reported::incomplete_stop()), None),
        (ShimKind::NotShim, stopped(Reported::incomplete_stop()), Some("1003")),
        (ShimKind::Unknown, stopped(Reported::Clean), Some("exit code 0")),
        (ShimKind::Shim, after(Observed::Paused), None),
        (
            ShimKind::Shim,
            after(Observed::Failed(ERROR_SERVICE_MARKED_FOR_DELETE)).gone_at_arm(2),
            None,
        ),
        // `StartServiceW` tried the start: the image is missing or no program, or its process never reached SCM.
        (ShimKind::Shim, rejected(2), Some("(os error 2)")),
        (ShimKind::NotShim, rejected(3), Some("(os error 3)")),
        (ShimKind::NotShim, rejected(216), Some("(os error 216)")),
        (ShimKind::Shim, rejected(1053), Some("(os error 1053)")),
        (ShimKind::Unknown, rejected(1054), Some("(os error 1054)")),
        // It refused to: no access, a locked database, a disabled service, a dependency, a logon, a deletion.
        (ShimKind::Shim, rejected(5), None),
        (ShimKind::Shim, rejected(1055), None),
        (ShimKind::Shim, rejected(1058), None),
        (ShimKind::Shim, rejected(1068), None),
        (ShimKind::Shim, rejected(1069), None),
        (ShimKind::Shim, rejected(1072), None),
        (ShimKind::Shim, rejected(1075), None),
    ];
    for (kind, mut fake, reason) in rows {
        let err = start_via_notify(&mut fake, &id(), unbounded(), kind).unwrap_err();

        let failed = carried_composite::<FailedStart>(&err).map(ToString::to_string);
        assert_eq!(failed.is_some(), reason.is_some(), "{kind:?}, {reason:?}: {err}");
        if let (Some(failed), Some(reason)) = (failed, reason) {
            assert!(failed.contains(reason), "{kind:?}: {failed}");
        }
    }
}

/// Only Windows' code and the shim's say what to look at: a program that is its own service means by a code what it likes.
#[skuld::test]
fn the_code_of_a_failed_start_is_the_shims_or_windows() {
    let stopped = |reported| FakeScm::new([Some(Observed::Stopped)]).stopped_after(reported);
    let rows = [
        (
            ShimKind::Shim,
            stopped(Reported::shim_failure(Some(267))),
            Some(StartCode::Shim(267)),
        ),
        (ShimKind::Shim, stopped(Reported::Refused), None),
        (ShimKind::NotShim, stopped(Reported::shim_failure(Some(2))), None),
        (ShimKind::Unknown, stopped(Reported::shim_failure(Some(2))), None),
        (
            ShimKind::NotShim,
            FakeScm::new([]).rejecting_start(216),
            Some(StartCode::StartService(216)),
        ),
        (
            ShimKind::Shim,
            FakeScm::new([]).rejecting_start(2),
            Some(StartCode::StartService(2)),
        ),
    ];
    for (kind, mut fake, code) in rows {
        let err = start_via_notify(&mut fake, &id(), unbounded(), kind).unwrap_err();
        let failed = carried_composite::<FailedStart>(&err).expect("a failed start");
        assert_eq!(failed.code(kind), code, "{kind:?}: {err}");
    }
}

/// What the start of a service says when it stopped before it ran: that it did not start, over SCM's record, whether
/// or not its metadata could be read. A tree that may still be running is not that.
#[cfg(windows)]
#[skuld::test]
fn a_stopped_before_running_start_is_not_started() {
    use crate::backend::scm::manager::{shim_answer, start_on};
    use crate::backend::scm::test_support::blob_of;
    use crate::error::{Error, StartAccount};
    use crate::spec::Id;

    let id = Id::try_from("frpc").unwrap();
    let corrupt = std::sync::Arc::new(Error::blob("corrupt"));
    let (plain, native) = (blob_of(Protocol::Plain), blob_of(Protocol::Native));
    let its_own = Some(r"C:\bin\frpc.exe");
    for (blob, image, reported, not_started) in [
        (Ok(&plain), None, Reported::shim_failure(Some(216)), true),
        (Ok(&plain), None, Reported::Refused, true),
        (Ok(&native), None, Reported::from_daemon_code(7), true),
        (Err(&corrupt), None, Reported::Refused, true),
        (Err(&corrupt), its_own, Reported::Refused, true),
        (Ok(&plain), None, Reported::incomplete_stop(), false),
        (Err(&corrupt), None, Reported::incomplete_stop(), false),
        // The exe can be a shim host by another name.
        (Err(&corrupt), its_own, Reported::incomplete_stop(), false),
    ] {
        let answer = shim_answer(blob, || image.map(str::to_string));
        let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_after(reported);

        let err = start_on(&mut fake, &id, Budget::Unbounded, unbounded(), &answer).unwrap_err();

        assert_eq!(
            matches!(err.cause(), Error::NotStarted { id, account: StartAccount::Manager(_) } if id == "frpc"),
            not_started,
            "{reported:?}: {err:?}"
        );
        let said = err.report().to_string();
        assert_eq!(said.contains("did not start"), not_started, "{said}");
        assert_eq!(said.contains("corrupt"), blob.is_err(), "{said}");
        assert_eq!(said.contains("may still be running"), !not_started, "{said}");
    }
}

/// Each code is looked into where it is about: the shim's at the daemon's program and `cwd`, Windows' at the registered
/// image, which for a hosted daemon is the shim.
#[cfg(windows)]
#[skuld::test]
fn a_failed_start_checks_what_its_code_is_about(#[fixture(temp_dir)] dir: &std::path::Path) {
    use crate::backend::scm::manager::{shim_answer, start_on};
    use crate::backend::scm::test_support::blob_of;
    use crate::spec::Id;

    let id = Id::try_from("frpc").unwrap();
    let (gone, bad) = (dir.join("go ne"), dir.join("ba d.exe"));
    std::fs::write(&bad, "not a program").unwrap();
    let does_not_exist = format!("{} does not exist", gone.display());
    let no_program = format!("{} is not a program this Windows can run", bad.display());
    let start = |protocol, mut fake: FakeScm, daemon: &std::path::Path, image: &std::path::Path| {
        let blob = blob_of(protocol);
        let answer = shim_answer(Ok(&blob), || panic!("a blob that decodes decides"));
        let mut common = blob.spec.common().clone();
        common.command = vec![daemon.display().to_string()];
        common.cwd = Some(gone.clone());
        let runs = Runs {
            daemon: Some(match protocol {
                Protocol::Plain => Daemon::Hosted(common),
                Protocol::Native => Daemon::Native {
                    program: daemon.display().to_string(),
                },
            }),
            image: Some(format!("\"{}\" --service", image.display())),
        };
        let err = start_on(&mut fake, &id, Budget::Unbounded, unbounded(), &answer).unwrap_err();
        let err = runs.diagnosed(err, &answer, unbounded(), never_refused);
        (err.report().to_string(), err.raw_os_error())
    };
    let stopped = |code| FakeScm::new([Some(Observed::Stopped)]).stopped_after(Reported::shim_failure(Some(code)));

    for (code, daemon, said) in [
        (2, &gone, does_not_exist.clone()),
        (3, &gone, does_not_exist.clone()),
        (267, &bad, format!("its `cwd` {does_not_exist}")),
        (216, &bad, no_program.clone()),
    ] {
        let (report, _) = start(Protocol::Plain, stopped(code), daemon, &bad);
        assert_eq!(report, format!("`frpc` did not start: {said}. (exit code {code})"));
    }
    for protocol in [Protocol::Plain, Protocol::Native] {
        for (code, image, said) in [(2, &gone, &does_not_exist), (216, &bad, &no_program)] {
            let rejected = FakeScm::new([]).rejecting_start(code);
            let (report, os_error) = start(protocol, rejected, &bad, image);
            assert_eq!(report, format!("`frpc` did not start: {said}. (os error {code})"));
            assert_eq!(os_error, Some(code));
        }
    }

    // Nothing is wrong with what the code is about, or the code is about nothing goetia looks at.
    for (protocol, fake, daemon, image) in [
        (Protocol::Plain, stopped(2), &bad, &gone),
        (Protocol::Plain, stopped(5), &gone, &gone),
        (Protocol::Native, stopped(2), &gone, &gone),
        (Protocol::Plain, FakeScm::new([]).rejecting_start(2), &gone, &bad),
        (Protocol::Native, FakeScm::new([]).rejecting_start(1053), &gone, &gone),
    ] {
        let (report, _) = start(protocol, fake, daemon, image);
        assert!(!report.contains("does not exist"), "{report}");
    }
}

/// The image is a command line: a path with no extension stands for one with `.exe` too, and one with a variable in it is
/// not looked at, since SCM expands it with another environment, nor is one that is not a full path, which SCM looks for in
/// another directory. Without quotes, a blank can be in the path or after it.
#[cfg(windows)]
#[skuld::test]
fn an_image_is_looked_for_as_scm_does(#[fixture(temp_dir)] dir: &std::path::Path) {
    use crate::backend::scm::test_support::SHIM_HEX;

    let cause_with = |daemon, image: String| {
        let runs = Runs {
            daemon,
            image: Some(image),
        };
        runs.cause(StartCode::StartService(2), unbounded())
    };
    let cause = |image| cause_with(None, image);
    let missing = |path: &str| Some(crate::error::Finding::ProgramMissing { path: path.into() });
    let program = dir.join("a b");
    std::fs::write(dir.join("a b.exe"), "").unwrap();
    assert_eq!(cause(format!("\"{}\" x", program.display())), None);
    assert_eq!(cause(format!("{} x", program.display())), None);
    let gone = dir.join("gone");
    assert_eq!(
        cause(format!("\"{}\" x", gone.display())),
        missing(gone.to_str().unwrap())
    );
    assert_eq!(cause(format!(r"{}\%GOETIA_NONE%\x.exe", gone.display())), None);

    let native = |program: &str| {
        Some(Daemon::Native {
            program: program.to_string(),
        })
    };
    let (app, spaced) = (r"C:\goetia-none\gone.exe", r"C:\goetia none\gone.exe");
    let shim = format!(r"C:\goetia-none\goetia-shim-{SHIM_HEX}.exe");
    assert_eq!(cause(app.to_string()), missing(app));
    assert_eq!(cause_with(native(app), format!("{app} --flag")), missing(app));
    assert_eq!(cause(format!("{shim} --service-host")), missing(&shim));
    assert_eq!(cause(format!("{app} --flag")), None);
    assert_eq!(cause_with(native(app), format!("{app}x --flag")), None);
    assert_eq!(cause(spaced.to_string()), None);
    for relative in [
        "goetia-none.exe",
        r"goetia-none\gone.exe",
        r"\goetia-none\gone.exe",
        r"C:gone.exe",
    ] {
        assert_eq!(cause(relative.to_string()), None, "{relative}");
        assert_eq!(cause(format!("\"{relative}\" x")), None, "{relative}");
    }
    assert_eq!(cause_with(native(spaced), spaced.to_string()), None);
}

/// A start that does not wait, and the start of a `restart` that does not, name the cause as one that waits does.
#[cfg(windows)]
#[skuld::test]
fn a_request_that_windows_refuses_names_the_cause(#[fixture(temp_dir)] dir: &std::path::Path) {
    use crate::backend::scm::manager::{shim_answer, start_after_stop_on, start_on};
    use crate::backend::scm::test_support::blob_of;
    use crate::spec::Id;

    let id = Id::try_from("frpc").unwrap();
    let blob = blob_of(Protocol::Native);
    let answer = shim_answer(Ok(&blob), || panic!("a blob that decodes decides"));
    let gone = dir.join("gone.exe");
    let runs = Runs {
        daemon: None,
        image: Some(gone.display().to_string()),
    };
    let fake = || FakeScm::new([]).rejecting_start(2);
    for err in [
        start_on(&mut fake(), &id, Budget::Immediate, unbounded(), &answer).unwrap_err(),
        start_after_stop_on(&mut fake(), &id).unwrap_err(),
    ] {
        let err = runs.diagnosed(err, &answer, unbounded(), never_refused);
        assert_eq!(
            err.report().to_string(),
            format!(
                "failed to start `frpc`: {} does not exist. (os error 2)",
                gone.display()
            )
        );
    }
}

/// The account of a refused logon has been looked up already, so naming it takes none of the start's time.
#[cfg(windows)]
#[skuld::test]
fn a_missing_account_is_named_when_the_starts_time_is_spent() {
    use crate::backend::scm::manager::{shim_answer, start_on};
    use crate::backend::scm::test_support::blob_of;
    use crate::error::AccountKey;
    use crate::spec::Id;

    let id = Id::try_from("frpc").unwrap();
    let blob = blob_of(Protocol::Native);
    let answer = shim_answer(Ok(&blob), || panic!("a blob that decodes decides"));
    let mut fake = FakeScm::new([]).rejecting_start(1069);
    let err = start_on(&mut fake, &id, Budget::Unbounded, unbounded(), &answer).unwrap_err();
    let spent = Budget::Bounded(std::time::Duration::ZERO).start();

    let err = Runs::default().diagnosed(err, &answer, spent, || Some(AccountKey::Name("ghost".to_owned())));

    let said = err.report().to_string();
    assert!(said.contains("ghost"), "{said}");
}

/// `StartServiceW` can say itself that the service did not start. A start it refused to try is not that, nor is one
/// goetia does not wait for.
#[cfg(windows)]
#[skuld::test]
fn a_start_that_windows_tried_and_failed_is_not_started() {
    use crate::backend::scm::manager::{shim_answer, start_on};
    use crate::backend::scm::test_support::blob_of;
    use crate::error::{Error, StartAccount};
    use crate::spec::Id;

    let id = Id::try_from("frpc").unwrap();
    for protocol in [Protocol::Plain, Protocol::Native] {
        let blob = blob_of(protocol);
        let answer = shim_answer(Ok(&blob), || panic!("a blob that decodes decides"));
        let start = |code, budget: Budget| {
            let mut fake = FakeScm::new([]).rejecting_start(code);
            start_on(&mut fake, &id, budget, unbounded(), &answer).unwrap_err()
        };
        for (code, tried) in [(2, true), (216, true), (1053, true), (1058, false), (1068, false)] {
            let err = start(code, Budget::Unbounded);

            assert_eq!(
                matches!(err.cause(), Error::NotStarted { id, account: StartAccount::Manager(_) } if id == "frpc"),
                tried,
                "{code}: {err:?}"
            );
            assert_eq!(err.raw_os_error(), Some(code), "{err:?}");
            let said = err.report().to_string();
            assert!(said.ends_with(&format!("(os error {code})")), "{said}");
        }
        let unwaited = start(1053, Budget::Immediate);
        assert!(matches!(unwaited, Error::Os { .. }), "{unwaited:?}");
    }
}

#[skuld::test]
fn a_managed_service_that_reaches_running_is_a_started_service() {
    let mut fake = FakeScm::new([Some(Observed::Running)]);
    assert_eq!(
        start_via_notify(&mut fake, &id(), unbounded(), ShimKind::NotShim).unwrap(),
        Waited::Confirmed
    );
}

/// `PAUSED` is a settled state that is not `RUNNING`: the start fails naming it instead of waiting for a
/// `RUNNING` that a paused service does not reach.
#[skuld::test]
fn a_start_whose_service_settles_paused_fails_naming_the_state() {
    let mut fake = FakeScm::new([Some(Observed::Paused)]);
    let err = start_via_notify(&mut fake, &id(), unbounded(), ShimKind::NotShim).unwrap_err();
    assert_eq!(told(&err), IS_PAUSED);
    assert!(fake.mask.contains(&QueriedState::Paused), "{:?}", fake.mask);
    assert_eq!(
        fake.log,
        vec!["start", "arm_settle", "wait", "got_paused", "query_status"]
    );
}

#[skuld::test]
fn a_failed_start_names_the_recorded_code() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_after(Reported::shim_failure(Some(2)));
    let err = start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap_err();
    assert_eq!(told(&err), "the service stopped with exit code 2");
}

#[skuld::test]
fn a_stop_wait_whose_deadline_expires_reports_expired() {
    let mut fake = FakeScm::new([Some(Observed::Pending), None]);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), spent(), false).unwrap(),
        Waited::Expired
    );
}

#[skuld::test]
fn an_expired_deadline_still_issues_the_start_request() {
    // Only the *waiting* is bounded. A service that failed to start because
    // goetia ran out of budget while watching for it would be the worst of
    // both answers.
    let mut fake = FakeScm::new([None]);
    assert_eq!(
        start_via_notify(&mut fake, &id(), spent(), ShimKind::Shim).unwrap(),
        Waited::Expired
    );
    assert_eq!(fake.log, vec!["start", "arm_settle", "wait", "got_nothing"]);
}

/// A deadline no re-derivation inside the wait can reproduce: an hour out,
/// where a fresh `Budget::DEFAULT.start()` (or any other budget the code
/// could reach for) lands somewhere else.
fn an_hour_out() -> Deadline {
    Budget::Bounded(std::time::Duration::from_secs(3600)).start()
}

/// A stop's re-arm keeps the caller's deadline: a service that chatters STOP_PENDING forever ends at the
/// caller's budget.
#[skuld::test]
fn a_pending_stop_callback_rearms_under_the_same_deadline() {
    let deadline = an_hour_out();
    let mut fake = FakeScm::new([Some(Observed::Pending), Some(Observed::Stopped)]);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), deadline, false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(fake.arm_count(), 2);
    assert_eq!(fake.arm_deadlines, vec![deadline; 2]);
    assert_eq!(fake.deadlines, vec![deadline; 2]);
}

/// The start's arm and its wait are bounded by the caller's deadline, not a fresh one.
#[skuld::test]
fn a_start_arms_and_waits_under_the_callers_deadline() {
    let deadline = an_hour_out();
    let mut fake = FakeScm::new([Some(Observed::Running)]);
    assert_eq!(
        start_via_notify(&mut fake, &id(), deadline, ShimKind::Shim).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(fake.arm_deadlines, vec![deadline]);
    assert_eq!(fake.deadlines, vec![deadline]);
}

/// What `wait_until` hands its closure: each state off the target, with whether a notification of
/// this wait was already delivered.
#[skuld::test]
fn wait_until_tells_the_closure_whether_a_pending_state_was_delivered() {
    let mut fake = FakeScm::new([Some(Observed::Pending)])
        .starting_in(QueriedState::Running)
        .drifting_after(1, QueriedState::Running);
    let mut seen = vec![];
    let waited = wait_until(
        &mut fake,
        WantState::Stopped,
        WantState::StoppedOnly,
        QueriedState::Stopped,
        unbounded(),
        |sighting| {
            seen.push((sighting.status.state, sighting.pending_delivered));
            Ok(if sighting.pending_delivered {
                ControlFlow::Break(Waited::Expired)
            } else {
                ControlFlow::Continue(())
            })
        },
    )
    .unwrap();
    assert_eq!(waited, Waited::Expired);
    assert_eq!(
        seen,
        vec![(QueriedState::Running, false), (QueriedState::Running, true)]
    );
    assert_eq!(fake.log, vec!["arm_stopped", "wait", "got_pending", "arm_stopped_only"]);
}

/// A `Stopped` notification off the target carries the status of that notification: its record, wait
/// hint and controls accepted, which the arm's status (`START_PENDING`, no record) does not.
#[skuld::test]
fn wait_until_hands_a_notified_stopped_to_the_closure_with_its_record() {
    let mut fake = FakeScm::new([Some(Observed::Stopped)])
        .queried(QueriedState::StartPending, false)
        .stopped_by_scm_with_wait_hint(2000)
        .accepting([false]);
    fake.recorded = RecordedExit {
        win32: 1066,
        specific: 42,
    };
    let mut seen = vec![];
    let waited = wait_until(
        &mut fake,
        WantState::RunningPausedOrStopped,
        WantState::RunningPausedOrStopped,
        QueriedState::Running,
        unbounded(),
        |sighting| {
            seen.push(sighting);
            Ok(match sighting.status.state {
                QueriedState::Stopped => ControlFlow::Break(Waited::Expired),
                _ => ControlFlow::Continue(()),
            })
        },
    )
    .unwrap();
    assert_eq!(waited, Waited::Expired);
    let stopped = seen.last().copied().unwrap();
    assert_eq!(
        stopped.status,
        QueriedStatus {
            state: QueriedState::Stopped,
            accepts_stop: false,
            exit: RecordedExit {
                win32: 1066,
                specific: 42,
            },
            wait_hint: 2000,
        }
    );
    assert!(!stopped.pending_delivered);
}

/// A settled state off the target that the closure lets pass is waited out like a pending one: the
/// wait re-arms with `rearm`, and the arm's status is decided before the wait.
#[skuld::test]
fn wait_until_rearms_with_its_second_mask_after_a_notification_the_closure_lets_pass() {
    let mut fake =
        FakeScm::new([Some(Observed::Paused), Some(Observed::Stopped)]).queried(QueriedState::StartPending, false);
    let mut seen = vec![];
    let waited = wait_until(
        &mut fake,
        WantState::RunningPausedOrStopped,
        WantState::StoppedOnly,
        QueriedState::Stopped,
        unbounded(),
        |sighting| {
            seen.push((sighting.status.state, sighting.pending_delivered));
            Ok(ControlFlow::Continue(()))
        },
    )
    .unwrap();
    assert_eq!(waited, Waited::Confirmed);
    assert_eq!(
        seen,
        vec![
            (QueriedState::StartPending, false),
            (QueriedState::Paused, false),
            (QueriedState::Paused, true),
        ]
    );
    assert_eq!(
        fake.log,
        vec![
            "arm_settle",
            "wait",
            "got_paused",
            "query_status",
            "arm_stopped_only",
            "wait",
            "got_stopped"
        ]
    );
}

/// Under the settled mask, a notified `Stopped` is off the target `Running`: the closure lets it pass,
/// and the wait re-arms with the same mask and decides on that arm's status before it waits.
#[skuld::test]
fn wait_until_rearms_after_a_notified_state_the_closure_lets_pass_under_the_settled_mask() {
    let mut fake =
        FakeScm::new([Some(Observed::Stopped), Some(Observed::Running)]).queried(QueriedState::StartPending, false);
    let mut seen = vec![];
    let waited = wait_until(
        &mut fake,
        WantState::RunningPausedOrStopped,
        WantState::RunningPausedOrStopped,
        QueriedState::Running,
        unbounded(),
        |sighting| {
            seen.push((sighting.status.state, sighting.pending_delivered));
            Ok(ControlFlow::Continue(()))
        },
    )
    .unwrap();
    assert_eq!(waited, Waited::Confirmed);
    assert_eq!(
        seen,
        vec![
            (QueriedState::StartPending, false),
            (QueriedState::Stopped, false),
            (QueriedState::Stopped, true),
        ]
    );
    assert_eq!(
        fake.log,
        vec!["arm_settle", "wait", "got_stopped", "arm_settle", "wait", "got_running"]
    );
}

#[skuld::test]
fn an_arm_that_keeps_lagging_returns_expired_instead_of_looping() {
    // `Waited::Expired` from `arm` is what a bounded arm reports when the
    // SCM answers ERROR_SERVICE_NOTIFY_CLIENT_LAGGING past the deadline. The
    // empty script proves no wait was entered; the log proves the request
    // still went out.
    let mut fake = FakeScm::new([]).arming(Waited::Expired);
    assert_eq!(
        start_via_notify(&mut fake, &id(), spent(), ShimKind::Shim).unwrap(),
        Waited::Expired
    );
    assert_eq!(fake.log, vec!["start", "arm_settle"]);
}

#[skuld::test]
fn a_start_the_scm_rejects_is_reported_as_a_failed_start() {
    // A start the SCM rejects is a failed start, not a wait that ran out of
    // budget. See `already_running_is_recoverable` and
    // `start_re_arms_after_a_non_terminal_callback` for the related cases
    // this doesn't duplicate.
    // ERROR_SERVICE_DISABLED.
    let mut rejecting = FakeScm::new([]).rejecting_start(1058);
    assert!(start_via_notify(&mut rejecting, &id(), unbounded(), ShimKind::Shim).is_err());
}

#[skuld::test]
fn request_start_arms_nothing_and_waits_for_nothing() {
    let mut fake = FakeScm::new([]);
    request_start(&mut fake, &id()).unwrap();
    assert_eq!(fake.log, vec!["start"]);
}

#[skuld::test]
fn request_stop_arms_nothing_and_waits_for_nothing() {
    let mut fake = FakeScm::new([]);
    request_stop(&mut fake, &id()).unwrap();
    assert_eq!(fake.log, vec!["control_stop"]);
}

// a service marked for deletion ---------------------------------------------------------------------------------------

const STOPPED_ONLY: &[QueriedState] = &[QueriedState::Stopped];
const RUNNING_ONLY: &[QueriedState] = &[QueriedState::Running];

/// Round 8: an arm on a delete-marked, `STOPPED` service is refused with 1072. The service is where
/// every stop wants it, so each arm site ends its wait as confirmed on the status read in the arm's
/// place.
#[skuld::test]
fn a_stop_wait_is_confirmed_by_the_status_of_an_arm_refused_on_a_marked_service() {
    // The arm after the STOP.
    let mut fake = FakeScm::new([])
        .drifting_after(0, QueriedState::Stopped)
        .refusing_arms_in(STOPPED_ONLY);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), unbounded(), false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(fake.log, vec!["control_stop", "arm_stopped"]);

    // The re-arm after a `STOP_PENDING` delivery.
    let mut fake = FakeScm::new([Some(Observed::Pending)])
        .drifting_after(1, QueriedState::Stopped)
        .refusing_arms_in(STOPPED_ONLY);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), unbounded(), false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(
        fake.log,
        vec!["control_stop", "arm_stopped", "wait", "got_pending", "arm_stopped_only"]
    );
}

#[skuld::test]
fn settle_and_stop_is_confirmed_by_the_status_of_an_arm_refused_on_a_marked_service() {
    // The first arm.
    let mut fake = FakeScm::new([])
        .starting_in(QueriedState::Stopped)
        .refusing_arms_in(STOPPED_ONLY);
    assert_eq!(settle_and_stop(&mut fake, unbounded()).unwrap(), Waited::Confirmed);
    assert_eq!(fake.log, vec!["arm_settle"]);

    // The re-arm after a refused STOP.
    let mut fake = FakeScm::new([Some(Observed::Running)])
        .starting_in(QueriedState::StartPending)
        .stop_replies([StopReply::Os(INVALID_SERVICE_CONTROL)])
        .drifting_after(1, QueriedState::Stopped)
        .refusing_arms_in(STOPPED_ONLY);
    assert_eq!(settle_and_stop(&mut fake, unbounded()).unwrap(), Waited::Confirmed);
    assert_eq!(
        fake.log,
        vec!["arm_settle", "wait", "got_running", "control_stop", "arm_settle"]
    );

    // The arm after an accepted STOP.
    let mut fake = FakeScm::new([Some(Observed::Running)])
        .starting_in(QueriedState::StartPending)
        .drifting_after(1, QueriedState::Stopped)
        .refusing_arms_in(STOPPED_ONLY);
    assert_eq!(settle_and_stop(&mut fake, unbounded()).unwrap(), Waited::Confirmed);
    assert_eq!(
        fake.log,
        vec!["arm_settle", "wait", "got_running", "control_stop", "arm_stopped"]
    );
}

/// Any state but the wanted one, read where SCM refused to watch, ends the wait with an error that
/// says why nothing is waited for. Round 8 measured the refusal only in `STOPPED`; the other states
/// are modelled, and the answer is never a wait on a registration SCM refused.
#[skuld::test]
fn an_arm_refused_on_a_marked_service_that_is_not_where_the_wait_wants_it_is_an_error() {
    let mut stop = FakeScm::new([])
        .starting_in(QueriedState::Running)
        .refusing_arms_in(RUNNING_ONLY);
    let mut start = FakeScm::new([])
        .drifting_after(0, QueriedState::Stopped)
        .refusing_arms_in(STOPPED_ONLY);
    let mut settle = FakeScm::new([Some(Observed::Running)])
        .starting_in(QueriedState::StartPending)
        .stop_replies([StopReply::Os(INVALID_SERVICE_CONTROL)])
        .refusing_arms_in(RUNNING_ONLY);
    let errors = [
        (
            "running",
            stop_via_notify(&mut stop, &id(), unbounded(), false).unwrap_err(),
        ),
        (
            "stopped",
            start_via_notify(&mut start, &id(), unbounded(), ShimKind::Shim).unwrap_err(),
        ),
        ("running", settle_and_stop(&mut settle, unbounded()).unwrap_err()),
    ];
    for (state, err) in errors {
        assert_eq!(told(&err), marked(state));
    }
}

/// Non-success `dwNotificationStatus` codes a delivery can carry.
const FAILED_DELIVERIES: [u32; 3] = [ERROR_SERVICE_MARKED_FOR_DELETE, ERROR_SERVICE_NOTIFY_CLIENT_LAGGING, 5];

#[skuld::test]
fn a_failed_delivery_is_re_armed_by_every_wait_and_the_arms_read_decides() {
    for code in FAILED_DELIVERIES {
        let mut settle = FakeScm::new([Some(Observed::Failed(code)), Some(Observed::Stopped)])
            .starting_in(QueriedState::StartPending)
            .drifting_after(1, QueriedState::Running);
        assert_eq!(
            settle_and_stop(&mut settle, unbounded()).unwrap(),
            Waited::Confirmed,
            "{code}"
        );
        assert_eq!(
            settle.log,
            vec![
                "arm_settle",
                "wait",
                "got_failed",
                "arm_settle",
                "control_stop",
                "arm_stopped",
                "wait",
                "got_stopped"
            ],
            "settle {code}"
        );
        assert!(settle.bad_stops.is_empty(), "{code}: {:?}", settle.bad_stops);

        let mut start = FakeScm::new([Some(Observed::Failed(code)), Some(Observed::Running)]);
        assert_eq!(
            start_via_notify(&mut start, &id(), unbounded(), ShimKind::Shim).unwrap(),
            Waited::Confirmed,
            "{code}"
        );
        assert_eq!(
            start.log,
            vec![
                "start",
                "arm_settle",
                "wait",
                "got_failed",
                "arm_settle",
                "wait",
                "got_running"
            ],
            "start {code}"
        );

        let mut stop = FakeScm::new([Some(Observed::Failed(code)), Some(Observed::Stopped)]);
        assert_eq!(
            stop_via_notify(&mut stop, &id(), unbounded(), false).unwrap(),
            Waited::Confirmed,
            "{code}"
        );
        assert_eq!(
            stop.log,
            vec![
                "control_stop",
                "arm_stopped",
                "wait",
                "got_failed",
                "arm_stopped_only",
                "wait",
                "got_stopped"
            ],
            "stop {code}"
        );
    }
}

/// A failed delivery is not a notification that reported a state, so the re-arm after it reading `RUNNING`
/// is the service still starting its stop, not one that came back: the stop keeps waiting.
#[skuld::test]
fn a_stop_whose_first_notification_failed_keeps_waiting_when_the_re_arm_reads_running() {
    let mut fake = FakeScm::new([
        Some(Observed::Failed(ERROR_SERVICE_MARKED_FOR_DELETE)),
        Some(Observed::Stopped),
    ])
    .drifting_after(1, QueriedState::Running);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), unbounded(), false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(
        fake.log,
        vec![
            "control_stop",
            "arm_stopped",
            "wait",
            "got_failed",
            "arm_stopped_only",
            "wait",
            "got_stopped"
        ]
    );
}

/// An uninstall racing `sc delete`: the delivery fails with 1072 and the re-arm is refused (or finds the
/// service gone), so the status read in its place says it is stopped.
#[skuld::test]
fn settle_and_stop_is_confirmed_when_a_failed_delivery_is_followed_by_an_arm_on_a_marked_or_deleted_service() {
    let mut marked = FakeScm::new([Some(Observed::Failed(ERROR_SERVICE_MARKED_FOR_DELETE))])
        .starting_in(QueriedState::StartPending)
        .drifting_after(1, QueriedState::Stopped)
        .refusing_arms_in(STOPPED_ONLY);
    assert_eq!(settle_and_stop(&mut marked, unbounded()).unwrap(), Waited::Confirmed);
    assert_eq!(marked.log, vec!["arm_settle", "wait", "got_failed", "arm_settle"]);

    let mut gone = FakeScm::new([Some(Observed::Failed(ERROR_SERVICE_MARKED_FOR_DELETE))])
        .starting_in(QueriedState::StartPending)
        .gone_at_arm(2);
    assert_eq!(settle_and_stop(&mut gone, unbounded()).unwrap(), Waited::Confirmed);
    assert_eq!(gone.log, vec!["arm_settle", "wait", "got_failed", "arm_settle"]);
}

/// A start wants `RUNNING`: a marked service read as that is started.
#[skuld::test]
fn a_start_wait_is_confirmed_by_the_running_status_of_an_arm_refused_on_a_marked_service() {
    let mut fake = FakeScm::new([])
        .drifting_after(0, QueriedState::Running)
        .refusing_arms_in(RUNNING_ONLY);
    assert_eq!(
        start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(fake.log, vec!["start", "arm_settle"]);
}

#[skuld::test]
fn the_error_for_a_marked_service_names_the_state_read() {
    assert_eq!(
        told(&marked_for_deletion(QueriedState::StopPending)),
        marked("stopping")
    );
}

/// A cancel that finds the service deleted (the open of its fresh handle met 1060) ends a stop wait as
/// confirmed, as the delete that follows would.
#[skuld::test]
fn a_stop_wait_reads_a_service_gone_at_an_arm_as_stopped() {
    let mut fake = FakeScm::new([Some(Observed::Pending)]).gone_at_arm(2);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), unbounded(), false).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(
        fake.log,
        vec!["control_stop", "arm_stopped", "wait", "got_pending", "arm_stopped_only"]
    );

    let mut fake = FakeScm::new([Some(Observed::Running)])
        .starting_in(QueriedState::StartPending)
        .stop_replies([StopReply::Os(INVALID_SERVICE_CONTROL)])
        .gone_at_arm(2);
    assert_eq!(settle_and_stop(&mut fake, unbounded()).unwrap(), Waited::Confirmed);
    assert_eq!(
        fake.log,
        vec!["arm_settle", "wait", "got_running", "control_stop", "arm_settle"]
    );
}

/// A start is for `RUNNING`: a service that is gone is not that.
#[skuld::test]
fn a_start_wait_reads_a_service_gone_at_an_arm_as_an_error() {
    let mut fake = FakeScm::new([]).gone_at_arm(1);
    assert_eq!(
        told(&start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap_err()),
        "the service was deleted while goetia waited, so it cannot reach the state waited for"
    );
}

// handle teardown -----------------------------------------------------------------------------------------------------

/// Records which of [`ScmHandles`]' steps ran, in call order.
struct FakeHandles {
    log: Vec<&'static str>,
    outstanding: bool,
}

impl FakeHandles {
    fn new(outstanding: bool) -> Self {
        Self {
            log: vec![],
            outstanding,
        }
    }
}

impl ScmHandles for FakeHandles {
    fn close_handles(&mut self) {
        self.log.push("close");
    }
    fn registration_outstanding(&self) -> bool {
        self.outstanding
    }
    fn drain_queued_apc(&mut self) {
        self.log.push("drain");
    }
}

#[skuld::test]
fn the_handles_close_before_a_queued_apc_is_drained() {
    // Draining first leaves a window in which the SCM can queue a fresh
    // notification against boxes that are about to be freed. Reversing the
    // two lines in `close_then_drain` fails here.
    let mut fake = FakeHandles::new(true);
    close_then_drain(&mut fake);
    assert_eq!(fake.log, vec!["close", "drain"]);
}

#[skuld::test]
fn nothing_is_drained_when_no_registration_is_outstanding() {
    // No arm succeeded, so no APC can be queued and the alertable wait would
    // only be able to run some *other* registration's callback.
    let mut fake = FakeHandles::new(false);
    close_then_drain(&mut fake);
    assert_eq!(fake.log, vec!["close"]);
}

/// A service marked for deletion, held by the actor's handles; it is deleted when the last closes.
struct FakeSession {
    log: Vec<&'static str>,
    /// Open handles to the service: the actor's own before the cancel.
    open: usize,
    /// Whether closing the last handle deletes the service, as for a marked, `STOPPED` one (P12a).
    marked_stopped: bool,
    deleted: bool,
    /// The error opening a fresh handle meets regardless of the service, if any.
    open_error: Option<i32>,
}

impl FakeSession {
    fn new(marked_stopped: bool) -> Self {
        Self {
            log: vec![],
            open: 1,
            marked_stopped,
            deleted: false,
            open_error: None,
        }
    }
}

impl ScmHandles for FakeSession {
    fn close_handles(&mut self) {
        self.log.push("close");
        self.open -= 1;
        if self.open == 0 && self.marked_stopped {
            self.deleted = true;
        }
    }
    fn registration_outstanding(&self) -> bool {
        true
    }
    fn drain_queued_apc(&mut self) {
        self.log.push("drain");
    }
}

impl ReopenHandles for FakeSession {
    type Fresh = ();
    fn open_fresh(&mut self) -> std::io::Result<()> {
        if self.deleted {
            self.log.push("open_failed");
            return Err(std::io::Error::from_raw_os_error(1060));
        }
        if let Some(code) = self.open_error {
            self.log.push("open_failed");
            return Err(std::io::Error::from_raw_os_error(code));
        }
        self.log.push("open");
        self.open += 1;
        Ok(())
    }
    fn install(&mut self, (): ()) {
        self.log.push("install");
    }
}

/// P12a, P13a/b: closing the last handle to a marked, `STOPPED` service deletes it, so the fresh handle
/// is opened while the old one still holds the service. Closing first fails here with 1060.
#[skuld::test]
fn cancelling_a_registration_opens_the_fresh_handles_before_it_closes_the_old() {
    let mut fake = FakeSession::new(true);
    assert_eq!(cancel_registration(&mut fake).unwrap(), Cancelled::Reopened);
    assert!(!fake.deleted, "the cancel deleted the service");
    assert_eq!(fake.open, 1);
    // The old handles still close before the drain (`close_then_drain`).
    assert_eq!(fake.log, vec!["open", "close", "drain", "install"]);
}

/// Opening the fresh handle meets 1060: the service is gone. The old handles are closed and drained,
/// nothing is installed, and the caller is told.
#[skuld::test]
fn a_cancel_whose_fresh_open_meets_1060_reports_the_service_gone() {
    let mut fake = FakeSession::new(false);
    fake.open_error = Some(1060);
    assert_eq!(cancel_registration(&mut fake).unwrap(), Cancelled::ServiceGone);
    assert_eq!(fake.log, vec!["open_failed", "close", "drain"]);
}

/// Any other error leaves the old handles and their registration as they were, for the actor's own
/// teardown to close and drain.
#[skuld::test]
fn a_cancel_whose_fresh_open_fails_otherwise_touches_nothing() {
    let mut fake = FakeSession::new(false);
    fake.open_error = Some(5); // ERROR_ACCESS_DENIED
    let err = cancel_registration(&mut fake).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(5));
    assert_eq!(fake.log, vec!["open_failed"]);
    assert_eq!(fake.open, 1);
}

// the already-running (1056) decision ---------------------------------------------------------------------------------

#[skuld::test]
fn a_queried_running_recovers_an_already_running_start() {
    // The service is up: 1056 here is the goal reached.
    assert!(already_running_is_recoverable(QueriedState::Running));
}

#[skuld::test]
fn a_queried_start_continue_or_pause_pending_recovers_an_already_running_start() {
    // A service something else started, resumed or is pausing is not settled, and the wait resolves
    // it: a failing pause returns to `Running`. Rejecting it failed a start that was going to
    // succeed — narrowing this predicate back to `Running`-only fails here.
    for state in [
        QueriedState::StartPending,
        QueriedState::ContinuePending,
        QueriedState::PausePending,
    ] {
        assert!(already_running_is_recoverable(state), "{state:?}");
    }
}

#[skuld::test]
fn no_other_queried_state_recovers_an_already_running_start() {
    // None of these is on its way to `Running` or unsettled, so treating 1056 as "the wait will
    // complete" would report a start that did not happen instead of what the service is actually doing.
    for state in [QueriedState::Stopped, QueriedState::StopPending, QueriedState::Paused] {
        assert!(
            !already_running_is_recoverable(state),
            "{state:?} must not be recoverable"
        );
    }
}

/// The plain verb is idempotent: a 1056 over a service the query reports
/// `Running` is a start, on both paths.
#[skuld::test]
fn a_plain_start_over_a_running_service_is_a_start() {
    let mut fake = FakeScm::new([]).already_running(QueriedState::Running);
    request_start(&mut fake, &id()).unwrap();

    let mut fake = FakeScm::new([Some(Observed::Running)]).already_running(QueriedState::Running);
    assert_eq!(
        start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap(),
        Waited::Confirmed
    );
}

/// A 1056 over a service the query reports `Running` is the SCM saying the goal is reached, so the
/// wait confirms on it with nothing more to watch — even with the deadline already spent, where the
/// other two backends agree: launchd reads a running job as started under any budget.
#[skuld::test]
fn a_start_the_scm_answers_already_running_is_confirmed_whatever_the_deadline() {
    for deadline in [spent(), unbounded()] {
        let mut fake = FakeScm::new([]).already_running(QueriedState::Running);
        assert_eq!(
            start_via_notify(&mut fake, &id(), deadline, ShimKind::Shim).unwrap(),
            Waited::Confirmed
        );
        assert_eq!(fake.log, vec!["start"], "nothing left to wait for");
    }
}

/// `StartPending` is on its way, not there: under a spent deadline that is still an expiry.
#[skuld::test]
fn a_start_the_scm_answers_start_pending_still_expires_on_a_spent_deadline() {
    let mut fake = FakeScm::new([])
        .already_running(QueriedState::StartPending)
        .arming(Waited::Expired);
    assert_eq!(
        start_via_notify(&mut fake, &id(), spent(), ShimKind::Shim).unwrap(),
        Waited::Expired
    );
}

#[skuld::test]
fn a_plain_start_over_a_stopping_service_is_refused() {
    let mut fake = FakeScm::new([]).already_running(QueriedState::StopPending);
    assert!(request_start(&mut fake, &id()).is_err());
}

/// Whatever the budget, a `start` over a stopping service is never a success, and the error says
/// what to do: `start` is run again once the service has stopped.
#[skuld::test]
fn a_start_over_a_stopping_service_says_it_is_stopping() {
    let mut fake = FakeScm::new([]).already_running(QueriedState::StopPending);
    let waiting = start_via_notify(&mut fake, &id(), unbounded(), ShimKind::Shim).unwrap_err();
    assert_eq!(fake.log, vec!["start"], "nothing is waited for");
    let immediate = request_start(&mut FakeScm::new([]).already_running(QueriedState::StopPending), &id()).unwrap_err();
    for err in [waiting, immediate] {
        assert_eq!(told(&err), IS_STOPPING);
    }
}

/// The first arm queues a delivery of the state at registration, and its status is read after: a service
/// that was `PAUSED` at registration and is resuming at the read is not a paused one, so the delivery
/// alone does not fail the start. The state now decides.
#[skuld::test]
fn a_start_is_not_failed_by_a_paused_the_service_left_before_it_was_delivered() {
    let mut fake = FakeScm::new([])
        .starting_in(QueriedState::Stopped)
        .shifting_at("start", QueriedState::Paused)
        .shifting_at("arm", QueriedState::ContinuePending)
        .shifting_at("wait", QueriedState::Running);
    assert_eq!(
        start_via_notify(&mut fake, &id(), unbounded(), ShimKind::NotShim).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(
        fake.log,
        vec!["start", "arm_settle", "wait", "got_paused", "query_status"]
    );
}

/// A delivered `PAUSED` whose read finds the service resuming is not decided: the wait re-arms under the
/// same deadline, and the `RUNNING` that follows confirms.
#[skuld::test]
fn a_delivered_paused_whose_read_is_pending_keeps_the_start_waiting() {
    let deadline = an_hour_out();
    let mut fake = FakeScm::new([Some(Observed::Running)])
        .starting_in(QueriedState::Stopped)
        .shifting_at("start", QueriedState::Paused)
        .shifting_at("arm", QueriedState::ContinuePending);
    assert_eq!(
        start_via_notify(&mut fake, &id(), deadline, ShimKind::NotShim).unwrap(),
        Waited::Confirmed
    );
    assert_eq!(
        fake.log,
        vec![
            "start",
            "arm_settle",
            "wait",
            "got_paused",
            "query_status",
            "arm_settle",
            "wait",
            "got_running"
        ]
    );
    assert_eq!(fake.arm_deadlines, vec![deadline; 2]);
    assert_eq!(fake.deadlines, vec![deadline; 2]);
}

/// A delivered `PAUSED` whose read finds the service `STOPPED` is judged as a `STOPPED` is, by `kind`.
#[skuld::test]
fn a_delivered_paused_whose_read_is_stopped_is_judged_by_kind() {
    let mut fake = FakeScm::new([])
        .starting_in(QueriedState::Stopped)
        .shifting_at("start", QueriedState::Paused)
        .shifting_at("arm", QueriedState::ContinuePending)
        .shifting_at("wait", QueriedState::Stopped)
        .stopped_after(Reported::from_daemon_code(7));
    let err = start_via_notify(&mut fake, &id(), unbounded(), ShimKind::NotShim).unwrap_err();
    assert_eq!(told(&err), "the service stopped with service-specific exit code 7");
    assert_eq!(
        fake.log,
        vec!["start", "arm_settle", "wait", "got_paused", "query_status"]
    );
}

/// A 1056 over a service that is resuming or pausing is on its way to a settled state: the start waits
/// for it. `RUNNING` confirms, and `PAUSED` is told as paused. The request-only start accepts it, as it
/// does a starting one.
#[skuld::test]
fn a_start_over_a_resuming_or_pausing_service_waits_for_what_it_settles_in() {
    for queried in [QueriedState::ContinuePending, QueriedState::PausePending] {
        let mut fake = FakeScm::new([Some(Observed::Running)]).already_running(queried);
        assert_eq!(
            start_via_notify(&mut fake, &id(), unbounded(), ShimKind::NotShim).unwrap(),
            Waited::Confirmed,
            "{queried:?}"
        );
        assert_eq!(
            fake.log,
            vec!["start", "arm_settle", "wait", "got_running"],
            "{queried:?}"
        );

        let mut fake = FakeScm::new([Some(Observed::Paused)]).already_running(queried);
        let err = start_via_notify(&mut fake, &id(), unbounded(), ShimKind::NotShim).unwrap_err();
        assert_eq!(told(&err), IS_PAUSED, "{queried:?}");

        request_start(&mut FakeScm::new([]).already_running(queried), &id()).unwrap();
    }
}

/// A start over a paused service says the same whether the pause came before the start (1056) or
/// settled after it, and names the state and the way out.
#[skuld::test]
fn a_start_over_a_paused_service_says_it_is_paused() {
    let notified = start_via_notify(
        &mut FakeScm::new([Some(Observed::Paused)]),
        &id(),
        unbounded(),
        ShimKind::NotShim,
    )
    .unwrap_err();
    // Paused when the arm reads the status, before any wait.
    let mut fake = FakeScm::new([]).drifting_after(0, QueriedState::Paused);
    let at_arm = start_via_notify(&mut fake, &id(), unbounded(), ShimKind::NotShim).unwrap_err();
    assert_eq!(fake.log, vec!["start", "arm_settle"]);
    // 1056 over a paused service: nothing is waited for.
    let mut fake = FakeScm::new([]).already_running(QueriedState::Paused);
    let waiting = start_via_notify(&mut fake, &id(), unbounded(), ShimKind::NotShim).unwrap_err();
    assert_eq!(fake.log, vec!["start"]);
    let immediate = request_start(&mut FakeScm::new([]).already_running(QueriedState::Paused), &id()).unwrap_err();
    for err in [notified, at_arm, waiting, immediate] {
        assert_eq!(told(&err), IS_PAUSED);
    }
}

#[skuld::test]
fn a_start_after_an_unconfirmed_stop_over_a_stopping_service_says_so() {
    let mut fake = FakeScm::new([]).already_running(QueriedState::StopPending);
    assert_eq!(told(&request_start_after_stop(&mut fake).unwrap_err()), IS_STOPPING);
}

/// `restart --timeout 0`'s start, over the service the real `goetia-shim`
/// presents between a stop request and its `STOP_PENDING` report: still
/// `RUNNING`. That 1056 is a refusal — reading it as a start reports a
/// restart that leaves the daemon down.
#[skuld::test]
fn a_start_after_an_unconfirmed_stop_refuses_a_service_still_reading_running() {
    let mut fake = FakeScm::new([]).already_running(QueriedState::Running);
    assert!(request_start_after_stop(&mut fake).is_err());
    assert_eq!(fake.log, vec!["start"], "it arms nothing and waits for nothing");
}

/// Every 1056, whatever the query says: none of them establishes that the
/// stop just issued has taken effect.
#[skuld::test]
fn a_start_after_an_unconfirmed_stop_refuses_every_already_running_answer() {
    for state in [
        QueriedState::Stopped,
        QueriedState::StartPending,
        QueriedState::StopPending,
        QueriedState::Running,
        QueriedState::ContinuePending,
        QueriedState::PausePending,
        QueriedState::Paused,
    ] {
        let mut fake = FakeScm::new([]).already_running(state);
        assert!(request_start_after_stop(&mut fake).is_err(), "{state:?}");
    }
}

#[skuld::test]
fn a_start_after_an_unconfirmed_stop_that_the_scm_accepts_is_ok() {
    let mut fake = FakeScm::new([]);
    request_start_after_stop(&mut fake).unwrap();
}

// the lagging-registration (1294) retry loop --------------------------------------------------------------------------

/// Replays `NotifyServiceStatusChangeW` return codes for
/// [`register_until_deadline`], recording each step in call order.
struct FakeRegistrar {
    log: Vec<&'static str>,
    /// Codes for the first `register` calls, front to back.
    codes: VecDeque<u32>,
    /// What every `register` past `codes` returns. Lagging forever is how a
    /// test scripts an SCM that never stops answering 1294.
    forever: u32,
}

impl FakeRegistrar {
    fn new<const N: usize>(codes: [u32; N], forever: u32) -> Self {
        Self {
            log: vec![],
            codes: codes.into(),
            forever,
        }
    }
}

impl NotifyRegistrar for FakeRegistrar {
    fn register(&mut self) -> std::io::Result<u32> {
        self.log.push("register");
        Ok(self.codes.pop_front().unwrap_or(self.forever))
    }
    fn reopen(&mut self) -> std::io::Result<()> {
        self.log.push("reopen");
        Ok(())
    }
}

#[skuld::test]
fn a_registrar_that_keeps_lagging_returns_expired_instead_of_looping() {
    // The 1294 remedy re-enters the loop, so the deadline is the only thing
    // that can end it — there is deliberately no retry counter. Remove the
    // `deadline.expired()` check and this test does not fail, it HANGS, so
    // prove it bites with `cargo nextest run --profile ci <name>` and expect
    // TIMEOUT.
    let mut fake = FakeRegistrar::new([], ERROR_SERVICE_NOTIFY_CLIENT_LAGGING);
    assert_eq!(
        register_until_deadline(&mut fake, spent()).unwrap(),
        Registration::Expired
    );
    // The check sits at the TOP of the loop, so a deadline that is already
    // spent does not even attempt a registration.
    assert!(fake.log.is_empty());
}

#[skuld::test]
fn a_lagging_registration_reopens_the_handles_and_arms_again() {
    // The documented 1294 remedy, and the only path that re-enters the loop.
    let mut fake = FakeRegistrar::new([ERROR_SERVICE_NOTIFY_CLIENT_LAGGING], 0);
    assert_eq!(
        register_until_deadline(&mut fake, unbounded()).unwrap(),
        Registration::Registered
    );
    assert_eq!(fake.log, vec!["register", "reopen", "register"]);
}

#[skuld::test]
fn a_registration_refused_for_a_marked_service_is_reported_not_retried() {
    let mut fake = FakeRegistrar::new([], ERROR_SERVICE_MARKED_FOR_DELETE);
    assert_eq!(
        register_until_deadline(&mut fake, unbounded()).unwrap(),
        Registration::MarkedForDelete
    );
    assert_eq!(fake.log, vec!["register"]);
}

#[skuld::test]
fn a_registration_error_that_is_not_lagging_is_reported_not_retried() {
    // Anything other than 0 or 1294 is the SCM's own failure: report it
    // rather than reopening handles in a loop that cannot help.
    let mut fake = FakeRegistrar::new([], 5); // ERROR_ACCESS_DENIED
    let err = register_until_deadline(&mut fake, unbounded()).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(5));
    assert_eq!(fake.log, vec!["register"]);
}

// a stop that left the daemon running ---------------------------------------------------------------------------------

/// The shim reported that it could not show the daemon's tree gone, and SCM recorded it.
fn incomplete(fake: FakeScm) -> FakeScm {
    fake.stopped_after(Reported::incomplete_stop())
}

/// How a stop is confirmed, as the script of each of the two stop waits. `None` for a way the wait has no
/// such script for.
struct Confirming {
    name: &'static str,
    stop: Option<fn() -> FakeScm>,
    settle: Option<fn() -> FakeScm>,
}

fn confirmations() -> [Confirming; 7] {
    let under_way = || {
        FakeScm::new([Some(Observed::Pending), Some(Observed::Stopped)])
            .stop_replies([StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL)])
            .queried(QueriedState::StopPending, false)
    };
    [
        Confirming {
            name: "a stop we sent",
            stop: Some(|| FakeScm::new([Some(Observed::Stopped)])),
            settle: Some(|| {
                FakeScm::new([Some(Observed::Running), Some(Observed::Stopped)])
                    .starting_in(QueriedState::StartPending)
                    .stop_replies([StopReply::Ok])
            }),
        },
        // 1061: a stop is under way.
        Confirming {
            name: "a stop under way",
            stop: Some(under_way),
            settle: Some(|| {
                FakeScm::new([Some(Observed::Running), Some(Observed::Stopped)])
                    .starting_in(QueriedState::StartPending)
                    .stop_replies([
                        StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL),
                        StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL),
                    ])
            }),
        },
        // The status an arm returns, and the one read in place of an arm SCM refused on a marked service.
        Confirming {
            name: "the status of an arm",
            stop: Some(|| FakeScm::new([]).drifting_after(0, QueriedState::Stopped)),
            settle: None,
        },
        Confirming {
            name: "the status of a refused arm on a marked service",
            stop: Some(|| {
                FakeScm::new([])
                    .drifting_after(0, QueriedState::Stopped)
                    .refusing_arms_in(STOPPED_ONLY)
            }),
            settle: None,
        },
        // `stop_via_notify` sends its STOP first, so it has no already-stopped service to find.
        Confirming {
            name: "a service already stopped",
            stop: None,
            settle: Some(|| FakeScm::new([]).starting_in(QueriedState::Stopped)),
        },
        Confirming {
            name: "a service already stopped and marked",
            stop: None,
            settle: Some(|| {
                FakeScm::new([])
                    .starting_in(QueriedState::Stopped)
                    .marked_after_a_registration()
            }),
        },
        Confirming {
            name: "a service already stopped that SCM refuses to watch",
            stop: None,
            settle: Some(|| {
                FakeScm::new([])
                    .starting_in(QueriedState::Stopped)
                    .refusing_arms_in(STOPPED_ONLY)
            }),
        },
    ]
}

/// What the stop wait `run` came to with the record `fake` holds: whether it failed as an incomplete
/// stop. Any other end is a confirmed stop.
fn is_judged(ended: io::Result<Waited>) -> bool {
    match ended {
        Ok(waited) => {
            assert_eq!(waited, Waited::Confirmed);
            false
        }
        Err(e) => {
            assert!(carried_composite::<IncompleteStop>(&e).is_some(), "{e}");
            true
        }
    }
}

/// A shim's stop that SCM confirmed with the incomplete-stop record fails, whichever way the stop was
/// confirmed (see [`confirmations`]: a STOP we sent, one already under way (1061), the status of an arm,
/// the status read in place of an arm refused on a marked service, a service already `STOPPED`), and the
/// same in `stop`'s wait and `uninstall`'s.
#[skuld::test]
fn a_shims_stop_with_the_incomplete_stop_record_fails_however_it_was_confirmed() {
    for Confirming { name, stop, settle } in confirmations() {
        if let Some(script) = stop {
            let ended = stop_via_notify(&mut incomplete(script()), &id(), unbounded(), true);
            assert!(is_judged(ended), "stop_via_notify over {name}");
        }
        if let Some(script) = settle {
            let ended = flat(super::settle_and_stop(
                &mut incomplete(script()),
                unbounded(),
                true,
                |_| Ok::<(), Infallible>(()),
            ));
            assert!(is_judged(ended), "settle_and_stop over {name}");
        }
    }
}

/// Not a shim's service: the record is the service's own, and no stop over it fails.
#[skuld::test]
fn a_stop_of_a_service_that_is_not_a_shims_is_not_judged_by_the_shims_record() {
    for Confirming { name, stop, settle } in confirmations() {
        if let Some(script) = stop {
            let ended = stop_via_notify(&mut incomplete(script()), &id(), unbounded(), false);
            assert!(!is_judged(ended), "stop_via_notify over {name}");
        }
        if let Some(script) = settle {
            let ended = flat(super::settle_and_stop(
                &mut incomplete(script()),
                unbounded(),
                false,
                |_| Ok::<(), Infallible>(()),
            ));
            assert!(!is_judged(ended), "settle_and_stop over {name}");
        }
    }
}

/// Every other record of a shim's stop is a stop: the clean one, a daemon's code, a refusal, a shim failure.
#[skuld::test]
fn a_shims_stop_with_any_other_record_does_not_fail() {
    for reported in [
        Reported::Clean,
        Reported::from_daemon_code(7),
        Reported::Refused,
        Reported::shim_failure(Some(2)),
    ] {
        let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_after(reported);
        assert_eq!(
            stop_via_notify(&mut fake, &id(), unbounded(), true).unwrap(),
            Waited::Confirmed,
            "{reported:?}"
        );
    }
}

/// A service found gone is stopped with nothing read, so there is no record to judge.
#[skuld::test]
fn a_shims_service_found_gone_is_a_stop() {
    let mut fake = FakeScm::new([Some(Observed::Pending)]).gone_at_arm(2);
    assert_eq!(
        stop_via_notify(&mut fake, &id(), unbounded(), true).unwrap(),
        Waited::Confirmed
    );
}

/// `stop_and_await_exit` fails over the record, as the stop under it does.
#[skuld::test]
fn stop_and_await_exit_fails_over_a_shims_incomplete_stop_record() {
    let mut fake = incomplete(FakeScm::new([Some(Observed::Stopped)]));

    let err = stop_and_await_exit(
        &mut fake,
        &id(),
        unbounded(),
        &mut HoldOutcome::<u32>::NoProcess,
        true,
        no_end,
    )
    .unwrap_err();

    assert!(carried_composite::<IncompleteStop>(&err).is_some(), "{err}");
}

/// The shim process goetia holds is ended before the incomplete stop is returned: its KILL_ON_JOB_CLOSE
/// job is the last thing that can still kill the tree.
#[skuld::test]
fn stop_and_await_exit_ends_the_held_process_of_an_incomplete_stop_before_failing() {
    let mut fake = incomplete(FakeScm::new([Some(Observed::Stopped)]));
    let calls = std::cell::RefCell::new(vec![]);

    let err = stop_and_await_exit(
        &mut fake,
        &id(),
        unbounded(),
        &mut HoldOutcome::Held(7u32),
        true,
        ending(
            |process| {
                calls.borrow_mut().push(("terminate", *process));
                Ok(())
            },
            |process, _, _| {
                calls.borrow_mut().push(("wait", *process));
                Ok(Waited::Confirmed)
            },
        ),
    )
    .unwrap_err();

    assert!(carried_composite::<IncompleteStop>(&err).is_some(), "{err}");
    assert_eq!(*calls.borrow(), vec![("terminate", 7), ("wait", 7)]);
}

/// The incomplete stop is returned whatever became of ending the held process, and says when the
/// process was not seen to exit, with why: goetia has no log at this layer to say it in.
#[skuld::test]
fn an_incomplete_stop_says_when_the_held_process_was_not_ended() {
    let plain = stop_and_await_exit(
        &mut incomplete(FakeScm::new([Some(Observed::Stopped)])),
        &id(),
        unbounded(),
        &mut HoldOutcome::<u32>::NoProcess,
        true,
        no_end,
    )
    .unwrap_err()
    .to_string();
    let ran = |terminate: io::Result<()>, exit: io::Result<Waited>| {
        let mut fake = incomplete(FakeScm::new([Some(Observed::Stopped)]));
        let err = stop_and_await_exit(
            &mut fake,
            &id(),
            spent(),
            &mut HoldOutcome::Held(7u32),
            true,
            ending(|_| terminate, |_, _, _| exit),
        )
        .unwrap_err();
        assert!(carried_composite::<IncompleteStop>(&err).is_some(), "{err}");
        err.to_string()
    };

    assert_eq!(
        ran(Ok(()), Ok(Waited::Confirmed)),
        plain,
        "an exited process adds nothing"
    );
    assert_eq!(
        ran(Err(io::Error::other("denied")), Ok(Waited::Confirmed)),
        plain,
        "a process that exited anyway adds nothing"
    );
    let lingers = ran(Ok(()), Ok(Waited::Expired));
    assert!(
        lingers.starts_with(&plain) && lingers.contains("had not exited"),
        "{lingers}"
    );
    let refused = ran(Err(io::Error::other("denied")), Ok(Waited::Expired));
    assert!(
        refused.contains("had not exited") && refused.contains("terminating it failed") && refused.contains("denied"),
        "{refused}"
    );
    let failed = ran(Ok(()), Err(io::Error::other("wait failed")));
    assert!(
        failed.starts_with(&plain)
            && failed.contains("waiting for it to exit failed")
            && failed.contains("wait failed"),
        "{failed}"
    );
    let both = ran(Err(io::Error::other("denied")), Err(io::Error::other("wait failed")));
    assert!(
        both.contains("waiting for it to exit failed")
            && both.contains("wait failed")
            && both.contains("terminating it failed")
            && both.contains("denied"),
        "{both}"
    );
}

/// The words of an incomplete stop that ended the held process, as `end` left it, and the errors in
/// them: a failed wait is a cause the one search reaches, a failed terminate is only mentioned.
#[skuld::test]
fn an_incomplete_stops_held_process_is_told_in_words_and_its_errors_are_searched() {
    use crate::error::Error;
    use crate::error::error_tests::finds_os_code;

    let ran = |terminate: io::Result<()>, exit: io::Result<Waited>| {
        let mut fake = incomplete(FakeScm::new([Some(Observed::Stopped)]));
        stop_and_await_exit(
            &mut fake,
            &id(),
            spent(),
            &mut HoldOutcome::Held(7u32),
            true,
            ending(|_| terminate, |_, _, _| exit),
        )
        .unwrap_err()
    };
    let plain = ran(Ok(()), Ok(Waited::Confirmed)).to_string();
    let held = format!("{plain}; goetia held the shim's process to end it, and ");

    let lingers = ran(Ok(()), Ok(Waited::Expired));
    assert_eq!(
        lingers.to_string(),
        format!("{held}it had not exited when the wait for it ended")
    );
    let refused = ran(Err(io::Error::other("denied")), Ok(Waited::Expired));
    assert_eq!(
        refused.to_string(),
        format!("{held}it had not exited when the wait for it ended, and terminating it failed: denied")
    );
    let failed = ran(Ok(()), Err(io::Error::other("wait failed")));
    assert_eq!(
        failed.to_string(),
        format!("{held}waiting for it to exit failed: wait failed")
    );
    let both = ran(Err(io::Error::other("denied")), Err(io::Error::other("wait failed")));
    assert_eq!(
        both.to_string(),
        format!("{held}waiting for it to exit failed: wait failed, and terminating it failed: denied")
    );

    let reported = Error::os("stop `frpc`", both).report().to_string();
    assert_eq!(
        reported,
        format!(
            "failed to stop `frpc`: {held}waiting for it to exit failed: wait failed, and terminating it failed: denied"
        )
    );

    let coded = Error::os(
        "stop `frpc`",
        ran(
            Err(io::Error::from_raw_os_error(32)),
            Err(io::Error::from_raw_os_error(31)),
        ),
    );
    assert!(finds_os_code(&coded, 31), "the failed wait is a cause: {coded:?}");
    assert!(
        !finds_os_code(&coded, 32),
        "the failed terminate is only mentioned: {coded:?}"
    );
    let lingered = Error::os(
        "stop `frpc`",
        ran(Err(io::Error::from_raw_os_error(32)), Ok(Waited::Expired)),
    );
    assert!(!finds_os_code(&lingered, 32), "{lingered:?}");
}

// the process held across an incomplete stop --------------------------------------------------------------------------

/// The process `end_on_incomplete_stop` ended, with what `held` was left as.
fn ended_by_incomplete_stop(waited: io::Result<Waited>, held: &mut HoldOutcome<u32>) -> (io::Result<Waited>, Vec<u32>) {
    let ended = std::cell::RefCell::new(vec![]);
    let waited = end_on_incomplete_stop(waited, held, |process| {
        ended.borrow_mut().push(process);
        Ok(EndProcessOutcome::Exited)
    });
    (waited, ended.into_inner())
}

/// Only an incomplete stop ends the process here: a confirmed stop and any other failure leave it to
/// the caller, which ends it after a confirmed stop (see [`stop_and_await_exit`]) or drops it.
#[skuld::test]
fn only_an_incomplete_stop_ends_the_held_process() {
    for waited in [
        Ok(Waited::Confirmed),
        Ok(Waited::Expired),
        Err(io::Error::other("not left stopped")),
    ] {
        let mut held = HoldOutcome::Held(7u32);

        let (passed, ended) = ended_by_incomplete_stop(waited, &mut held);

        assert!(ended.is_empty(), "{passed:?}");
        assert!(matches!(held, HoldOutcome::Held(7)), "{held:?}");
    }
}

/// With nothing held the incomplete stop is returned as it is, and a process goetia could not open
/// keeps the reason it was not held.
#[skuld::test]
fn an_incomplete_stop_with_no_process_held_is_returned_as_it_is() {
    for held in [
        HoldOutcome::NoProcess,
        HoldOutcome::Refused(io::Error::other("access denied")),
    ] {
        let mut held = held;
        let waited = stop_via_notify(
            &mut incomplete(FakeScm::new([Some(Observed::Stopped)])),
            &id(),
            unbounded(),
            true,
        );

        let (waited, ended) = ended_by_incomplete_stop(waited, &mut held);

        assert!(carried_composite::<IncompleteStop>(&waited.unwrap_err()).is_some());
        assert!(ended.is_empty());
        assert!(
            matches!(held, HoldOutcome::NoProcess | HoldOutcome::Refused(_)),
            "{held:?}"
        );
    }
}

// start's vocabulary, through what `runs_a_shim` answers --------------------------------------------------------------

/// A service whose blob will not decode is a shim's only when its image says so: a start over an image
/// of the user's own, or one that could not be read, is judged as strictly as a `protocol: native`
/// service's, and its failure says that the blob could not be read. Driven through `start`'s own wait
/// over the scripted SCM, from the answer of the predicate `start` and `stop` share.
/// The service ends right after it was started, which only the shim's vocabulary calls a start.
#[cfg(windows)]
#[skuld::test]
fn a_start_over_an_unreadable_blob_is_strict_unless_the_image_is_a_shim() {
    use crate::backend::scm::manager::{shim_answer, start_on};
    use crate::backend::scm::test_support::SHIM_HEX;
    use crate::spec::Id;

    let shim = format!(r#""C:\Program Files\Goetia\goetia-shim-{SHIM_HEX}.exe" --service-host"#);
    let corrupt = std::sync::Arc::new(crate::error::Error::blob("corrupt"));
    let id = Id::try_from("frpc").unwrap();

    for (image, started) in [
        (Some(shim.as_str()), true),
        (Some(r"C:\bin\frpc.exe"), false),
        (None, false),
    ] {
        let answer = shim_answer(Err(&corrupt), || image.map(str::to_string));
        let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_after(Reported::Clean);

        let result = start_on(&mut fake, &id, Budget::Unbounded, unbounded(), &answer);

        match (started, result) {
            (true, Ok(())) => {}
            (false, Err(e)) => {
                let said = e.report().to_string();
                assert!(
                    said.contains("could not be read") && said.contains("corrupt"),
                    "{image:?}: {said}"
                );
            }
            (_, result) => panic!("{image:?}: started should be {started}, got {result:?}"),
        }
    }
}

/// A start that fails over an unreadable blob names the blob whichever vocabulary the image gave it:
/// a shim's, which is not a `protocol: native` service's, says so.
#[cfg(windows)]
#[skuld::test]
fn a_failed_start_of_a_shim_known_by_its_image_names_the_unreadable_blob() {
    use crate::backend::scm::manager::{shim_answer, start_on};
    use crate::backend::scm::test_support::SHIM_HEX;
    use crate::spec::Id;

    let shim = format!(r#""C:\Program Files\Goetia\goetia-shim-{SHIM_HEX}.exe" --service-host"#);
    let corrupt = std::sync::Arc::new(crate::error::Error::blob("corrupt"));
    let answer = shim_answer(Err(&corrupt), || Some(shim));
    let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_after(Reported::incomplete_stop());

    let err = start_on(
        &mut fake,
        &Id::try_from("frpc").unwrap(),
        Budget::Unbounded,
        unbounded(),
        &answer,
    )
    .unwrap_err();

    let said = err.report().to_string();
    assert!(said.contains("could not be read") && said.contains("corrupt"), "{said}");
    assert!(said.contains("may still be running"), "{said}");
    assert!(
        !said.contains("protocol: native"),
        "the start was judged as a shim's: {said}"
    );
}

/// A start that times out over an unreadable blob names the blob too, whichever vocabulary the image
/// gave it: the timeout is a start judged without the blob as much as a failed one.
#[cfg(windows)]
#[skuld::test]
fn a_timed_out_start_over_an_unreadable_blob_names_the_blob() {
    use crate::backend::scm::manager::{shim_answer, start_on};
    use crate::backend::scm::test_support::SHIM_HEX;
    use crate::spec::Id;

    let shim = format!(r#""C:\Program Files\Goetia\goetia-shim-{SHIM_HEX}.exe" --service-host"#);
    let corrupt = std::sync::Arc::new(crate::error::Error::blob("corrupt"));

    for image in [shim.as_str(), r"C:\bin\frpc.exe"] {
        let answer = shim_answer(Err(&corrupt), || Some(image.to_string()));
        let mut fake = FakeScm::new([None]);

        let err = start_on(
            &mut fake,
            &Id::try_from("frpc").unwrap(),
            Budget::Bounded(std::time::Duration::from_secs(3600)),
            spent(),
            &answer,
        )
        .unwrap_err();

        assert!(
            matches!(err.cause(), crate::error::Error::WaitTimeout { awaited: "running", .. }),
            "{image}: {err:?}"
        );
        let said = err.report().to_string();
        assert!(
            said.contains("could not be read") && said.contains("corrupt"),
            "{image}: {said}"
        );
    }
}

/// The `refused` of a start that is not refused for a logon: it is never called.
#[cfg(windows)]
fn never_refused() -> Option<AccountKey> {
    panic!("only a start refused for a logon forgets the prompt's answer")
}

/// A start Windows refuses because the account cannot log on (`ERROR_SERVICE_LOGON_FAILED`, which a wrong password
/// gives) is `Error::ServiceLogonFailed`, whether the start waits or not, and forgets the prompt's answer once.
/// Another refusal forgets nothing.
#[cfg(windows)]
#[skuld::test]
fn a_start_refused_for_a_logon_is_a_logon_failure() {
    use crate::backend::scm::manager::{shim_answer, start_on};
    use crate::backend::scm::test_support::blob_of;
    use crate::error::Error;
    use crate::spec::Id;

    let id = Id::try_from("frpc").unwrap();
    let blob = blob_of(Protocol::Plain);
    for budget in [Budget::Immediate, Budget::Unbounded] {
        let answer = shim_answer(Ok(&blob), || panic!("a blob that decodes decides"));
        let mut fake = FakeScm::new([]).rejecting_start(1069);
        let forgot = std::cell::Cell::new(0);

        let err = start_on(&mut fake, &id, budget, unbounded(), &answer).unwrap_err();
        let err = Runs::default().diagnosed(err, &answer, unbounded(), || {
            forgot.set(forgot.get() + 1);
            None
        });

        assert!(
            matches!(&err, Error::ServiceLogonFailed { service, .. } if service == "frpc"),
            "{budget:?}: {err:?}"
        );
        assert_eq!(forgot.get(), 1, "{budget:?}");
        let mut disabled = FakeScm::new([]).rejecting_start(1058);
        let err = start_on(&mut disabled, &id, budget, unbounded(), &answer).unwrap_err();
        let err = Runs::default().diagnosed(err, &answer, unbounded(), never_refused);
        assert!(!matches!(err, Error::ServiceLogonFailed { .. }), "{budget:?}: {err:?}");
    }
}

/// An account that does not exist is named, and what helps then is another thing than for a wrong password.
#[cfg(windows)]
#[skuld::test]
fn a_logon_refused_for_an_account_that_is_gone_names_it() {
    use crate::backend::scm::manager::{shim_answer, start_after_stop_on};
    use crate::backend::scm::test_support::blob_of;
    use crate::spec::Id;

    let id = Id::try_from("frpc").unwrap();
    let answer = shim_answer(Ok(&blob_of(Protocol::Plain)), || panic!("a blob that decodes decides"));
    let refused = |missing: Option<AccountKey>| {
        let mut fake = FakeScm::new([]).rejecting_start(1069);
        let err = start_after_stop_on(&mut fake, &id).unwrap_err();
        let err = Runs::default().diagnosed(err, &answer, unbounded(), || missing);
        assert_eq!(err.raw_os_error(), Some(1069), "{err:?}");
        err.report().to_string()
    };
    assert_eq!(
        refused(Some(AccountKey::Name(r".\ghost".to_string()))),
        r"failed to start the service `frpc`: user `.\ghost` was not found on this machine. (os error 1069). If the account was deleted, create it, then uninstall the daemon and install it again. Or give the daemon another `user:` and install it"
    );
    let as_before = refused(None);
    assert!(as_before.contains("the password may be wrong"), "{as_before}");
    assert!(!as_before.contains("was deleted"), "{as_before}");
}

/// `restart --timeout 0`'s start, refused because the account cannot log on, is `Error::ServiceLogonFailed` as
/// `start`'s is, and forgets the prompt's answer as it does; another refusal forgets nothing.
#[cfg(windows)]
#[skuld::test]
fn a_restarts_start_refused_for_a_logon_is_a_logon_failure() {
    use crate::backend::scm::manager::{shim_answer, start_after_stop_on};
    use crate::backend::scm::test_support::blob_of;
    use crate::error::Error;
    use crate::spec::Id;

    let id = Id::try_from("frpc").unwrap();
    let mut fake = FakeScm::new([]).rejecting_start(1069);
    let forgot = std::cell::Cell::new(0);

    let answer = shim_answer(Ok(&blob_of(Protocol::Plain)), || panic!("a blob that decodes decides"));
    let told = Runs::default();

    let err = start_after_stop_on(&mut fake, &id).unwrap_err();
    let err = told.diagnosed(err, &answer, unbounded(), || {
        forgot.set(forgot.get() + 1);
        None
    });

    assert!(
        matches!(&err, Error::ServiceLogonFailed { service, .. } if service == "frpc"),
        "{err:?}"
    );
    assert_eq!(forgot.get(), 1);
    let mut disabled = FakeScm::new([]).rejecting_start(1058);
    let err = start_after_stop_on(&mut disabled, &id).unwrap_err();
    let err = told.diagnosed(err, &answer, unbounded(), never_refused);
    assert!(
        matches!(&err, Error::Os { what, .. } if what == "start `frpc`"),
        "{err:?}"
    );
}

/// A blob that decodes decides the vocabulary of `start`: `protocol: plain` is the shim's, so a service
/// that ends right after it was started is started, and `protocol: native` is strict and fails, with no
/// blob error to name since the blob was read.
#[cfg(windows)]
#[skuld::test]
fn a_start_over_a_decodable_blob_is_read_by_its_kind() {
    use crate::backend::scm::manager::{shim_answer, start_on};
    use crate::backend::scm::test_support::blob_of;
    use crate::spec::Id;

    let id = Id::try_from("frpc").unwrap();
    let image_is_not_read = || panic!("a blob that decodes decides; the image is not read");

    for kind in [Protocol::Plain, Protocol::Native] {
        let answer = shim_answer(Ok(&blob_of(kind)), image_is_not_read);
        let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_after(Reported::Clean);

        let result = start_on(&mut fake, &id, Budget::Unbounded, unbounded(), &answer);

        match (kind, result) {
            (Protocol::Plain, Ok(())) => {}
            (Protocol::Native, Err(e)) => {
                let said = e.report().to_string();
                assert!(
                    said.contains("`frpc` did not start: the service stopped with"),
                    "{said}"
                );
                assert!(!said.contains("blob"), "{said}");
            }
            (kind, result) => panic!("{kind:?}: unexpected {result:?}"),
        }
    }
}

// stop and uninstall over the scripted SCM ----------------------------------------------------------------------------

/// The pid of a process held as a number, which is all a stop's error asks of one.
#[cfg(windows)]
impl crate::backend::scm::kill::HeldProcess for u32 {
    fn pid(&self) -> u32 {
        *self
    }
}

/// The answers `runs_a_shim` gives for a service that runs a shim, one known not to, and one that is
/// not known either way.
#[cfg(windows)]
fn answers() -> [(&'static str, crate::backend::scm::manager::ShimAnswer); 3] {
    use crate::backend::scm::manager::shim_answer;
    use crate::backend::scm::test_support::blob_of;

    let corrupt = std::sync::Arc::new(crate::error::Error::blob("corrupt"));
    [
        ("a shim", shim_answer(Ok(&blob_of(Protocol::Plain)), || None)),
        ("not a shim", shim_answer(Ok(&blob_of(Protocol::Native)), || None)),
        ("unknown", shim_answer(Err(&corrupt), || None)),
    ]
}

/// A `(0, 1003)` record is judged for a service that runs a shim and for one not known not to, and left
/// alone for one known not to: its own `(0, 1003)` is not the shim's.
#[cfg(windows)]
#[skuld::test]
fn a_stop_judges_the_incomplete_stop_record_of_every_service_not_known_to_run_no_shim() {
    use crate::backend::scm::manager::stop_on;
    use crate::spec::Id;

    let id = Id::try_from("frpc").unwrap();
    for (what, answer) in answers() {
        let mut fake = incomplete(FakeScm::new([Some(Observed::Stopped)]));

        let result = stop_on(
            &mut fake,
            &id,
            Budget::Unbounded,
            unbounded(),
            &answer,
            |_| Ok(HoldOutcome::<u32>::NoProcess),
            no_end,
        );

        match (what, result) {
            ("not a shim", Ok(())) => {}
            ("not a shim", Err(e)) => panic!("a service known not to run a shim was judged: {}", e.report()),
            (_, Err(e)) => assert!(
                e.report().to_string().contains("(SCM recorded (0, 1003))"),
                "{what}: {}",
                e.report()
            ),
            (_, Ok(())) => panic!("{what}: an incomplete stop was a stop"),
        }
    }
}

/// A stop that does not wait holds nothing and reads no record: it sends the STOP and returns.
#[cfg(windows)]
#[skuld::test]
fn a_stop_that_does_not_wait_holds_nothing() {
    use crate::backend::scm::manager::stop_on;
    use crate::spec::Id;

    let [(_, answer), ..] = answers();
    let mut fake = incomplete(FakeScm::new([]));
    let holds = std::cell::Cell::new(0);

    stop_on(
        &mut fake,
        &Id::try_from("frpc").unwrap(),
        Budget::Immediate,
        spent(),
        &answer,
        |_| {
            holds.set(holds.get() + 1);
            Ok(HoldOutcome::<u32>::NoProcess)
        },
        no_end,
    )
    .unwrap();

    assert_eq!(holds.get(), 0, "a stop that does not wait holds no process");
    assert_eq!(fake.log, vec!["control_stop"]);
}

/// A held process that outlasts the stop's budget is the process-wait timeout, naming the pid it held.
#[cfg(windows)]
#[skuld::test]
fn a_held_process_that_outlasts_the_stop_is_a_wait_timeout_naming_its_pid() {
    use crate::backend::scm::manager::stop_on;
    use crate::error::Error;
    use crate::spec::Id;

    let [(_, answer), ..] = answers();
    let budget = Budget::Bounded(std::time::Duration::from_secs(3600));
    let mut fake = FakeScm::new([Some(Observed::Stopped)]);

    let err = stop_on(
        &mut fake,
        &Id::try_from("frpc").unwrap(),
        budget,
        spent(),
        &answer,
        |_| Ok(HoldOutcome::Held(7u32)),
        ending(|_| Ok(()), |_, _, _| Ok(Waited::Expired)),
    )
    .unwrap_err();

    assert!(matches!(err, Error::ProcessWaitTimeout { pid: 7, .. }), "{err:?}");
}

/// A held process whose wait failed after its terminate failed leaves `stop` the wait's OS code, and
/// says that terminating it failed too.
#[cfg(windows)]
#[skuld::test]
fn a_failed_wait_for_the_held_process_is_a_stop_error_with_the_waits_code_and_the_failed_terminate() {
    use crate::backend::scm::manager::stop_on;
    use crate::spec::Id;

    let [(_, answer), ..] = answers();
    let mut fake = FakeScm::new([Some(Observed::Stopped)]);

    let err = stop_on(
        &mut fake,
        &Id::try_from("frpc").unwrap(),
        Budget::Unbounded,
        unbounded(),
        &answer,
        |_| Ok(HoldOutcome::Held(7u32)),
        ending(terminate_fails, |_, _, _| Err(io::Error::from_raw_os_error(6))),
    )
    .unwrap_err();

    assert_eq!(err.raw_os_error(), Some(6), "{}", err.report());
    let said = err.report().to_string();
    assert!(
        said.contains("terminating it failed") && said.contains("os error 6"),
        "{said}"
    );
}

/// The service an uninstall disabled, with this start type before.
#[cfg(windows)]
const DISABLED_BY_US: crate::backend::scm::manager::Undeleted = crate::backend::scm::manager::Undeleted::Disabled {
    previous: Some(windows_service::service::ServiceStartType::AutoStart),
};

/// What an uninstall found of a service that was `marked` for deletion or not, with `previous` as its start type.
#[cfg(windows)]
fn found(
    marked: bool,
    previous: Option<windows_service::service::ServiceStartType>,
) -> crate::backend::scm::manager::Undeleted {
    use crate::backend::scm::manager::Undeleted;

    match marked {
        true => Undeleted::MarkedBefore,
        false => Undeleted::Disabled { previous },
    }
}

/// The mark an uninstall reads for a failure, when there is none to tell.
#[cfg(windows)]
fn mark_not_read() -> crate::error::Result<bool> {
    panic!("the mark was read")
}

/// An uninstall whose stop SCM confirmed with the shim's incomplete-stop record ends the process it held
/// before it fails, and fails saying the service was left stopped, disabled and not deleted.
#[cfg(windows)]
#[skuld::test]
fn an_uninstall_over_an_incomplete_stop_ends_the_held_process_before_failing() {
    use crate::backend::scm::manager::uninstall_stop_on;
    use crate::spec::Id;

    let [(_, answer), ..] = answers();
    let mut fake = incomplete(
        FakeScm::new([Some(Observed::Running), Some(Observed::Stopped)])
            .starting_in(QueriedState::StartPending)
            .stop_replies([StopReply::Ok]),
    );
    let ended = std::cell::RefCell::new(vec![]);

    let err = uninstall_stop_on(
        &mut fake,
        &Id::try_from("frpc").unwrap(),
        &answer,
        DISABLED_BY_US,
        || Ok(false),
        Some(|| Ok(HoldOutcome::Held(7u32))),
        |process| {
            ended.borrow_mut().push(process);
            Ok(EndProcessOutcome::Exited)
        },
    )
    .expect_err("an incomplete stop fails the uninstall");

    assert_eq!(*ended.borrow(), vec![7]);
    let said = err.report().to_string();
    assert!(said.contains("may still be running"), "{said}");
    assert!(said.contains("was not deleted and is now disabled"), "{said}");
}

/// An uninstall holds a process only when it is told to, once before its STOP, and judges the record by
/// the same answer as `stop`: a service known not to run a shim finishes its stop whatever it recorded.
#[cfg(windows)]
#[skuld::test]
fn an_uninstall_holds_only_when_told_to_and_judges_only_what_may_be_a_shim() {
    use crate::backend::scm::manager::uninstall_stop_on;
    use crate::spec::Id;

    let id = Id::try_from("frpc").unwrap();
    let stop = || {
        incomplete(
            FakeScm::new([Some(Observed::Running), Some(Observed::Stopped)])
                .starting_in(QueriedState::StartPending)
                .stop_replies([StopReply::Ok]),
        )
    };
    for (what, answer) in answers() {
        let result = uninstall_stop_on(
            &mut stop(),
            &id,
            &answer,
            DISABLED_BY_US,
            || Ok(false),
            None::<fn() -> crate::error::Result<HoldOutcome<u32>>>,
            no_end_of,
        );

        match (what, result) {
            ("not a shim", Ok(HoldOutcome::NoProcess)) => {}
            ("not a shim", other) => panic!(
                "a service known not to run a shim was judged or held: {:?}",
                other.err()
            ),
            (_, Err(_)) => {}
            (_, Ok(_)) => panic!("{what}: an incomplete stop was a stop"),
        }

        let holds = std::cell::Cell::new(0);
        let held = uninstall_stop_on(
            &mut stop(),
            &id,
            &answer,
            DISABLED_BY_US,
            || Ok(false),
            Some(|| {
                holds.set(holds.get() + 1);
                Ok(HoldOutcome::Held(7u32))
            }),
            |_| Ok(EndProcessOutcome::Exited),
        );

        assert_eq!(holds.get(), 1, "{what}: held once, before the STOP");
        if what == "not a shim" {
            assert!(matches!(held, Ok(HoldOutcome::Held(7))), "{what}: {:?}", held.err());
        }
    }
}

/// A STOP refused with 1061 is sent again after another hold. The process an uninstall waits for, and ends if it
/// recorded an incomplete stop, is the last one held: a later hold that finds none, as the service can have
/// stopped by then, or that is refused, takes nothing away. A refusal is told only while nothing is held.
#[cfg(windows)]
#[skuld::test]
fn an_uninstall_replaces_the_process_it_held_only_with_another_it_holds() {
    use crate::backend::scm::manager::uninstall_stop_on;
    use crate::spec::Id;

    type Hold = HoldOutcome<u32>;
    type Kept = fn(&Hold) -> bool;
    let refused = || Hold::Refused(io::Error::from_raw_os_error(5));
    let rows: [(&str, Hold, Hold, Kept); 5] = [
        ("held, then none", Hold::Held(7), Hold::NoProcess, |h| {
            matches!(h, Hold::Held(7))
        }),
        ("held, then refused", Hold::Held(7), refused(), |h| {
            matches!(h, Hold::Held(7))
        }),
        ("held, then another", Hold::Held(7), Hold::Held(8), |h| {
            matches!(h, Hold::Held(8))
        }),
        ("refused, then held", refused(), Hold::Held(8), |h| {
            matches!(h, Hold::Held(8))
        }),
        ("refused, then none", refused(), Hold::NoProcess, |h| {
            matches!(h, Hold::Refused(_))
        }),
    ];
    let [(_, answer), ..] = answers();
    for (what, first, later, kept) in rows {
        // A hold finds no process once the service has stopped, and then so does the STOP after it.
        let mut fake = if matches!(later, Hold::NoProcess) {
            FakeScm::new([]).stop_replies([StopReply::Os(CANNOT_ACCEPT_CTRL), StopReply::NotActive])
        } else {
            FakeScm::new([Some(Observed::Stopped)]).stop_replies([StopReply::Os(CANNOT_ACCEPT_CTRL), StopReply::Ok])
        }
        .starting_in(QueriedState::Running);
        let mut holds = VecDeque::from([first, later]);

        let held = uninstall_stop_on(
            &mut fake,
            &Id::try_from("frpc").unwrap(),
            &answer,
            DISABLED_BY_US,
            mark_not_read,
            Some(|| Ok(holds.pop_front().expect("held once before each STOP"))),
            no_end_of,
        );

        assert!(held.as_ref().is_ok_and(kept), "{what}: {held:?}");
        assert!(holds.is_empty(), "{what}: the second STOP was sent without a hold");
    }
}

/// `Leave` reads the state once and registers, sends and waits for nothing. It leaves a run in any state but `STOPPED`,
/// and ignores a stopped service's record, marked before or not. `Stop` stops the run, and refuses to go on over a
/// record of an incomplete stop.
#[cfg(windows)]
#[skuld::test]
fn only_a_no_stop_uninstall_of_a_service_that_has_not_stopped_leaves_its_run() {
    use crate::backend::scm::manager::{Uninstalled, uninstall_run_on, uninstall_stop_on};
    use crate::manager::RunInFlight;

    let uninstall = |fake: &mut FakeScm, marked, in_flight| {
        let [(_, answer), ..] = answers();
        uninstall_run_on(fake, &id(), found(marked, None), in_flight, |fake| {
            uninstall_stop_on(
                fake,
                &id(),
                &answer,
                found(marked, None),
                || Ok(marked),
                None::<fn() -> crate::error::Result<HoldOutcome<u32>>>,
                no_end_of,
            )
        })
    };
    let states = [
        (QueriedState::Stopped, false),
        (QueriedState::StartPending, true),
        (QueriedState::StopPending, true),
        (QueriedState::Running, true),
        (QueriedState::ContinuePending, true),
        (QueriedState::PausePending, true),
        (QueriedState::Paused, true),
    ];
    for marked in [false, true] {
        for (state, left) in states {
            let cell = format!("{state:?}, marked {marked}");
            let mut fake = incomplete(FakeScm::new([])).starting_in(state);

            let uninstalled = uninstall(&mut fake, marked, RunInFlight::Leave)
                .unwrap_or_else(|e| panic!("{cell}: `--no-stop` was refused: {}", e.report()));

            match uninstalled {
                Uninstalled::Left => assert!(left, "{cell}: a stopped service has no run to leave"),
                Uninstalled::Deleted { process } => {
                    assert!(!left, "{cell}: the run is to be left");
                    assert!(matches!(process, HoldOutcome::NoProcess), "{cell}: {process:?}");
                }
            }
            assert_eq!(fake.log, ["query_status"], "{cell}");
        }

        let mut stopped = incomplete(FakeScm::new([])).starting_in(QueriedState::Stopped);
        let refused = uninstall(&mut stopped, marked, RunInFlight::Stop)
            .expect_err("a plain uninstall over an incomplete stop")
            .report()
            .to_string();
        assert!(refused.contains("may still be running"), "marked {marked}: {refused}");

        let mut running = FakeScm::new([Some(Observed::Stopped)])
            .starting_in(QueriedState::Running)
            .stop_replies([StopReply::Ok]);
        let stopped = uninstall(&mut running, marked, RunInFlight::Stop);
        assert!(
            matches!(stopped, Ok(Uninstalled::Deleted { .. })),
            "marked {marked}: {stopped:?}"
        );
        assert_eq!(running.stop_count(), 1, "marked {marked}: {:?}", running.log);
    }
}

/// Under `Leave`, a state that cannot be read fails with what the disable did, says nothing of a stop, and keeps the flag
/// in the retry. Nothing is sent or waited for.
#[cfg(windows)]
#[skuld::test]
fn a_no_stop_uninstall_that_cannot_read_the_state_says_how_the_service_was_left() {
    use crate::backend::scm::manager::uninstall_run_on;
    use crate::manager::RunInFlight;
    use windows_service::service::ServiceStartType;

    fn stop_nothing(_: &mut FakeScm) -> crate::error::Result<HoldOutcome<u32>> {
        panic!("`--no-stop` stops the run")
    }

    let disabled = "`frpc` was not deleted and is now disabled, so `goetia daemon start frpc` fails. Its start type was \
                    automatic";
    let marked_before = "`frpc` was already marked for deletion, so `uninstall` did not disable or delete it. It is \
                         removed once it stops and its last handle closes";
    for (marked, text) in [(false, disabled), (true, marked_before)] {
        let mut fake = FakeScm::new([]).failing_query_status(5);
        let found = found(marked, Some(ServiceStartType::AutoStart));

        let error = uninstall_run_on(&mut fake, &id(), found, RunInFlight::Leave, stop_nothing)
            .expect_err("the state could not be read");

        assert_eq!(error.raw_os_error(), Some(5), "marked {marked}");
        let said = error.report().to_string();
        assert!(
            said.starts_with(&format!("{text}: failed to query status for `frpc`: ")),
            "marked {marked}: {said}"
        );
        assert!(
            said.contains("Run `goetia daemon uninstall --no-stop frpc` again"),
            "marked {marked}: {said}"
        );
        assert_eq!(fake.log, ["query_status"], "marked {marked}");
    }
}

/// The program an uninstall stops can mark the service for deletion while the uninstall waits for it. A failure then
/// tells of the mark as it is at the failure, and not that the service was not deleted, that it can be started again, or
/// that someone had marked it before.
#[cfg(windows)]
#[skuld::test]
fn a_service_marked_during_the_wait_is_told_as_disabled_and_marked() {
    use crate::backend::scm::manager::uninstall_stop_on;

    let incomplete_stop = || {
        incomplete(FakeScm::new([Some(Observed::Stopped)]))
            .starting_in(QueriedState::Running)
            .stop_replies([StopReply::Ok])
    };
    let refused_stop = || {
        FakeScm::new([])
            .starting_in(QueriedState::Running)
            .stop_replies([StopReply::Os(INVALID_SERVICE_CONTROL)])
            .withdrawing_stop_once_refused()
    };
    let refused_hold = || FakeScm::new([]).starting_in(QueriedState::Running);
    let told = "`frpc` is now disabled, and was marked for deletion while `uninstall` ran. It is removed once";
    // The service, whether the hold fails, what follows `told`, and the hint that ends the report.
    let rows: [(&str, FakeScm, bool, &str, Option<&str>); 3] = [
        (
            "an incomplete stop",
            incomplete_stop(),
            false,
            "its last handle closes: ",
            None,
        ),
        (
            "a refused STOP",
            refused_stop(),
            false,
            "it stops and its last handle closes: ",
            Some("If the service does not accept STOP, run `goetia daemon kill frpc`"),
        ),
        (
            "a failed hold",
            refused_hold(),
            true,
            "it stops and its last handle closes. No STOP was sent. ",
            Some("Run `goetia daemon uninstall frpc` again. If it fails the same way, run `sc.exe stop frpc` first"),
        ),
    ];
    let [(_, answer), ..] = answers();
    for (what, mut fake, hold_fails, goes, hint) in rows {
        // Set right before the STOP, so a mark read any earlier is not there yet.
        let marked = std::cell::Cell::new(false);

        let said = uninstall_stop_on(
            &mut fake,
            &id(),
            &answer,
            DISABLED_BY_US,
            || Ok(marked.get()),
            Some(|| -> crate::error::Result<HoldOutcome<u32>> {
                marked.set(true);
                match hold_fails {
                    true => Err(crate::error::Error::blob("held badly")),
                    false => Ok(HoldOutcome::NoProcess),
                }
            }),
            no_end_of,
        )
        .expect_err(what)
        .report()
        .to_string();

        assert!(said.starts_with(&format!("{told} {goes}")), "{what}: {said}");
        assert!(!said.contains("To keep the service"), "{what}: {said}");
        match hint {
            Some(hint) => assert!(said.ends_with(hint), "{what}: {said}"),
            None => assert!(!said.contains("--no-stop"), "{what}: {said}"),
        }
    }
}

/// A mark that cannot be read at the failure leaves what the disable found.
#[cfg(windows)]
#[skuld::test]
fn a_failed_uninstall_that_cannot_read_the_mark_tells_what_the_disable_found() {
    use crate::backend::scm::manager::uninstall_stop_on;

    let [(_, answer), ..] = answers();
    let mut fake = incomplete(FakeScm::new([])).starting_in(QueriedState::Stopped);

    let said = uninstall_stop_on(
        &mut fake,
        &id(),
        &answer,
        DISABLED_BY_US,
        || Err(crate::error::Error::blob("unreadable")),
        None::<fn() -> crate::error::Result<HoldOutcome<u32>>>,
        no_end_of,
    )
    .expect_err("an incomplete stop")
    .report()
    .to_string();

    assert!(
        said.starts_with("`frpc` was not deleted and is now disabled") && !said.contains("unreadable"),
        "{said}"
    );
}

/// A failed hold is goetia's own doing, never the service's refusal of STOP: one sentence says so, marked or not, and says what goetia knows of the STOP.
#[cfg(windows)]
#[skuld::test]
fn an_uninstall_whose_hold_failed_says_what_is_known_of_the_stop_marked_or_not() {
    use crate::backend::scm::manager::uninstall_stop_on;
    use crate::spec::Id;
    use windows_service::service::ServiceStartType;

    /// What led to the hold that fails.
    #[derive(Clone, Copy, Debug)]
    enum Lead {
        /// The hold before the first STOP.
        FirstStop,
        /// A STOP refused with 1061, then the hold before it is sent again.
        Refused1061,
        /// A STOP refused with 1052, which was not delivered, then the hold before it is sent again.
        Refused1052,
        /// A 1061 and then a 1052, then the hold before a third STOP: the 1061's STOP may still have been delivered.
        Refused1061Then1052,
        /// A service found `STOP_PENDING` and held, then seen `RUNNING`: the hold before a STOP that was never sent.
        StopPendingThenRunning,
        /// The hold of a service found `STOP_PENDING`.
        StopPending,
    }

    // The lead, the hold that fails, the STOPs sent by then, and what the failure says of a STOP.
    let leads = [
        (Lead::FirstStop, 1, 0, StopSent::None),
        (Lead::Refused1061, 2, 1, StopSent::Maybe),
        (Lead::Refused1052, 2, 1, StopSent::None),
        (Lead::Refused1061Then1052, 3, 2, StopSent::Maybe),
        (Lead::StopPendingThenRunning, 2, 0, StopSent::None),
        (Lead::StopPending, 1, 0, StopSent::UnderWay),
    ];
    let scm_for = |lead: Lead| match lead {
        Lead::FirstStop => FakeScm::new([Some(Observed::Running)]).starting_in(QueriedState::StartPending),
        Lead::Refused1061 => FakeScm::new([Some(Observed::Running)])
            .starting_in(QueriedState::StartPending)
            .stop_replies([StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL)]),
        Lead::Refused1052 => FakeScm::new([Some(Observed::Running)])
            .starting_in(QueriedState::StartPending)
            .stop_replies([StopReply::Os(ERROR_INVALID_SERVICE_CONTROL)]),
        Lead::Refused1061Then1052 => FakeScm::new([Some(Observed::Running)])
            .starting_in(QueriedState::StartPending)
            .stop_replies([
                StopReply::Os(ERROR_SERVICE_CANNOT_ACCEPT_CTRL),
                StopReply::Os(ERROR_INVALID_SERVICE_CONTROL),
            ]),
        Lead::StopPendingThenRunning => FakeScm::new([Some(Observed::Running)]).starting_in(QueriedState::StopPending),
        Lead::StopPending => FakeScm::new([Some(Observed::Stopped)]).starting_in(QueriedState::StopPending),
    };

    let [(_, answer), ..] = answers();
    let marked_left = "`frpc` was already marked for deletion, so `uninstall` did not disable or \
                       delete it. It is removed once it stops and its last handle closes";
    let retry = "Run `goetia daemon uninstall frpc` again. If it fails the same way, run `sc.exe stop frpc` first";
    let wait_then_retry = "Wait until the service has stopped, then run `goetia daemon uninstall frpc` again";
    let not_deleted = "`frpc` was not deleted and is now disabled, so `goetia daemon start frpc` fails";
    let auto = ". Its start type was automatic";
    let restore = ". To keep the service, run `goetia daemon enable frpc` to set its start type again";
    for (lead, fails_on, stops, stop) in leads {
        let (sent, remedy) = match stop {
            StopSent::None => ("No STOP was sent", retry),
            StopSent::Maybe => (
                "A STOP was sent and refused, and may have been delivered. None was sent after it",
                retry,
            ),
            StopSent::UnderWay => ("The service was already stopping, so no STOP was sent", wait_then_retry),
        };
        for (marked, previous) in [(false, Some(ServiceStartType::AutoStart)), (false, None), (true, None)] {
            let holds = std::cell::Cell::new(0);
            let mut fake = scm_for(lead);

            let err = uninstall_stop_on(
                &mut fake,
                &Id::try_from("frpc").unwrap(),
                &answer,
                found(marked, previous),
                || Ok(marked),
                Some(|| -> crate::error::Result<HoldOutcome<u32>> {
                    holds.set(holds.get() + 1);
                    if holds.get() == fails_on {
                        Err(crate::error::Error::blob("held badly"))
                    } else {
                        Ok(HoldOutcome::Held(7))
                    }
                }),
                no_end_of,
            )
            .expect_err("the hold failed");

            let cell = format!("{lead:?}, marked {marked}, previous {previous:?}: {:?}", fake.log);
            assert_eq!(holds.get(), fails_on, "{cell}");
            assert_eq!(fake.stop_count(), stops, "{cell}");
            let (left, restore) = match (marked, previous) {
                (true, _) => (marked_left.to_string(), ""),
                (false, Some(_)) => (format!("{not_deleted}{auto}"), restore),
                (false, None) => (not_deleted.to_string(), ""),
            };
            assert_eq!(
                err.report().to_string(),
                format!(
                    "{left}. {sent}. The service's process could not be held to wait for its exit: goetia's metadata \
                     cannot be used: held badly. {remedy}{restore}"
                ),
                "{cell}"
            );
        }
    }
}

/// A service that took hold of once and then refuses STOP and no longer accepts it fails an uninstall
/// with the service's own cause, and does not end the process it held. Someone else's marking is said,
/// with the kill hint, and is not goetia's own failure; an unmarked service is told disabled and not
/// deleted.
#[cfg(windows)]
#[skuld::test]
fn an_uninstall_over_a_service_that_stops_accepting_stop_is_a_stop_failure_whether_or_not_it_was_marked() {
    use crate::backend::scm::manager::uninstall_stop_on;
    use crate::spec::Id;

    let [(_, answer), ..] = answers();
    for marked in [false, true] {
        for held in [true, false] {
            let cell = format!("marked {marked}, held {held}");
            let holds = std::cell::Cell::new(0);
            let mut fake = FakeScm::new([Some(Observed::Running)])
                .starting_in(QueriedState::StartPending)
                .stop_replies([StopReply::Os(INVALID_SERVICE_CONTROL)])
                .withdrawing_stop_once_refused();

            let err = uninstall_stop_on(
                &mut fake,
                &Id::try_from("frpc").unwrap(),
                &answer,
                found(marked, None),
                || Ok(marked),
                held.then_some(|| -> crate::error::Result<HoldOutcome<u32>> {
                    holds.set(holds.get() + 1);
                    Ok(HoldOutcome::Held(7))
                }),
                no_end_of,
            )
            .expect_err("a service that does not accept STOP is not stopped");

            assert_eq!(fake.stop_count(), 1, "{cell}: {:?}", fake.log);
            assert_eq!(
                holds.get(),
                usize::from(held),
                "{cell}: the hold runs once, before the STOP"
            );
            let said = err.report().to_string();
            assert!(said.contains("does not accept STOP"), "{cell}: {said}");
            assert!(said.contains("goetia daemon kill frpc"), "{cell}: {said}");
            assert!(
                !said.contains("goetia's own"),
                "the failure is the service's: {cell}: {said}"
            );
            assert_eq!(said.contains("already marked for deletion"), marked, "{cell}: {said}");
            assert_eq!(said.contains("is now disabled"), !marked, "{cell}: {said}");
        }
    }
}

// the incomplete stop's wording ---------------------------------------------------------------------------------------

/// A failed stop and a failed start over the shim's incomplete-stop record say the same: what it means and what SCM
/// recorded.
#[cfg(windows)]
#[skuld::test]
fn a_stop_and_a_start_say_the_same_of_an_incomplete_stop() {
    use crate::backend::scm::manager::{shim_answer, start_on};
    use crate::backend::scm::test_support::blob_of;
    use crate::spec::Id;

    let mut fake = incomplete(FakeScm::new([Some(Observed::Stopped)]));
    let stop = stop_and_await_exit(
        &mut fake,
        &id(),
        unbounded(),
        &mut HoldOutcome::<u32>::NoProcess,
        true,
        no_end,
    )
    .unwrap_err()
    .to_string();

    let answer = shim_answer(Ok(&blob_of(Protocol::Plain)), || None);
    let mut fake = FakeScm::new([Some(Observed::Stopped)]).stopped_after(Reported::incomplete_stop());
    let start = start_on(
        &mut fake,
        &Id::try_from("frpc").unwrap(),
        Budget::Unbounded,
        unbounded(),
        &answer,
    )
    .unwrap_err()
    .report()
    .to_string();

    for said in [stop, start] {
        assert!(said.contains(INCOMPLETE_STOP), "{said}");
        assert!(!said.contains("if the service runs a shim"), "{said}");
    }
}
