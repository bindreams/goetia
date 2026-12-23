//! Whether goetia writes in colour: decided once, before anything is written, for stdout and stderr apart.

use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal, Write};

#[cfg(not(windows))]
mod unix;
#[cfg(not(windows))]
use self::unix as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as platform;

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

/// `take_ansi` has the stream take ANSI codes if it can and says whether it does. It is called only when they may be
/// written.
pub(crate) fn styling(choice: Choice, take_ansi: impl FnOnce() -> bool) -> Styling {
    match choice {
        Choice::Plain => Styling::Plain,
        Choice::IfAnsi => {
            if take_ansi() {
                Styling::Styled
            } else {
                Styling::Plain
            }
        }
        Choice::Forced => {
            take_ansi();
            Styling::Styled
        }
    }
}

// The streams =========================================================================================================

/// Where goetia writes, and whether in colour.
pub struct Stream<'a> {
    pub(super) writer: &'a mut dyn Write,
    pub(super) styling: Styling,
}

impl<'a> Stream<'a> {
    pub fn new(writer: &'a mut dyn Write, styling: Styling) -> Self {
        Self { writer, styling }
    }

    pub fn plain(writer: &'a mut dyn Write) -> Self {
        Self::new(writer, Styling::Plain)
    }
}

/// This process's stdout and stderr.
pub struct StdStreams {
    out: (io::Stdout, Styling),
    err: (io::Stderr, Styling),
}

impl StdStreams {
    /// Decides for each of the two whether it is written in colour. On Windows, a console that is to show colour is
    /// made to handle ANSI codes, and stays so after goetia exits.
    pub fn open(when: ColorWhen, env: &ColorEnv) -> StdStreams {
        let (out, err) = (io::stdout(), io::stderr());
        let out_styling = styling_of(&out, when, env);
        let err_styling = styling_of(&err, when, env);
        StdStreams {
            out: (out, out_styling),
            err: (err, err_styling),
        }
    }

    /// stdout and stderr, for [`parse`](super::parse) and then for [`dispatch`](super::dispatch).
    pub fn split(&mut self) -> (Stream<'_>, Stream<'_>) {
        (
            Stream::new(&mut self.out.0, self.out.1),
            Stream::new(&mut self.err.0, self.err.1),
        )
    }
}

fn styling_of(stream: &(impl IsTerminal + platform::AsStream), when: ColorWhen, env: &ColorEnv) -> Styling {
    styling(decide(when, env, stream.is_terminal()), || platform::take_ansi(stream))
}

#[cfg(test)]
#[path = "color_tests.rs"]
mod color_tests;
