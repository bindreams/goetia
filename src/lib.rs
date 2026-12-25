//! Goetia: install system daemons described in `goetia.yaml` as native
//! Windows/SCM, macOS/launchd, and Linux/systemd services.

pub mod backend;
pub mod blob;
#[cfg(feature = "cli")]
pub mod cli;
#[cfg(all(windows, any(feature = "cli", feature = "testing", test)))]
mod console_mode;
pub mod decide;
mod diagnose;
pub mod diff;
#[cfg(windows)]
mod elevation;
pub mod error;
pub mod manager;
mod message;
pub mod shim;
pub mod spec;
#[cfg(any(test, feature = "testing"))]
#[doc(hidden)]
pub mod testing;

#[cfg(test)]
mod version_tests;

pub use error::{
    AccountFault, AccountKey, Error, Finding, KillProgress, LaunchEnd, Reason, RefusalCode, Result, RunReading,
    StartAccount, StartDoubt,
};

/// The running crate version, as declared in `Cargo.toml`.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
fn main() {
    crate::testing::run_all();
}
