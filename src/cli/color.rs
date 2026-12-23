//! Whether goetia writes in colour: decided once, before anything is written, for stdout and stderr apart.

use std::ffi::{OsStr, OsString};

/// The flag's name, `--color`.
pub(crate) const COLOR_FLAG: &str = "color";

/// What `--color` asks for.
#[derive(clap::ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorWhen {
    #[default]
    Auto,
    Always,
    Never,
}

/// Whether a stream is written in colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Styling {
    Plain,
    Styled,
}

/// The environment variables that steer `--color=auto`. One that is set and empty counts as unset.
#[derive(Clone, Debug)]
pub struct ColorEnv {
    no_color: Option<OsString>,
    force_color: Option<OsString>,
    term: Option<OsString>,
}

impl ColorEnv {
    pub fn from_process() -> ColorEnv {
        let read = |name| std::env::var_os(name);
        ColorEnv::new(
            read("NO_COLOR").as_deref(),
            read("FORCE_COLOR").as_deref(),
            read("TERM").as_deref(),
        )
    }

    pub(crate) fn new(no_color: Option<&OsStr>, force_color: Option<&OsStr>, term: Option<&OsStr>) -> ColorEnv {
        let given = |value: Option<&OsStr>| value.filter(|value| !value.is_empty()).map(OsStr::to_owned);
        ColorEnv {
            no_color: given(no_color),
            force_color: given(force_color),
            term: given(term),
        }
    }
}

/// What `--color` says on the command line `args`, whose first item is the program's name.
///
/// Read apart from clap, because clap stops at `--help` or at the first argument it refuses, and what it writes then
/// obeys the flag too, wherever it stands. The last occurrence with a valid value counts, as clap has it for a line it
/// accepts.
pub fn color_when(args: &[OsString]) -> ColorWhen {
    let flag = format!("--{COLOR_FLAG}");
    let value = |text: &OsStr| <ColorWhen as clap::ValueEnum>::from_str(text.to_str()?, false).ok();

    let mut when = ColorWhen::default();
    let mut rest = args.iter().skip(1).take_while(|arg| *arg != "--").peekable();
    while let Some(arg) = rest.next() {
        let given = if *arg == *flag {
            rest.peek().and_then(|next| value(next))
        } else {
            arg.to_str()
                .and_then(|arg| arg.strip_prefix(&flag)?.strip_prefix('='))
                .and_then(|text| value(OsStr::new(text)))
        };
        when = given.unwrap_or(when);
    }
    when
}

/// What the flag, the variables and the stream come to, before the stream is asked whether it takes ANSI codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    Plain,
    /// In colour if the stream takes ANSI codes.
    IfAnsi,
    /// In colour whatever the stream is.
    Forced,
}

/// `--color=always` and `never` are obeyed. `auto` obeys `FORCE_COLOR`, then `NO_COLOR` (force-color.org,
/// no-color.org), and without them colours a terminal, except one whose `TERM` is `dumb`.
pub(crate) fn decide(when: ColorWhen, env: &ColorEnv, is_terminal: bool) -> Choice {
    match when {
        ColorWhen::Always => Choice::Forced,
        ColorWhen::Never => Choice::Plain,
        ColorWhen::Auto if env.force_color.is_some() => Choice::Forced,
        ColorWhen::Auto if env.no_color.is_some() => Choice::Plain,
        ColorWhen::Auto if is_terminal && env.term.as_deref() != Some(OsStr::new("dumb")) => Choice::IfAnsi,
        ColorWhen::Auto => Choice::Plain,
    }
}

/// Whether a stream shows ANSI codes as colour, or hands them on to a reader that may.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ansi {
    Taken,
    Refused,
}

pub(crate) fn styling(choice: Choice, ansi: Ansi) -> Styling {
    match (choice, ansi) {
        (Choice::Plain, _) | (Choice::IfAnsi, Ansi::Refused) => Styling::Plain,
        (Choice::IfAnsi, Ansi::Taken) | (Choice::Forced, _) => Styling::Styled,
    }
}

#[cfg(test)]
#[path = "color_tests.rs"]
mod color_tests;
