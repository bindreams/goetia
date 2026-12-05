use clap::Parser as _;

use crate::cli::Cli;

fn parse(args: &[&str]) -> Cli {
    Cli::try_parse_from(args).unwrap_or_else(|e| panic!("parse {args:?}: {e}"))
}

/// Each command that can need a password takes the flags; with neither, it asks exactly when on a terminal.
#[skuld::test]
fn the_flags_decide_and_without_them_the_terminal_does() {
    for command in [
        &["goetia", "daemon", "install"][..],
        &["goetia", "daemon", "enable", "nightly"],
        &["goetia", "daemon", "disable", "nightly"],
    ] {
        for terminal in [false, true] {
            let with = |flag: Option<&str>| {
                let args: Vec<&str> = command.iter().copied().chain(flag).collect();
                parse(&args).interactive_on(terminal)
            };
            assert!(
                with(Some("--interactive")),
                "{command:?} --interactive, terminal {terminal}"
            );
            assert!(
                !with(Some("--no-interactive")),
                "{command:?} --no-interactive, terminal {terminal}"
            );
            assert_eq!(with(None), terminal, "{command:?}, terminal {terminal}");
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
    assert!(!parse(&["goetia", "daemon", "start", "nightly"]).interactive_on(true));
    assert!(!parse(&["goetia", "daemon", "list"]).interactive_on(true));
}
