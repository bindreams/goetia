use clap::Parser as _;

use super::{Asking, Console};
use crate::cli::Cli;
use crate::error::PromptAbsence;

fn parse(args: &[&str]) -> Cli {
    Cli::try_parse_from(args).unwrap_or_else(|e| panic!("parse {args:?}: {e}"))
}

/// Each command that can need a password takes the flags. It asks only on a console and without `--no-interactive`, and
/// on a console with no window only with `--interactive`; otherwise it says which of the two it lacked, or both, and of
/// the console, which part.
#[skuld::test]
fn the_flags_decide_and_only_a_console_is_asked_on() {
    use Asking::{No, Yes};
    use Console::{Absent, AbsentAndStderrRedirected, NoWindow, Present, StderrRedirected};
    use PromptAbsence::{Declined, DeclinedWithoutConsole, NoConsole, NoConsoleAndStderrRedirected, NoConsoleWindow};
    for command in [
        &["goetia", "daemon", "install"][..],
        &["goetia", "daemon", "enable", "nightly"],
        &["goetia", "daemon", "disable", "nightly"],
    ] {
        for (flag, console, asking) in [
            (None, Present, Yes),
            (None, NoWindow, No(NoConsoleWindow)),
            (None, Absent, No(NoConsole)),
            (None, StderrRedirected, No(PromptAbsence::StderrRedirected)),
            (None, AbsentAndStderrRedirected, No(NoConsoleAndStderrRedirected)),
            (Some("--interactive"), Present, Yes),
            (Some("--interactive"), NoWindow, Yes),
            (Some("--interactive"), Absent, No(NoConsole)),
            (
                Some("--interactive"),
                StderrRedirected,
                No(PromptAbsence::StderrRedirected),
            ),
            (
                Some("--interactive"),
                AbsentAndStderrRedirected,
                No(NoConsoleAndStderrRedirected),
            ),
            (Some("--no-interactive"), Present, No(Declined)),
            (Some("--no-interactive"), NoWindow, No(DeclinedWithoutConsole)),
            (Some("--no-interactive"), Absent, No(DeclinedWithoutConsole)),
            (Some("--no-interactive"), StderrRedirected, No(DeclinedWithoutConsole)),
            (
                Some("--no-interactive"),
                AbsentAndStderrRedirected,
                No(DeclinedWithoutConsole),
            ),
        ] {
            let args: Vec<&str> = command.iter().copied().chain(flag).collect();
            assert_eq!(parse(&args).interactive_on(console), asking, "{args:?}, {console:?}");
        }
    }
}

/// The prompt reads its keys from stdin's console and is drawn on stderr: without the first nothing can be typed, and
/// a stderr that is no terminal hides the prompt; each is told apart, and both together. With both, the console's window
/// decides.
#[skuld::test]
fn the_console_is_stdin_a_console_and_stderr_a_terminal() {
    for (stdin_is_console, stderr_is_terminal, has_window, console) in [
        (true, true, true, Console::Present),
        (true, true, false, Console::NoWindow),
        (true, false, true, Console::StderrRedirected),
        (true, false, false, Console::StderrRedirected),
        (false, true, true, Console::Absent),
        (false, true, false, Console::Absent),
        (false, false, true, Console::AbsentAndStderrRedirected),
        (false, false, false, Console::AbsentAndStderrRedirected),
    ] {
        assert_eq!(
            Console::of(stdin_is_console, stderr_is_terminal, has_window),
            console,
            "stdin a console {stdin_is_console}, stderr a terminal {stderr_is_terminal}, a window {has_window}"
        );
    }
}

#[skuld::test]
fn the_flags_are_exclusive() {
    let refused = Cli::try_parse_from([
        "goetia",
        "daemon",
        "enable",
        "nightly",
        "--interactive",
        "--no-interactive",
    ]);
    assert_eq!(refused.unwrap_err().kind(), clap::error::ErrorKind::ArgumentConflict);
}

/// A command that never needs a password asks nothing, even on a terminal.
#[skuld::test]
fn a_command_with_nothing_to_ask_is_not_interactive() {
    for args in [
        &["goetia", "daemon", "start", "nightly"][..],
        &["goetia", "daemon", "list"],
    ] {
        assert_eq!(
            parse(args).interactive_on(Console::Present),
            Asking::No(PromptAbsence::NoPrompt),
            "{args:?}"
        );
    }
}
