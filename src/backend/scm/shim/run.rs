//! The Windows host goetia's daemons run under (`goetia-shim`), in one of two modes.
//!
//! **Service mode** ([`service`]): SCM has no working-directory, environment, or stdout-capture
//! field of its own (`backend::scm::generate`'s mapping table calls these cells "shim
//! spawns child"/"shim sets it"/"shim writes"), so for `protocol: plain`
//! `ScmRegistration::executable` always names the shim binary — never the
//! daemon's own command. It takes the service name SCM hands `ServiceMain`,
//! reads that daemon's real `DaemonSpec` back out of the same
//! `Services\<name>\Parameters` metadata blob the SCM backend wrote it into, and
//! does everything a real service host needs: spawn the daemon once, capture
//! its output, report its exit as the service's exit, and on `SERVICE_CONTROL_STOP` or `SERVICE_CONTROL_PRESHUTDOWN` (a
//! system shutdown's) stop it as its
//! `stop-action` says: ask it to exit with a console event or `WM_CLOSE`, wait for its whole process tree for the
//! `timeout`, then kill what is left (`stop_bus::StopPlan`). The event is sent through a copy of the
//! host program (cosca's proxy), so a host that hosts the shim itself calls `shim::init_host` first in
//! its `main`; one that did not is refused at start.
//!
//! **Task mode** ([`task`]): Task Scheduler runs the shim as a task's action, and its arguments end
//! in the task-mode argument, the task's id and the registration's token. It reads its own task, and
//! starts no program (a shim failure) when the task's registration is not the one it was started
//! under. Otherwise it runs the program the same way and records how the run ended. A task's stop is the
//! console close event; what it does to the program and the shim, and what is recorded, is in the module doc of
//! `shim::run::task`.

use std::ffi::OsString;

use super::marker;

mod exit;
mod logging;
mod os;
mod service;
mod stop_bus;
mod task;
#[cfg(test)]
mod test_support;

/// Called from `main()`: runs as a task when the arguments say so ([`task::requested`]), as a service
/// otherwise. Never returns.
pub(crate) fn run() -> ! {
    // Every host reaches here, and this read is what keeps its version marker in the linked binary.
    std::hint::black_box(&marker::MARKER);
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match task::requested(&args) {
        Some((id, token)) => task::run(&id, token),
        None => service::run(),
    }
}
