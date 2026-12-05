//! `--interactive` / `--no-interactive`: whether a command may ask on the console for what it was not
//! given. Flattened into `install`, `enable` and `disable`, the commands that can need a Windows account's
//! password, on every platform, so a script runs unchanged across them; where nothing is asked they change
//! nothing.

use clap::Args as ClapArgs;

use crate::error::PromptAbsence;

#[derive(ClapArgs, Debug, Default, Clone, Copy)]
pub struct InteractiveArgs {
    /// Ask on the console for what the command needs and was not given: the password of a Windows
    /// account, when `GOETIA_SERVICE_PASSWORD` is unset. The default when stdin is a console and stderr a
    /// terminal; without them nothing can be asked, and the command fails, saying so, when it needs to.
    #[arg(long, conflicts_with = "no_interactive")]
    pub interactive: bool,
    /// Never ask: fail instead, naming what is missing.
    #[arg(long)]
    pub no_interactive: bool,
}

/// Whether a command asks on the console, and if not, why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asking {
    Yes,
    No(PromptAbsence),
}

impl InteractiveArgs {
    /// Whether to ask: only when `console` (stdin is a console and stderr a terminal), and then unless
    /// `--no-interactive`. Not asking names what was missing, so the error offers only remedies that work.
    pub fn resolve(self, console: bool) -> Asking {
        match (console, self.no_interactive) {
            (false, false) => Asking::No(PromptAbsence::NoConsole),
            (false, true) => Asking::No(PromptAbsence::DeclinedWithoutConsole),
            (true, true) => Asking::No(PromptAbsence::Declined),
            (true, false) => Asking::Yes,
        }
    }
}

#[cfg(test)]
#[path = "interactive_tests.rs"]
mod interactive_tests;
