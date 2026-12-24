//! `goetia daemon list`
//!
//! Read-only: never checks elevation.

use std::io::Write;

use super::ExitCode;
use super::report;
use super::support::{
    InstalledIndex, partition_installed, print_undetermined_warnings, print_unusable_warnings, state_str,
};
use crate::error::{EscapedStream, Result};
use crate::manager::ServiceManager;

pub(crate) fn run(
    json: bool,
    get_manager: &dyn Fn() -> Result<Box<dyn ServiceManager>>,
    out: &mut dyn Write,
    err: &mut EscapedStream<'_>,
) -> ExitCode {
    // The `Report` is built in both modes, and both take their exit code
    // from it — see [`report`]'s module doc comment.
    let (index, report) = match get_manager().and_then(|mgr| mgr.list()).map(partition_installed) {
        Ok(index) => {
            let report = report::from_index(&index, &report::display_zone());
            (Some(index), report)
        }
        Err(e) => (None, report::unavailable(e)),
    };

    if json {
        return report::emit(&report, out, err);
    }

    match &index {
        Some(index) => print_text(index, out, err),
        None => report::print_errors(&report, err),
    }

    report::exit_code(&report)
}

/// The human-readable rendering. Reads the [`InstalledIndex`] rather than the
/// `Report` because the wire format omits `name`, which this table shows.
fn print_text(index: &InstalledIndex, out: &mut dyn Write, err: &mut EscapedStream<'_>) {
    print_unusable_warnings(&index.unusable, err);
    print_undetermined_warnings(&index.undetermined, err);
    for (id, (spec, status)) in &index.ours {
        let _ = writeln!(
            out,
            "{id}\t{}\t{}\tenabled={}\t{}",
            spec.common().name,
            state_str(status.common().state),
            status.common().enabled,
            status.kind().as_str()
        );
    }
}
