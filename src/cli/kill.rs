//! `goetia daemon kill <ID...>`

use std::io::Write;

use clap::Args as ClapArgs;

use super::ExitCode;
use super::messages::Verb;
use super::support::{IdVerbCall, run_id_verb};
use crate::error::{EscapedStream, Result};
use crate::manager::ServiceManager;

#[derive(ClapArgs, Debug)]
pub struct Args {
    /// Daemon ids whose running process to kill, as a failure (SIGKILL, or the platform's
    /// equivalent). Returns once the process has exited and the manager no longer reports it, on
    /// every platform; what follows is the daemon's restart policy, and `start` after `kill` brings
    /// the next process up. A daemon that is not running is an error.
    #[arg(required = true)]
    pub ids: Vec<String>,
}

pub(crate) fn run(
    args: &Args,
    get_manager: &dyn Fn() -> Result<Box<dyn ServiceManager>>,
    is_elevated: &dyn Fn() -> bool,
    out: &mut dyn Write,
    err: &mut EscapedStream<'_>,
) -> ExitCode {
    run_id_verb(
        IdVerbCall {
            verb: Verb::Kill,
            ids: &args.ids,
            get_manager,
            is_elevated,
            act: &|mgr, id| mgr.kill(id),
            verb_past_tense: "process ended, recorded by the manager",
            absent_is_success: false,
        },
        out,
        err,
    )
}
