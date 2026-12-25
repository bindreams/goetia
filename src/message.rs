//! A message goetia writes to stderr for a person: a labelled line, what belongs under it, and hints.
//!
//! [`Message`] is composed whole and written with one write, so that what another thread or program writes lands
//! between two messages and not inside one. It takes its text through a [`Sink`], which escapes it.

use std::fmt;
use std::io;
use std::sync::{LazyLock, OnceLock};

use anstyle::{AnsiColor, Style};

#[cfg(feature = "cli")]
use crate::error::escape_keeping_layout;
use crate::error::{Hint, Line, Pieces, Sink, Voice, escape};

/// Whether a stream is written in colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Styling {
    Plain,
    #[cfg_attr(not(feature = "cli"), allow(dead_code))]
    Styled,
}

/// What a message is, said by the word it starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Label {
    #[cfg_attr(not(feature = "cli"), allow(dead_code))]
    Error,
    Warning,
    Info,
}

impl Label {
    fn word(self) -> &'static str {
        match self {
            Label::Error => "[ERROR]",
            Label::Warning => "[WARNING]",
            Label::Info => "[INFO]",
        }
    }

    pub(crate) const fn style(self) -> Style {
        match self {
            Label::Error => AnsiColor::Red.on_default().bold(),
            Label::Warning => AnsiColor::Yellow.on_default().bold(),
            Label::Info => AnsiColor::Cyan.on_default().bold(),
        }
    }
}

const HINT: &str = "Hint:";
const HINT_STYLE: Style = AnsiColor::Green.on_default().bold();

/// How much each level under a message's first line is indented by.
pub(crate) const INDENT: &str = "    ";

/// One message, its text escaped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Message {
    label: Label,
    /// The text after the label. A line feed in it is layout: the lines after the first are indented.
    body: String,
    /// Whole lines, indented, between the body and the hints.
    block: String,
    /// Each one line, and its commands under it, indented.
    hints: Vec<String>,
    /// Whether what was written before it left its line open.
    ends_a_line: bool,
}

impl Message {
    /// `label`, what `body` writes, and the hints of the errors it writes. goetia's own words are made a sentence: see
    /// [`sentence`].
    pub(crate) fn new(label: Label, body: impl FnOnce(&mut Sink) -> fmt::Result) -> Message {
        let Line {
            text,
            first,
            last,
            hints,
        } = Line::of(body);
        let body = match text.split_once('\n') {
            Some((line, rest)) => format!("{}\n{rest}", sentence(line, first, last)),
            None => sentence(&text, first, last),
        };
        let message = Message {
            label,
            body,
            block: String::new(),
            hints: Vec::new(),
            ends_a_line: false,
        };
        hints.iter().fold(message, Message::with_hint)
    }

    /// [`new`](Message::new) of a message made of `pieces`.
    pub(crate) fn of(label: Label, pieces: &Pieces) -> Message {
        Message::new(label, |sink| pieces.write_to(sink))
    }

    /// [`new`](Message::new) of a message that is goetia's own words.
    pub(crate) fn said(label: Label, text: impl Into<String>) -> Message {
        Message::of(label, &Pieces::new().text(text.into()))
    }

    /// The message after a text that may share its terminal and, if `left_open`, did not end its line.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn after_a_line(mut self, left_open: bool) -> Message {
        self.ends_a_line = left_open;
        self
    }

    /// Adds `text` under the message, `level` levels in. Its line feeds and tabs are kept, and each line after its
    /// first is one level further in.
    #[cfg(feature = "cli")]
    pub(crate) fn push_line(&mut self, level: usize, text: &str) {
        let text = escape_keeping_layout(&format!("{text}\n"));
        let line = text.strip_suffix('\n').unwrap_or(&text);
        self.block.push_str(&INDENT.repeat(level));
        self.block.push_str(&indented(line, level + 1));
        self.block.push('\n');
    }

    /// Adds a hint: a sentence of goetia's, on a line of its own after everything else.
    #[cfg_attr(not(any(feature = "cli", target_os = "linux", windows)), allow(dead_code))]
    pub(crate) fn hint(self, text: &str) -> Message {
        self.with_hint(&Hint::new(text))
    }

    /// [`hint`](Message::hint), and the commands of `hint` under it.
    fn with_hint(mut self, hint: &Hint) -> Message {
        let mut lines = sentence(&escape(&hint.text), Voice::Goetia, Voice::Goetia);
        for command in hint.commands.iter() {
            lines.push('\n');
            lines.push_str(INDENT);
            lines.push_str(&escape(command));
        }
        self.hints.push(lines);
        self
    }

    /// The whole text. Only the label and `Hint:` have a colour.
    pub(crate) fn compose(&self, styling: Styling) -> String {
        let styled = |style: Style, text: &str| match styling {
            Styling::Plain => text.to_owned(),
            Styling::Styled => format!("{style}{text}{style:#}"),
        };
        let mut out = format!(
            "{} {}\n{}",
            styled(self.label.style(), self.label.word()),
            indented(&self.body, 1),
            self.block
        );
        for hint in &self.hints {
            out.push_str(&format!("{} {hint}\n", styled(HINT_STYLE, HINT)));
        }
        if self.ends_a_line {
            out.insert(0, '\n');
        }
        out
    }
}

/// `text` with what follows each of its line feeds `level` levels in.
fn indented(text: &str, level: usize) -> String {
    text.replace('\n', &format!("\n{}", INDENT.repeat(level)))
}

/// `line` with its first letter in upper case if goetia's own words come `first`, and with a period if they come `last`
/// and do not end the line already. A path, or what another program or library says, stays as it is.
fn sentence(line: &str, first: Voice, last: Voice) -> String {
    let mut chars = line.chars();
    let mut text = match (first, chars.next()) {
        (Voice::Goetia, Some(letter)) => format!("{}{}", letter.to_ascii_uppercase(), chars.as_str()),
        _ => line.to_owned(),
    };
    if last == Voice::Goetia && !text.ends_with(['.', '!', '?', ':', ')', '"']) {
        text.push('.');
    }
    text
}

// Notices =============================================================================================================

/// The styling of this process's stderr for the messages the library writes itself. Plain until the program that owns
/// the process says otherwise.
struct NoticeStyling(OnceLock<LazyLock<Styling, Box<dyn FnOnce() -> Styling + Send>>>);

static NOTICES: NoticeStyling = NoticeStyling::new();

impl NoticeStyling {
    const fn new() -> Self {
        Self(OnceLock::new())
    }

    #[cfg(any(feature = "cli", test))]
    fn set(&self, styling: impl FnOnce() -> Styling + Send + 'static) {
        let first = self.0.set(LazyLock::new(Box::new(styling))).is_ok();
        debug_assert!(first, "the styling of the notices is set once, by the program's `main`");
    }

    fn get(&self) -> Styling {
        self.0.get().map_or(Styling::Plain, |styling| **styling)
    }
}

/// Has every notice of this process written as `styling` says, which is asked at the first one: to ask may change the
/// console's mode.
#[cfg(feature = "cli")]
pub(crate) fn style_notices(styling: impl FnOnce() -> Styling + Send + 'static) {
    NOTICES.set(styling);
}

/// Whether a notice about to be written to stderr is in colour.
pub(crate) fn notice_styling() -> Styling {
    NOTICES.get()
}

/// Writes `message` to this process's stderr. A failed write is ignored: `eprintln!` would panic on one, and no notice
/// decides what goetia does.
pub(crate) fn notice(message: &Message) {
    let _ = write_notice(&mut io::stderr(), notice_styling(), message);
}

/// Writes `message` to `out` with one write.
pub(crate) fn write_notice(out: &mut dyn io::Write, styling: Styling, message: &Message) -> io::Result<()> {
    out.write_all(message.compose(styling).as_bytes())
}

#[cfg(test)]
#[path = "message_tests.rs"]
mod message_tests;
