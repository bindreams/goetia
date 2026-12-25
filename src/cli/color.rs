//! Whether goetia writes in colour, for stdout and stderr apart.

use std::cell::LazyCell;
use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal, Write};
use std::ops::Deref;

pub use crate::message::Styling;

#[cfg(not(windows))]
mod unix;
#[cfg(not(windows))]
use self::unix as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as platform;

pub(crate) const COLOR_FLAG: &str = "color";

/// What `--color` asks for.
#[derive(clap::ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorWhen {
    #[default]
    Auto,
    Always,
    Never,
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

/// A styling that is found out when it is first read, and stays.
pub(crate) type LazyStyling = LazyCell<Styling, Box<dyn FnOnce() -> Styling>>;

/// `take_ansi` has the stream take ANSI codes if it can and says whether it does. It is called when the styling is first
/// read, and only when the codes may be written.
pub(crate) fn styling(choice: Choice, take_ansi: impl FnOnce() -> bool + 'static) -> LazyStyling {
    LazyCell::new(Box::new(move || chosen(choice, take_ansi)))
}

fn chosen(choice: Choice, take_ansi: impl FnOnce() -> bool) -> Styling {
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
    pub(crate) writer: &'a mut dyn Write,
    styling: &'a dyn Deref<Target = Styling>,
}

impl<'a> Stream<'a> {
    pub fn new(writer: &'a mut dyn Write, styling: Styling) -> Self {
        let styling: &dyn Deref<Target = Styling> = match styling {
            Styling::Plain => &&Styling::Plain,
            Styling::Styled => &&Styling::Styled,
        };
        Self { writer, styling }
    }

    fn lazy(writer: &'a mut dyn Write, styling: &'a LazyStyling) -> Self {
        Self { writer, styling }
    }

    pub fn plain(writer: &'a mut dyn Write) -> Self {
        Self::new(writer, Styling::Plain)
    }

    /// Whether the text about to be written is in colour. Read it only for text that has a colour: the first read may
    /// change the console's mode.
    pub(crate) fn styling(&self) -> Styling {
        **self.styling
    }
}

/// This process's stdout and stderr.
pub struct StdStreams {
    out: (io::Stdout, LazyStyling),
    err: (io::Stderr, LazyStyling),
}

impl StdStreams {
    /// Settles for each of the two whether it may be written in colour. On Windows, a console is made to handle ANSI
    /// codes at the first write in colour, and stays so after goetia exits.
    pub fn open(when: ColorWhen, env: &ColorEnv) -> StdStreams {
        StdStreams {
            out: (io::stdout(), styling_of(io::stdout(), when, env)),
            err: (io::stderr(), styling_of(io::stderr(), when, env)),
        }
    }

    /// stdout and stderr, for [`parse`](super::parse) and then for [`dispatch`](super::dispatch).
    pub fn split(&mut self) -> (Stream<'_>, Stream<'_>) {
        let (out, err) = (&mut self.out, &mut self.err);
        (Stream::lazy(&mut out.0, &out.1), Stream::lazy(&mut err.0, &err.1))
    }
}

/// Colours the notices the library writes to stderr itself as [`StdStreams`] colours stderr. For a program's `main`,
/// once: a library's caller that does not call it gets them plain.
pub fn style_notices(when: ColorWhen, env: &ColorEnv) {
    let choice = decide(when, env, io::stderr().is_terminal());
    crate::message::style_notices(move || chosen(choice, || platform::take_ansi(&io::stderr())));
}

fn styling_of(stream: impl IsTerminal + platform::AsStream + 'static, when: ColorWhen, env: &ColorEnv) -> LazyStyling {
    let choice = decide(when, env, stream.is_terminal());
    styling(choice, move || platform::take_ansi(&stream))
}

#[cfg(test)]
#[path = "color_tests.rs"]
mod color_tests;
