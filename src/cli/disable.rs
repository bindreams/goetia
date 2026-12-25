//! `goetia daemon disable <ID...>`

use std::io::Write;

use clap::Args as ClapArgs;

use super::ExitCode;
use super::interactive::InteractiveArgs;
use super::messages::Verb;
use super::support::{IdVerbCall, run_id_verb};
use crate::error::{EscapedStream, Result};
use crate::manager::ServiceManager;

#[derive(ClapArgs, Debug)]
pub struct Args {
    /// Daemon ids to disable at boot. Does not stop them if running.
    #[arg(required = true)]
    pub ids: Vec<String>,
    #[command(flatten)]
    pub interactive: InteractiveArgs,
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
            verb: Verb::Disable,
            ids: &args.ids,
            get_manager,
            is_elevated,
            act: &|mgr, id| mgr.disable(id),
            verb_past_tense: "disabled",
            absent_is_success: false,
        },
        out,
        err,
    )
}
