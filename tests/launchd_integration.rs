//! Elevated integration tests for the effectful launchd backend
//! (`goetia::backend::launchd::manager::Launchd`), plus the shared
//! conformance suite run against it for real.
//!
//! `fn main` is unconditional (never `#![cfg(target_os = "macos")]`'d at the
//! crate root) so this binary still links and reports zero tests on
//! non-macOS CI cells, rather than failing to find `main` at all — the same
//! shape `tests/marker_inertness.rs` already uses. Every actual test lives
//! in `calendar`, `launchd`, `leave` and `tasks`, which are the parts gated to macOS.

#[path = "support/mod.rs"]
mod support;

#[cfg(target_os = "macos")]
#[path = "launchd_integration/calendar.rs"]
mod calendar;

// TEMPORARY measurement for fix/launchd-calendar-hang.
#[cfg(target_os = "macos")]
#[path = "launchd_integration/calendar_probe.rs"]
mod calendar_probe;

#[cfg(all(target_os = "macos", feature = "cli"))]
#[path = "launchd_integration/demonstration.rs"]
mod demonstration;

#[cfg(target_os = "macos")]
#[path = "launchd_integration/launchd.rs"]
mod launchd;

#[cfg(target_os = "macos")]
#[path = "launchd_integration/leave.rs"]
mod leave;

#[cfg(target_os = "macos")]
#[path = "launchd_integration/tasks.rs"]
mod tasks;

fn main() {
    // Dispatched before the harness starts; see `support::sentinel`. This
    // binary (`CARGO_BIN_EXE_...`) is itself the program the manager
    // installs and starts in every test below.
    if support::sentinel::run_if_requested() {
        return;
    }
    goetia::testing::run_all();
}
