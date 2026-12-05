//! `--interactive` / `--no-interactive`: whether a command may ask on the terminal for what it was not
//! given. Flattened into `install`, `enable` and `disable`, the commands that can need a Windows account's
//! password, on every platform, so a script runs unchanged across them; where nothing is asked they change
//! nothing.

use clap::Args as ClapArgs;

#[derive(ClapArgs, Debug, Default, Clone, Copy)]
pub struct InteractiveArgs {
    /// Ask on the terminal for what the command needs and was not given: the password of a Windows
    /// account, when `GOETIA_SERVICE_PASSWORD` is unset. The default when stdin and stderr are both
    /// terminals.
    #[arg(long, conflicts_with = "no_interactive")]
    pub interactive: bool,
    /// Never ask: fail instead, naming what is missing.
    #[arg(long)]
    pub no_interactive: bool,
}

impl InteractiveArgs {
    /// Whether to ask: as the flags say, or, with neither, when `terminal` (stdin and stderr are terminals).
    pub fn resolve(self, terminal: bool) -> bool {
        match (self.interactive, self.no_interactive) {
            (true, _) => true,
            (_, true) => false,
            (false, false) => terminal,
        }
    }
}

#[cfg(test)]
#[path = "interactive_tests.rs"]
mod interactive_tests;
