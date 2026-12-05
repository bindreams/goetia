use clap::Parser as _;

use super::Asking;
use crate::cli::Cli;
use crate::error::PromptAbsence;

fn parse(args: &[&str]) -> Cli {
    Cli::try_parse_from(args).unwrap_or_else(|e| panic!("parse {args:?}: {e}"))
}

/// Each command that can need a password takes the flags. It asks only on a console and without `--no-interactive`;
/// otherwise it says which of the two it lacked, or both.
#[skuld::test]
fn the_flags_decide_and_only_a_console_is_asked_on() {
    use Asking::{No, Yes};
    use PromptAbsence::{Declined, DeclinedWithoutConsole, NoConsole};
    for command in [
        &["goetia", "daemon", "install"][..],
        &["goetia", "daemon", "enable", "nightly"],
        &["goetia", "daemon", "disable", "nightly"],
    ] {
        for (flag, console, asking) in [
            (None, true, Yes),
            (None, false, No(NoConsole)),
            (Some("--interactive"), true, Yes),
            (Some("--interactive"), false, No(NoConsole)),
            (Some("--no-interactive"), true, No(Declined)),
            (Some("--no-interactive"), false, No(DeclinedWithoutConsole)),
        ] {
            let args: Vec<&str> = command.iter().copied().chain(flag).collect();
            assert_eq!(
                parse(&args).interactive_on(console),
                asking,
                "{args:?}, console {console}"
            );
        }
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
            parse(args).interactive_on(true),
            Asking::No(PromptAbsence::NoPrompt),
            "{args:?}"
        );
    }
}
