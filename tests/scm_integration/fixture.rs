//! The fixture process a `protocol: native` daemon under test actually is:
//! this test binary, re-invoked as a real SCM service. `protocol: native`
//! means SCM launches the daemon's own command directly (no shim), so
//! `goetia.yaml`'s `command` for these tests names this binary itself —
//! mirroring `tests/support/sentinel.rs`'s `SERVICE_HOST` mode, which
//! `tests/marker_inertness/scm.rs` already established this pattern with.
//!
//! `<exe> --goetia-scm-fixture <name> <start-port> <stop-port> [<mode>]`
//!
//! `mode` (default `plain`):
//! - `plain` — connect to `start-port` with no payload, then wait for
//!   `SERVICE_CONTROL_STOP`, connect to `stop-port`, report `STOPPED`.
//! - `env:<VAR>` — like `plain`, but writes `<VAR>`'s value read from this
//!   process's own environment (or `\0MISSING` if unset) to the
//!   `start-port` connection instead of just connecting — see
//!   `managed::managed_kind_environment_availability`.
//! - `refuse-stop` — reports `RUNNING` with an empty `controls_accepted`
//!   (declines `SERVICE_CONTROL_STOP` outright, so `ControlService` fails
//!   synchronously rather than ever needing a wait to time out — see
//!   `managed::uninstall_errors_when_service_will_not_stop`), connects to
//!   `start-port`, then blocks forever on a channel nobody sends to. Killed
//!   directly by its PID during that test's own cleanup, never via `stop`.
//! - `before-handler` - connect to the dispatcher as `plain` does, then, in `ServiceMain` and before
//!   `RegisterServiceCtrlHandlerExW`, send its pid to `start-port` and block until the test closes its end
//!   of that connection; then go on as `plain`. Until then the service has made no status report. Run as the
//!   service host of a `protocol: plain` daemon, it is a shim that holds no log yet.
//! - `uninstall-self <goetia> <file>` - once `RUNNING`, uninstall itself with `--no-stop` (see [`uninstall_itself`]),
//!   send `start-port` the report and block until the test closes its end of that connection; then write `<file>` and
//!   end as `plain` does, with no stop.
//! - `uninstall-on-stop <goetia>` - like `plain`, but before it reports `STOPPED` it uninstalls itself with `--no-stop`
//!   (see [`uninstall_itself`]) and sends `stop-port` the report, ahead of the connection `plain` makes.

use std::ffi::OsString;
use std::sync::mpsc;

use windows_service::{define_windows_service, service_dispatcher};

use crate::support::sentinel::{connect, open, report_then_release, send_line, uninstall_self};
use crate::support::service_ctrl;

pub const FIXTURE: &str = "--goetia-scm-fixture";

pub fn run_if_requested() -> bool {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some(FIXTURE) {
        return false;
    }
    // The ports and mode come from the image path SCM launched us with, not
    // from `StartServiceW`'s own arguments — read back off this process's
    // own command line, exactly like `support::sentinel::SERVICE_HOST`.
    let name = args[2].clone();
    service_dispatcher::start(&name, ffi_service_main).expect("connect to the SCM dispatcher");
    true
}

define_windows_service!(ffi_service_main, service_main);

/// Tells the test this process's pid and blocks until the test shuts down its end of the connection, which is
/// how it releases the process: a real primitive of the connection, and a test that fails drops its end as well.
fn wait_for_release(port: u16) {
    use std::io::{Read as _, Write as _};
    use std::net::Shutdown;

    let mut stream = open(port).expect("connect to the test");
    stream
        .write_all(std::process::id().to_string().as_bytes())
        .expect("send the pid");
    stream.shutdown(Shutdown::Write).expect("end the pid");
    let mut until_released = Vec::new();
    stream.read_to_end(&mut until_released).expect("wait to be released");
}

/// This service's own `uninstall --no-stop`, as [`uninstall_self`] reports it. `stopped` is signalled on each STOP.
///
/// An uninstall that sends the service a STOP waits for it, as this waits for the uninstall. So a STOP ends the wait
/// too, and is the report.
fn uninstall_itself(goetia: &str, name: &str, stop: mpsc::Sender<()>, stopped: &mpsc::Receiver<()>) -> String {
    let (report, reported) = mpsc::channel();
    let (goetia, name) = (goetia.to_owned(), name.to_owned());
    std::thread::spawn(move || {
        let _ = report.send(uninstall_self(&goetia, &name));
        let _ = stop.send(());
    });
    stopped.recv().expect("a STOP, or the end of the uninstall");
    reported
        .try_recv()
        .unwrap_or_else(|_| format!("{}\nnot ended\nthe service was sent a STOP", std::process::id()))
}

fn service_main(_scm_arguments: Vec<OsString>) {
    let args: Vec<String> = std::env::args().collect();
    let name = args[2].clone();
    let start_port: u16 = args[3].parse().expect("start port");
    let stop_port: u16 = args[4].parse().expect("stop port");
    let mode = args.get(5).cloned().unwrap_or_else(|| "plain".to_string());
    let refuse_stop = mode == "refuse-stop";

    if mode == "before-handler" {
        wait_for_release(start_port);
    }

    let (stop_tx, stop_rx) = mpsc::channel();
    let status_handle = service_ctrl::register(&name, (!refuse_stop).then(|| stop_tx.clone()));
    service_ctrl::report_running(status_handle, !refuse_stop);

    if mode == "uninstall-self" {
        report_then_release(
            start_port,
            &uninstall_itself(&args[6], &name, stop_tx, &stop_rx),
            &args[7],
        );
        service_ctrl::report_stopped(status_handle, stop_port);
        return;
    }

    if let Some(var) = mode.strip_prefix("env:") {
        let value = std::env::var(var).unwrap_or_else(|_| "\u{0}MISSING".to_string());
        send_line(start_port, &value);
    } else {
        connect(start_port);
    }

    if refuse_stop {
        // See the module doc comment: nothing ever signals this, by design
        // — the test exercising this mode kills the process directly.
        let (_never_tx, never_rx) = mpsc::channel::<()>();
        let _ = never_rx.recv();
        return;
    }

    // A real rendezvous with the control handler thread: this returns when
    // SCM delivers the stop, and not before.
    stop_rx.recv().expect("stop control");
    if mode == "uninstall-on-stop" {
        send_line(stop_port, &uninstall_itself(&args[6], &name, stop_tx, &stop_rx));
    }
    service_ctrl::report_stopped(status_handle, stop_port);
}
