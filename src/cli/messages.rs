//! The messages on stderr: which label, and what leads the text so that it names the daemon once.

use std::fmt::{self, Write as _};

use super::tail::push_log_tail;
use crate::error::{Error, EscapedStream, Sink};
use crate::message::{Label, Message};

/// What a command does to a daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verb {
    Install,
    Uninstall,
    Start,
    Stop,
    Restart,
    Kill,
    Enable,
    Disable,
    Run,
    Status,
    Diff,
}

impl Verb {
    /// The subcommand under `goetia daemon`.
    pub(crate) fn subcommand(self) -> &'static str {
        match self {
            Verb::Install => "install",
            Verb::Uninstall => "uninstall",
            Verb::Start => "start",
            Verb::Stop => "stop",
            Verb::Restart => "restart",
            Verb::Kill => "kill",
            Verb::Enable => "enable",
            Verb::Disable => "disable",
            Verb::Run => "run",
            Verb::Status => "status",
            Verb::Diff => "diff",
        }
    }

    /// What it does, before the daemon's name.
    fn phrase(self) -> &'static str {
        match self {
            Verb::Status => "read the status of",
            Verb::Diff => "compare",
            Verb::Install
            | Verb::Uninstall
            | Verb::Start
            | Verb::Stop
            | Verb::Restart
            | Verb::Kill
            | Verb::Enable
            | Verb::Disable
            | Verb::Run => self.subcommand(),
        }
    }
}

/// The daemon an error is about, and what was being done to it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct About<'a> {
    id: &'a str,
    verb: Verb,
    /// The flag of `install` that asked for `verb`: the install itself went through.
    flag: Option<&'static str>,
}

impl<'a> About<'a> {
    pub(crate) fn new(id: &'a str, verb: Verb) -> Self {
        About { id, verb, flag: None }
    }

    /// `verb` as a step of an `install` that `flag` asked for.
    pub(crate) fn step(id: &'a str, verb: Verb, flag: &'static str) -> Self {
        About {
            id,
            verb,
            flag: Some(flag),
        }
    }

    /// Writes what goes before the text of `e`: `failed to <verb>` where `e` neither names the daemon nor leaves the
    /// outcome open; else the flag of an `install` step, and the daemon's name where `e` lacks it.
    fn write_lead(&self, e: &Error, sink: &mut Sink) -> fmt::Result {
        let About { id, verb, flag } = self;
        let named = e.names_daemon(id);
        if !named && !e.is_indeterminate() {
            return write!(sink, "failed to {} `{id}`: ", verb.phrase());
        }
        if let Some(flag) = flag {
            write!(sink, "`{flag}`: ")?;
        }
        if named { Ok(()) } else { write!(sink, "`{id}`: ") }
    }
}

/// Writes a message to `err`: `label`, `` `id`: `` when it is about a daemon, and what `body` writes.
pub(crate) fn print_labeled(
    err: &mut EscapedStream<'_>,
    label: Label,
    id: Option<&str>,
    body: impl FnOnce(&mut Sink) -> fmt::Result,
) {
    let _ = err.write_message(&labeled(label, id, body));
}

/// The message [`print_labeled`] writes.
pub(crate) fn labeled(label: Label, id: Option<&str>, body: impl FnOnce(&mut Sink) -> fmt::Result) -> Message {
    Message::new(label, |sink| {
        if let Some(id) = id {
            write!(sink, "`{id}`: ")?;
        }
        body(sink)
    })
}

/// Writes the report of `e` to `err` as an error, which `about` leads. A log tail `e` carries is under it.
pub(crate) fn print_error(err: &mut EscapedStream<'_>, about: Option<About<'_>>, e: &Error) {
    let mut message = Message::new(Label::Error, |sink| {
        if let Some(about) = about {
            about.write_lead(e, sink)?;
        }
        e.write_report(sink)
    });
    if let Some(log) = e.log_tail() {
        push_log_tail(&mut message, log);
    }
    let _ = err.write_message(&message);
}

#[cfg(test)]
#[path = "messages_tests.rs"]
mod messages_tests;
