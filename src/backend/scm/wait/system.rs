//! The real SCM-backed [`ScmActor`](super::ScmActor). Raw `windows-sys`
//! FFI is sanctioned here: the alertable `SleepEx(INFINITE, TRUE)` wait
//! is a kernel rendezvous for an SCM-delivered APC, not a timeout-poll,
//! and `NotifyServiceStatusChangeW` has no `windows-service` wrapper.

use std::ffi::c_void;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use windows_service::service::{Service, ServiceAccess, ServiceState};
use windows_service::service_manager::{ServiceManager as WinServiceManager, ServiceManagerAccess};
use windows_sys::Win32::Foundation::{ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_NOT_ACTIVE, WAIT_IO_COMPLETION};
use windows_sys::Win32::System::Services::{
    ControlService, NotifyServiceStatusChangeW, QueryServiceStatus, SERVICE_CONTINUE_PENDING, SERVICE_CONTROL_STOP,
    SERVICE_NOTIFY, SERVICE_NOTIFY_2W, SERVICE_NOTIFY_CONTINUE_PENDING, SERVICE_NOTIFY_PAUSE_PENDING,
    SERVICE_NOTIFY_PAUSED, SERVICE_NOTIFY_RUNNING, SERVICE_NOTIFY_START_PENDING, SERVICE_NOTIFY_STATUS_CHANGE,
    SERVICE_NOTIFY_STOP_PENDING, SERVICE_NOTIFY_STOPPED, SERVICE_PAUSE_PENDING, SERVICE_PAUSED, SERVICE_RUNNING,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STOP_PENDING, SERVICE_STOPPED,
};
use windows_sys::Win32::System::Threading::{INFINITE, SleepEx};

use crate::backend::scm::exit_status::RecordedExit;
use crate::backend::scm::win32::winapi_io;

use super::{
    Armed, Cancelled, Deadline, Observed, QueriedState, QueriedStatus, Registration, SERVICE_ACCEPT_STOP, StartReply,
    WantState,
};

/// Receives the callback-reported current state across the `SleepEx`
/// wait. Heap-pinned (its address is handed to the SCM as `pContext`).
/// Atomics: the APC writes these from the kernel's callback context, so
/// the awaiting loop must not treat them as loop-invariant.
struct LastStatus {
    current_state: AtomicU32,
    exit_win32: AtomicU32,
    exit_specific: AtomicU32,
    wait_hint: AtomicU32,
    controls_accepted: AtomicU32,
    /// The `dwNotificationStatus` of the delivery: 0, or the error SCM delivered it with, in which
    /// case the other fields are not its status.
    notification_status: AtomicU32,
    fired: AtomicBool,
}

/// `NotifyServiceStatusChangeW` delivers the new status via an APC into
/// this callback. The SCM hands back the `SERVICE_NOTIFY_2W` buffer as
/// `pparameter`; we read its `pContext` (our `*mut LastStatus`) and copy
/// out the current state. Runs on the thread that issued the alertable
/// wait.
///
/// Neither pointer can be null while the registration discipline holds, so
/// a null one is a broken invariant and not a case to absorb: returning on
/// it silently leaves `fired` unset, and what the wait does then is the
/// budget's to decide. Bounded, it lapses into a `Waited::Expired` that
/// `budget::timed_out` reports as the service having failed to confirm —
/// blaming the service for goetia's own plumbing. Unbounded (uninstall's
/// stop, `--no-timeout`) there is no expiry to lapse into:
/// `remaining_millis_capped` stays `None` and `SleepEx` returns
/// `WAIT_IO_COMPLETION`, so `wait_callback` takes neither of its exits, and
/// the registration is one-shot, re-armed only after `fired` — the wait
/// blocks forever, reporting nothing. The `debug_assert!`s trap both where
/// a test can see it, and matter most for the second, whose release build
/// has no other symptom at all; the returns still stand, because this runs
/// in an APC and an `extern "system"` panic aborts the process rather than
/// unwinding out of it.
unsafe extern "system" fn notify_callback(pparameter: *const c_void) {
    let buf = pparameter as *const SERVICE_NOTIFY_2W;
    debug_assert!(!buf.is_null(), "SCM notify callback: pparameter was null");
    if buf.is_null() {
        return;
    }
    // SAFETY: the SCM passes back the exact buffer registered in `arm`,
    // whose `pContext` is the live `*mut LastStatus` pinned for the wait.
    let slot = unsafe { (*buf).pContext as *mut LastStatus };
    debug_assert!(!slot.is_null(), "SCM notify callback: pContext was null");
    if slot.is_null() {
        return;
    }
    // A delivery with an error status carries no valid `ServiceStatus`: it reports the error alone.
    let notification_status = unsafe { (*buf).dwNotificationStatus };
    if notification_status != 0 {
        unsafe {
            (*slot)
                .notification_status
                .store(notification_status, Ordering::Release);
            (*slot).fired.store(true, Ordering::Release);
        }
        return;
    }
    let status = unsafe { &(*buf).ServiceStatus };
    let state = status.dwCurrentState;
    unsafe {
        (*slot).notification_status.store(0, Ordering::Release);
        (*slot).exit_win32.store(status.dwWin32ExitCode, Ordering::Release);
        (*slot)
            .exit_specific
            .store(status.dwServiceSpecificExitCode, Ordering::Release);
        (*slot).wait_hint.store(status.dwWaitHint, Ordering::Release);
        (*slot)
            .controls_accepted
            .store(status.dwControlsAccepted, Ordering::Release);
        (*slot).current_state.store(state, Ordering::Release);
        (*slot).fired.store(true, Ordering::Release);
    }
}

/// What the delivery `notify_callback` stored in `status` reported.
fn observed(status: &LastStatus) -> Observed {
    let failed = status.notification_status.load(Ordering::Acquire);
    if failed != 0 {
        return Observed::Failed(failed);
    }
    let state = status.current_state.load(Ordering::Acquire);
    if state == SERVICE_RUNNING {
        Observed::Running
    } else if state == SERVICE_PAUSED {
        Observed::Paused
    } else if state == SERVICE_STOPPED {
        Observed::Stopped
    } else {
        Observed::Pending
    }
}

/// The `NotifyServiceStatusChangeW` mask for `want`: the bits of [`WantState::states`].
fn want_to_mask(want: WantState) -> SERVICE_NOTIFY {
    want.states().iter().fold(0, |mask, state| mask | notify_bit(*state))
}

/// The mask bit of one state. One arm per variant and no `_` catch-all, like [`queried_state`].
fn notify_bit(state: QueriedState) -> SERVICE_NOTIFY {
    match state {
        QueriedState::Stopped => SERVICE_NOTIFY_STOPPED,
        QueriedState::StartPending => SERVICE_NOTIFY_START_PENDING,
        QueriedState::StopPending => SERVICE_NOTIFY_STOP_PENDING,
        QueriedState::Running => SERVICE_NOTIFY_RUNNING,
        QueriedState::ContinuePending => SERVICE_NOTIFY_CONTINUE_PENDING,
        QueriedState::PausePending => SERVICE_NOTIFY_PAUSE_PENDING,
        QueriedState::Paused => SERVICE_NOTIFY_PAUSED,
    }
}

/// `windows-service`'s state onto the ungated [`QueriedState`]. One arm
/// per variant and no `_` catch-all, so a variant added upstream is a
/// compile error here rather than a silent remap — only CI can execute
/// this, so it is written to be checkable by eye.
fn queried_state(state: ServiceState) -> QueriedState {
    match state {
        ServiceState::Stopped => QueriedState::Stopped,
        ServiceState::StartPending => QueriedState::StartPending,
        ServiceState::StopPending => QueriedState::StopPending,
        ServiceState::Running => QueriedState::Running,
        ServiceState::ContinuePending => QueriedState::ContinuePending,
        ServiceState::PausePending => QueriedState::PausePending,
        ServiceState::Paused => QueriedState::Paused,
    }
}

/// The state a raw `dwCurrentState` names. `windows-service` parses it too, but keeps that private,
/// and its `ServiceStatus` cannot hold the exit record this module reads. One arm per state; any other
/// value is an error rather than a guess.
fn queried_state_of_raw(raw: u32) -> io::Result<QueriedState> {
    match raw {
        SERVICE_STOPPED => Ok(QueriedState::Stopped),
        SERVICE_START_PENDING => Ok(QueriedState::StartPending),
        SERVICE_STOP_PENDING => Ok(QueriedState::StopPending),
        SERVICE_RUNNING => Ok(QueriedState::Running),
        SERVICE_CONTINUE_PENDING => Ok(QueriedState::ContinuePending),
        SERVICE_PAUSE_PENDING => Ok(QueriedState::PausePending),
        SERVICE_PAUSED => Ok(QueriedState::Paused),
        other => Err(io::Error::other(format!(
            "SCM reported an unknown service state {other}"
        ))),
    }
}

/// Owns both its `WinServiceManager` (SCM) connection and its per-service
/// [`Service`] handle (each `Drop` closes its own `SC_HANDLE`), plus the
/// notify buffer. The `LastStatus` slot and the `SERVICE_NOTIFY_2W`
/// buffer are heap-pinned (`Box`) so their addresses stay stable across
/// `arm` -> `SleepEx` -> callback. Both handles are `Option`s so
/// `Self::close_and_drain` can close them *before* it drains — see
/// there for why that order is the whole point.
///
/// Owning the SCM connection (rather than borrowing the caller's) is what
/// makes `NotifyRegistrar::reopen` able to follow `NotifyServiceStatusChangeW`'s
/// documented `ERROR_SERVICE_NOTIFY_CLIENT_LAGGING` remedy exactly: "close
/// the handle to the SCM, open a new handle, and call this function
/// again" — the lag condition is tracked against the SCM connection, not
/// the per-service handle alone.
pub struct SystemScmActor {
    scm: Option<WinServiceManager>,
    name: String,
    service: Option<Service>,
    status: Box<LastStatus>,
    notify: Box<SERVICE_NOTIFY_2W>,
    /// The state most recently awaited, for `want_to_mask`.
    awaiting: WantState,
    /// Whether the most recent `arm()` succeeded and has not yet been
    /// drained by `wait_callback`. See [`Self::close_and_drain`].
    registration_outstanding: bool,
}

impl SystemScmActor {
    /// Open `name` with `QUERY_STATUS | STOP | START` — everything both
    /// `stop_via_notify` and `start_via_notify` need,
    /// so one actor serves either wait without reopening.
    pub fn open(name: &str) -> io::Result<Self> {
        let scm = open_scm()?;
        let service = open_handle(&scm, name)?;
        Ok(Self {
            scm: Some(scm),
            name: name.to_string(),
            service: Some(service),
            status: Box::new(LastStatus {
                current_state: AtomicU32::new(0),
                exit_win32: AtomicU32::new(0),
                exit_specific: AtomicU32::new(0),
                wait_hint: AtomicU32::new(0),
                controls_accepted: AtomicU32::new(0),
                notification_status: AtomicU32::new(0),
                fired: AtomicBool::new(false),
            }),
            notify: Box::default(),
            awaiting: WantState::Stopped,
            registration_outstanding: false,
        })
    }

    /// The open service handle, or an error once this actor has gone
    /// inert: an expired wait closes both handles there and then (see
    /// [`Self::close_and_drain`]), so a later call reports that instead
    /// of panicking on a `None`.
    fn service(&self) -> io::Result<&Service> {
        self.service.as_ref().ok_or_else(|| {
            io::Error::other("the SCM handles were closed when this wait expired; the actor cannot be reused")
        })
    }

    /// The bounded wait ran out. Close and drain *here*, while the boxes
    /// are provably alive and this is still the one place that knows a
    /// registration is outstanding which no further wait will consume.
    /// `registration_outstanding` stays true — nothing consumed this arm.
    fn expire(&mut self) -> io::Result<Option<Observed>> {
        self.close_and_drain();
        Ok(None)
    }

    /// Both teardown paths ([`Self::expire`] and `Drop`) go through
    /// [`super::close_then_drain`], which is where the order and the
    /// reason for it live.
    fn close_and_drain(&mut self) {
        super::close_then_drain(self);
    }

    /// Cancel a registration no `wait_callback` has consumed, before the next `arm` reuses its buffer.
    /// The registration ends with its handle, so this replaces the handles through
    /// [`super::cancel_registration`], which opens the new before it closes the old. Every caller
    /// decides on the status `arm` returns, so what a reopened handle's first arm delivers (see
    /// [`super::ScmActor::arm`]) does not matter. An actor whose handles are already gone is
    /// left alone, so its next `arm` reports that it is inert.
    fn cancel_unconsumed(&mut self) -> io::Result<Cancelled> {
        if !self.registration_outstanding || self.service.is_none() {
            return Ok(Cancelled::Reopened);
        }
        let cancelled = super::cancel_registration(self)?;
        self.registration_outstanding = false;
        Ok(cancelled)
    }
}

fn open_scm() -> io::Result<WinServiceManager> {
    WinServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).map_err(winapi_io)
}

fn open_handle(scm: &WinServiceManager, name: &str) -> io::Result<Service> {
    scm.open_service(
        name,
        ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::START,
    )
    .map_err(winapi_io)
}

/// The three steps [`super::close_then_drain`] puts in order.
impl super::ScmHandles for SystemScmActor {
    fn close_handles(&mut self) {
        drop(self.service.take());
        drop(self.scm.take());
    }

    fn registration_outstanding(&self) -> bool {
        self.registration_outstanding
    }

    fn drain_queued_apc(&mut self) {
        // SAFETY: a zero-duration alertable wait; no pointers involved.
        // `self.status`/`self.notify` are alive at both call sites —
        // `Drop::drop`'s body runs before any field is dropped.
        unsafe { SleepEx(0, 1) };
    }
}

/// The handles [`super::cancel_registration`] and the lag remedy open.
pub(crate) struct Fresh {
    scm: WinServiceManager,
    service: Service,
}

impl super::ReopenHandles for SystemScmActor {
    type Fresh = Fresh;

    fn open_fresh(&mut self) -> io::Result<Fresh> {
        let scm = open_scm()?;
        let service = open_handle(&scm, &self.name)?;
        Ok(Fresh { scm, service })
    }

    fn install(&mut self, fresh: Fresh) {
        self.scm = Some(fresh.scm);
        self.service = Some(fresh.service);
    }
}

impl Drop for SystemScmActor {
    fn drop(&mut self) {
        self.close_and_drain();
    }
}

/// The two steps [`super::register_until_deadline`] puts under the
/// caller's deadline.
impl super::NotifyRegistrar for SystemScmActor {
    fn register(&mut self) -> io::Result<u32> {
        let mask = want_to_mask(self.awaiting);
        // SAFETY: `self.service()?.raw_handle()` was opened with
        // `SERVICE_QUERY_STATUS` access (required by this API);
        // `self.notify` is heap-pinned and outlives every wait the arm
        // it registers can precede.
        Ok(unsafe { NotifyServiceStatusChangeW(self.service()?.raw_handle(), mask, &*self.notify) })
    }

    /// Reopen both handles — see the struct's own doc comment for why the
    /// SCM handle, not only the service handle, must be replaced.
    /// Assigning both only after both opens succeed means the old handles
    /// (closed via `Drop` when replaced) stay valid until their
    /// replacements are confirmed open.
    fn reopen(&mut self) -> io::Result<()> {
        let fresh = super::ReopenHandles::open_fresh(self)?;
        super::ReopenHandles::install(self, fresh);
        Ok(())
    }
}

impl super::ScmActor for SystemScmActor {
    fn arm(&mut self, want: WantState, deadline: Deadline) -> io::Result<Armed> {
        if self.cancel_unconsumed()? == Cancelled::ServiceGone {
            return Ok(Armed::Gone);
        }
        self.awaiting = want;
        self.status.fired.store(false, Ordering::Release);
        *self.notify = SERVICE_NOTIFY_2W {
            dwVersion: SERVICE_NOTIFY_STATUS_CHANGE,
            pfnNotifyCallback: Some(notify_callback),
            pContext: (&mut *self.status as *mut LastStatus) as *mut c_void,
            ..Default::default()
        };
        match super::register_until_deadline(self, deadline)? {
            Registration::Registered => {}
            Registration::Expired => return Ok(Armed::Expired),
            // SCM refused to watch the marked service. The status read in place of the registration is
            // what the caller decides on; nothing is outstanding.
            Registration::MarkedForDelete => return Ok(Armed::Unwatchable(super::ScmActor::query_status(self)?)),
        }
        // A notification may now be queued (immediately, if the
        // service already matched the mask) — see `close_then_drain`.
        self.registration_outstanding = true;
        // After the registration, so a change after it is delivered and one before it is seen.
        Ok(Armed::Registered(super::ScmActor::query_status(self)?))
    }

    fn control_stop(&mut self) -> io::Result<()> {
        let mut status = SERVICE_STATUS::default();
        // SAFETY: `self.service()?.raw_handle()` was opened with
        // `SERVICE_STOP` access; `status` is a valid, aligned out-param.
        let ok = unsafe { ControlService(self.service()?.raw_handle(), SERVICE_CONTROL_STOP, &mut status) };
        if ok != 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            // The service stopped between the caller's early-return
            // query and this control, so the stop asked for has
            // happened — benign on both callers. `request_stop` armed
            // nothing and has nothing left to wait for; under
            // `stop_via_notify` the arm that follows reads `STOPPED`
            // and the wait completes on it.
            Some(code) if code as u32 == ERROR_SERVICE_NOT_ACTIVE => Ok(()),
            _ => Err(err),
        }
    }

    fn start(&mut self) -> io::Result<StartReply> {
        match self.service()?.start::<&std::ffi::OsStr>(&[]) {
            Ok(()) => Ok(StartReply::Accepted),
            // 1056 does not say which non-STOPPED state the service is in, so
            // query it and hand both back: whether that counts as a start is
            // the caller's decision (`accept_as_started` for the plain verb,
            // `request_start_after_stop` for `restart --timeout 0`), and it is
            // tested on every platform.
            Err(windows_service::Error::Winapi(e))
                if e.raw_os_error() == Some(ERROR_SERVICE_ALREADY_RUNNING as i32) =>
            {
                let status = self.service()?.query_status().map_err(winapi_io)?;
                Ok(StartReply::AlreadyRunning(queried_state(status.current_state)))
            }
            Err(e) => Err(winapi_io(e)),
        }
    }

    fn wait_callback(&mut self, deadline: Deadline) -> io::Result<Option<Observed>> {
        // Alertable wait: blocks until the SCM delivers the notify APC,
        // which runs `notify_callback` and sets `status.fired`, or until
        // the deadline. Still a kernel rendezvous, not MSDN's
        // `Sleep(dwWaitHint/10)` poll: nothing is re-*asked*, and the
        // bound is the human-facing one the caller set.
        //
        // `fired` is looked at before each sleep: the APC runs in whichever
        // alertable wait this thread makes first, another actor's drain
        // included, and it comes only once. It is this arm's: `arm` cancels
        // and drains an earlier registration and then clears the flag.
        debug_assert!(self.registration_outstanding, "a wait with no notification armed");
        while !self.status.fired.load(Ordering::Acquire) {
            // `sleep_until_woken` never passes `Some(0)`, so this is no
            // `SleepEx(0)` poll.
            //
            // SAFETY: `SleepEx` takes no pointers; `1` (`TRUE`) makes it
            // alertable, which is the entire point of this wait.
            let woken = deadline
                .sleep_until_woken(|millis| unsafe { SleepEx(millis.unwrap_or(INFINITE), 1) } == WAIT_IO_COMPLETION);
            if !woken {
                // `registration_outstanding` stays true — nothing consumed
                // this arm.
                return self.expire();
            }
            // An unrelated APC may have woken us; re-enter on what is left.
        }
        // The APC that `arm()` may have queued has now been delivered
        // and processed (that is what set `fired`) — nothing from this
        // registration remains outstanding. See `close_and_drain`.
        self.registration_outstanding = false;
        Ok(Some(observed(&self.status)))
    }

    fn delivered_exit(&self) -> RecordedExit {
        RecordedExit {
            win32: self.status.exit_win32.load(Ordering::Acquire),
            specific: self.status.exit_specific.load(Ordering::Acquire),
        }
    }

    fn delivered_wait_hint(&self) -> u32 {
        self.status.wait_hint.load(Ordering::Acquire)
    }

    fn query_status(&mut self) -> io::Result<QueriedStatus> {
        let mut status = SERVICE_STATUS::default();
        // SAFETY: `self.service()?.raw_handle()` was opened with `SERVICE_QUERY_STATUS` access;
        // `status` is a valid, aligned out-param.
        if unsafe { QueryServiceStatus(self.service()?.raw_handle(), &mut status) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(QueriedStatus {
            state: queried_state_of_raw(status.dwCurrentState)?,
            accepts_stop: status.dwControlsAccepted & SERVICE_ACCEPT_STOP != 0,
            exit: RecordedExit {
                win32: status.dwWin32ExitCode,
                specific: status.dwServiceSpecificExitCode,
            },
            wait_hint: status.dwWaitHint,
        })
    }

    fn delivered_controls_accepted(&self) -> u32 {
        self.status.controls_accepted.load(Ordering::Acquire)
    }
}

#[cfg(test)]
#[path = "system_tests.rs"]
mod system_tests;
