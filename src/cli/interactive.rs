//! `--interactive` / `--no-interactive`: whether a command may ask on the console for what it was not
//! given. Flattened into `install`, `enable` and `disable`, the commands that can need a Windows account's
//! password, on every platform, so a script runs unchanged across them; where nothing is asked they change
//! nothing.

use clap::Args as ClapArgs;

use crate::error::PromptAbsence;

#[derive(ClapArgs, Debug, Default, Clone, Copy)]
pub struct InteractiveArgs {
    /// Ask on the console for what the command needs and was not given: the password of a Windows
    /// account, when `GOETIA_SERVICE_PASSWORD` is unset. The default on a console that has a window; this
    /// flag asks on one without too. Nothing can be asked when stdin is not a console or stderr not a
    /// terminal: the command then fails, saying so, when it needs to ask.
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

/// What a command has to ask on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Console {
    /// stdin is a console, which the prompt reads its keys from, and stderr a terminal, where it is drawn.
    Present,
    /// As [`Console::Present`], but the console has no window, so likely nobody sees the prompt.
    NoWindow,
    /// stdin is not a console: nothing can be typed. stderr is a terminal.
    Absent,
    /// stdin is a console and stderr is not a terminal: the prompt would be drawn where nobody sees it.
    StderrRedirected,
    /// stdin is not a console and stderr is not a terminal: both are missing.
    AbsentAndStderrRedirected,
}

impl Console {
    /// `has_window` says whether the command's console has a window, and counts only where nothing is redirected.
    pub fn of(stdin_is_console: bool, stderr_is_terminal: bool, has_window: bool) -> Console {
        match (stdin_is_console, stderr_is_terminal) {
            (false, true) => Console::Absent,
            (false, false) => Console::AbsentAndStderrRedirected,
            (true, false) => Console::StderrRedirected,
            (true, true) if has_window => Console::Present,
            (true, true) => Console::NoWindow,
        }
    }
}

impl InteractiveArgs {
    /// Whether to ask: only on a `console`, and then unless `--no-interactive`; on one with no window only with
    /// `--interactive`. Not asking names what was missing, so the error offers only remedies that work.
    pub fn resolve(self, console: Console) -> Asking {
        match (console, self.no_interactive) {
            (Console::Present, false) => Asking::Yes,
            (Console::Present, true) => Asking::No(PromptAbsence::Declined),
            (Console::NoWindow, false) if self.interactive => Asking::Yes,
            (Console::NoWindow, false) => Asking::No(PromptAbsence::NoConsoleWindow),
            (_, true) => Asking::No(PromptAbsence::DeclinedWithoutConsole),
            (Console::Absent, false) => Asking::No(PromptAbsence::NoConsole),
            (Console::StderrRedirected, false) => Asking::No(PromptAbsence::StderrRedirected),
            (Console::AbsentAndStderrRedirected, false) => Asking::No(PromptAbsence::NoConsoleAndStderrRedirected),
        }
    }
}

#[cfg(test)]
#[path = "interactive_tests.rs"]
mod interactive_tests;
