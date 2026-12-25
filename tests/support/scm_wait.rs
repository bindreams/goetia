//! The tests' waits for a service's state, over the product's own notification wait
//! ([`goetia::backend::scm::wait::wait_until`]). Unbounded, like every wait on a state SCM must
//! reach; a state it settles in after the wait began that is not the one waited for fails the test
//! with that state instead of hanging it. After [`StopSeen::Requested`] a first read other than
//! `STOP_PENDING` or `STOPPED` keeps waiting: the stop masks deliver neither `RUNNING` nor `PAUSED`,
//! so a service that never leaves the state it was in hangs the wait.

use std::ops::ControlFlow;
use std::ptr::null;
use std::time::Duration;

use goetia::backend::scm::wait::{
    QueriedState, StopSeen, SystemScmActor, Waited, WantState, wait_after_stop, wait_until,
};
use goetia::manager::Budget;
use windows_service::service::{ServiceAccess, ServiceState};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_sys::Win32::Foundation::{ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_MARKED_FOR_DELETE};
use windows_sys::Win32::System::Services::{ChangeServiceConfigW, SERVICE_NO_CHANGE};

use super::wait::until_paced;

/// A notification actor on service `id`.
pub fn open(id: &str) -> SystemScmActor {
    SystemScmActor::open(id).unwrap_or_else(|e| panic!("open {id} to wait on its state: {e}"))
}

/// Returns once `id` reports `RUNNING`. A settled `STOPPED` or `PAUSED`, even the first state seen,
/// is a panic: the service was started, so it is not on its way to `RUNNING`.
pub fn wait_for_running(actor: &mut SystemScmActor, id: &str) {
    let waited = wait_until(
        actor,
        WantState::RunningPausedOrStopped,
        WantState::RunningPausedOrStopped,
        QueriedState::Running,
        Budget::Unbounded.start(),
        |sighting| match sighting.status.state {
            state @ (QueriedState::Paused | QueriedState::Stopped) => {
                panic!("waiting for RUNNING, {id} reached {state:?}")
            }
            _ => Ok(ControlFlow::Continue(())),
        },
    )
    .unwrap_or_else(|e| panic!("wait for {id} to report RUNNING: {e}"));
    assert_eq!(
        waited,
        Waited::Confirmed,
        "an unbounded wait for {id} to report RUNNING expired"
    );
}

/// Returns once `id` reports `STOPPED`, by the product's own stop wait; `stop` is what the caller has
/// seen of the stop. A service that is running again after it began to stop (a recovery restart) is
/// a panic naming that.
pub fn wait_for_stopped(actor: &mut SystemScmActor, id: &str, stop: StopSeen) {
    let waited = wait_after_stop(actor, Budget::Unbounded.start(), None, stop, false)
        .unwrap_or_else(|e| panic!("wait for {id} to reach STOPPED: {e}"));
    assert_eq!(waited, Waited::Confirmed, "an unbounded wait for {id} to stop expired");
}

/// Returns once SCM has no service `id`, after an `uninstall` of it: SCM can remove a deleted service's record
/// some milliseconds after its last handle closed. Until then the service must be `STOPPED` and marked for
/// deletion, or this panics: a service that runs, or that nothing deleted, would keep its record.
///
/// The caller holds no handle to the service, or the record stays.
pub fn wait_for_record_gone(id: &str) {
    let scm = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).expect("connect to SCM");
    // Paced: each look opens a handle, which keeps the record while it is open.
    until_paced(Duration::from_millis(50), || {
        let service = match scm.open_service(id, ServiceAccess::QUERY_STATUS | ServiceAccess::CHANGE_CONFIG) {
            Ok(service) => service,
            Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) => {
                return true;
            }
            Err(e) => panic!("opening the uninstalled service {id} failed: {e:?}"),
        };
        let status = service.query_status().expect("query the service that is still there");
        assert_eq!(
            status.current_state,
            ServiceState::Stopped,
            "`uninstall` left {id} running or starting: {status:?}"
        );
        // SAFETY: a live handle with `SERVICE_CHANGE_CONFIG`; every other argument says "no change".
        let changed = unsafe {
            ChangeServiceConfigW(
                service.raw_handle(),
                SERVICE_NO_CHANGE,
                SERVICE_NO_CHANGE,
                SERVICE_NO_CHANGE,
                null(),
                null(),
                std::ptr::null_mut(),
                null(),
                null(),
                null(),
                null(),
            )
        };
        let refused = (changed == 0).then(std::io::Error::last_os_error);
        assert_eq!(
            refused.as_ref().and_then(std::io::Error::raw_os_error),
            Some(ERROR_SERVICE_MARKED_FOR_DELETE as i32),
            "`uninstall` left {id} stopped and not marked for deletion: {refused:?}"
        );
        false
    });
}
