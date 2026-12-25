//! The lines `install` and `diff` print when an outcome is a conflict or a refusal.
//!
//! [`Lines::refusal`] matches every [`Outcome`] once, so the compiler checks that none of them is
//! missed, and hands the caller what is left: its own match covers only the outcomes that are not
//! refusals.

use std::fmt::{self, Write as _};
use std::io::Write;
use std::ops::ControlFlow;

use super::ExitCode;
use super::support::print_line;
use crate::decide::{self, Outcome, Recovery, note_after};
use crate::error::{EscapedStream, Hint, Reason, Sink, force_install};
use crate::message::{Label, Message};
use crate::spec::Id;

/// Whether the outcome happened or is the one the command would meet: `install` says `refused`,
/// `diff` says `would be refused`.
#[derive(Debug, Clone, Copy)]
pub(super) enum Mood {
    Done,
    Would,
}

/// An [`Outcome`] that is neither a conflict nor a refusal: the caller reports it.
pub(super) enum NotRefused<'a> {
    Create,
    UpToDate,
    Update { spec_diff: &'a str },
    Stale { from_version: &'a str },
}

/// The texts of a conflict or a refusal of `id`: a result line on stdout, and a message on stderr. Each is written as
/// [`Error::report`](crate::error::Error::report) writes an error: goetia's own words through the
/// strict writer, since the `recovery` and the id come from the artifact and the host and a line
/// feed in either would start a line of its own, and a `reason`'s child's stderr with its layout.
pub(super) struct Lines<'a> {
    pub(super) id: &'a Id,
    pub(super) mood: Mood,
}

impl Lines<'_> {
    /// For a conflict or a refusal: writes its line to `out`, with the diff under it, and an `[ERROR]` message to
    /// `err`, so a script that only captures stderr still learns of it, and breaks with the exit code. Any other
    /// outcome writes nothing and continues with what the caller reports.
    pub(super) fn refusal<'o>(
        &self,
        outcome: &'o Outcome,
        out: &mut dyn Write,
        err: &mut EscapedStream<'_>,
    ) -> ControlFlow<ExitCode, NotRefused<'o>> {
        ControlFlow::Break(match outcome {
            Outcome::Conflict {
                artifact_diff,
                unclearable_recovery,
            } => self.conflict(artifact_diff, unclearable_recovery.as_ref(), out, err),
            Outcome::RefuseForeign { recovery } => self.foreign(recovery, out, err),
            Outcome::RefuseOtherDaemon { installed } => self.other_daemon(installed, out, err),
            Outcome::RefuseUnusable { reason, recovery } => self.unusable(reason, recovery.as_ref(), out, err),
            Outcome::Create => return ControlFlow::Continue(NotRefused::Create),
            Outcome::UpToDate => return ControlFlow::Continue(NotRefused::UpToDate),
            Outcome::Update { spec_diff } => return ControlFlow::Continue(NotRefused::Update { spec_diff }),
            Outcome::Stale { from_version } => return ControlFlow::Continue(NotRefused::Stale { from_version }),
        })
    }

    fn conflict(
        &self,
        artifact_diff: &str,
        unclearable_recovery: Option<&Recovery>,
        out: &mut dyn Write,
        err: &mut EscapedStream<'_>,
    ) -> ExitCode {
        let note = note_after(unclearable_recovery);
        // `--force` is named only where it resolves the conflict (see `decide`).
        print_line(out, Some(self.id.as_str()), |sink| {
            let Some(recovery) = unclearable_recovery else {
                return sink.write_str(match self.mood {
                    Mood::Done => "conflict (re-run with --force to overwrite)",
                    Mood::Would => "would conflict (hand-edited outside goetia; `install --force` would overwrite it)",
                });
            };
            let conflict = match self.mood {
                Mood::Done => "conflict",
                Mood::Would => "would conflict",
            };
            write!(sink, "{conflict}{note}")?;
            sink.write_remedy(recovery.hint.text())
        });
        let _ = write!(out, "{artifact_diff}");
        let effect = match self.mood {
            Mood::Done => "the install changed nothing",
            Mood::Would => "an install would refuse",
        };
        let overwrite = Hint::new(format!("{} overwrites it", force_install(self.id.as_str())));
        self.print_error(
            err,
            Some(unclearable_recovery.map_or(&overwrite, |recovery| &recovery.hint)),
            |sink| write!(sink, " was changed outside goetia, so {effect}{note}"),
        );
        ExitCode::Conflict
    }

    fn foreign(&self, recovery: &Recovery, out: &mut dyn Write, err: &mut EscapedStream<'_>) -> ExitCode {
        self.refused(out, err, Some(&recovery.hint), |sink| {
            write!(sink, "not a goetia-managed service{}", note_after(Some(recovery)))
        });
        ExitCode::Error
    }

    fn other_daemon(&self, installed: &Id, out: &mut dyn Write, err: &mut EscapedStream<'_>) -> ExitCode {
        let installed = installed.as_str();
        let recovery = decide::other_daemon_recovery(installed);
        self.refused(out, err, Some(&recovery), |sink| {
            sink.write_str(&decide::other_daemon_refusal(installed))
        });
        ExitCode::Error
    }

    fn unusable(
        &self,
        reason: &Reason,
        recovery: Option<&Hint>,
        out: &mut dyn Write,
        err: &mut EscapedStream<'_>,
    ) -> ExitCode {
        self.refused(out, err, recovery, |sink| reason.write_to(sink));
        // `install` failed to install; `diff` could not answer.
        match self.mood {
            Mood::Done => ExitCode::Error,
            Mood::Would => ExitCode::Indeterminate,
        }
    }

    /// Writes a refusal for what `reason` writes: to `out` one line with `recovery` after the reason, and to `err` with
    /// `recovery` as a hint.
    fn refused(
        &self,
        out: &mut dyn Write,
        err: &mut EscapedStream<'_>,
        recovery: Option<&Hint>,
        reason: impl Fn(&mut Sink) -> fmt::Result,
    ) {
        let (line, message) = match self.mood {
            Mood::Done => ("refused", "was refused"),
            Mood::Would => ("would be refused", "would be refused"),
        };
        print_line(out, Some(self.id.as_str()), |sink| {
            write!(sink, "{line}: ")?;
            reason(sink)?;
            recovery.map_or(Ok(()), |recovery| sink.write_remedy(recovery.text()))
        });
        self.print_error(err, recovery, |sink| {
            write!(sink, " {message}: ")?;
            reason(sink)
        });
    }

    /// Writes an `[ERROR]` message to `err`: the id, what `body` writes, and `recovery` as its last hint.
    fn print_error(
        &self,
        err: &mut EscapedStream<'_>,
        recovery: Option<&Hint>,
        body: impl FnOnce(&mut Sink) -> fmt::Result,
    ) {
        let message = Message::new(Label::Error, |sink| {
            write!(sink, "`{}`", self.id)?;
            body(sink)
        });
        let _ = err.write_message(&match recovery {
            Some(recovery) => message.hint(recovery.clone()),
            None => message,
        });
    }
}

#[cfg(test)]
#[path = "refusal_tests.rs"]
mod refusal_tests;
