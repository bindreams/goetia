//! The product's notification actor against the real SCM.

use goetia::backend::scm::manager::Scm;
use goetia::backend::scm::wait::{Armed, Observed, QueriedState, ScmActor as _, SystemScmActor, WantState};
use goetia::manager::{Budget, ServiceManager as _};
use windows_sys::Win32::System::Threading::{INFINITE, SleepEx};

use crate::common::conformance_mk;
use crate::support::{self, Group, ServiceGuard, scm_group};

/// A notification runs in whichever alertable wait its thread makes next, which can be another actor's, as when
/// an uninstall holds the service's process between its arm and its wait. The wait for it must then return it:
/// a registration delivers once, so a sleep for it would never end. The spent deadline makes a wait that would
/// sleep report an expiry.
#[skuld::test]
fn a_notification_that_another_wait_on_the_thread_took_is_returned(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    Scm::new().install(&conformance_mk(&id), false).expect("install");
    let mut actor = SystemScmActor::open(&id).expect("open the service for notifications");

    let armed = actor
        .arm(WantState::Stopped, Budget::Unbounded.start())
        .expect("arm on a stopped service");
    let Armed::Registered(found) = armed else {
        panic!("the arm: {armed:?}");
    };
    assert_eq!(found.state, QueriedState::Stopped);
    // ERROR_SERVICE_NEVER_STARTED, which tells the delivery from the actor's empty buffer.
    assert_eq!(found.exit.win32, 1077);
    while actor.delivered_exit() != found.exit {
        // SAFETY: an alertable wait; no pointers involved.
        unsafe { SleepEx(INFINITE, 1) };
    }

    let observed = actor.wait_callback(Budget::Immediate.start()).expect("wait");

    assert_eq!(observed, Some(Observed::Stopped));
}
