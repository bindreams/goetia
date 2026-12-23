//! `goetia::cli::dispatch` run in the test process, with a manager the test hands it.

use clap::Parser as _;
use goetia::cli::{self, Cli, Stream};
use goetia::manager::ServiceManager;
use goetia::shim::HostCommand;

/// Parse `args` and dispatch against an arbitrary `get_manager` closure,
/// capturing stdout/stderr as strings. For a real manager, for the
/// paths where obtaining a manager is itself what fails, and for
/// proving a subcommand never asks for one. `is_elevated` is passed
/// straight through, so a test can hand in a closure that panics if called
/// — proof a read-only subcommand never checks elevation. `host` likewise: `no_host` for a
/// subcommand that must never ask for the host command.
pub fn dispatch_get_manager(
    args: &[&str],
    get_manager: &dyn Fn() -> goetia::Result<Box<dyn ServiceManager>>,
    is_elevated: &dyn Fn() -> bool,
    host: &dyn Fn() -> goetia::Result<HostCommand>,
) -> (i32, String, String) {
    let cli = Cli::try_parse_from(args).unwrap_or_else(|e| panic!("parse {args:?}: {e}"));
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = cli::dispatch(
        &cli,
        get_manager,
        is_elevated,
        host,
        Stream::plain(&mut out),
        Stream::plain(&mut err),
    );
    (
        code,
        String::from_utf8(out).expect("stdout is UTF-8"),
        String::from_utf8(err).expect("stderr is UTF-8"),
    )
}

/// The `host` a subcommand that installs through a manager, or needs no shim, must never call.
pub fn no_host() -> goetia::Result<HostCommand> {
    panic!("only a Windows `install --dry-run` of a `protocol: plain` daemon asks for the host command")
}
