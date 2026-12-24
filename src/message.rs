//! A message goetia writes to stderr for a person: a labelled line, what belongs under it, and hints.
//!
//! [`Message`] is composed whole and written with one write, so that what another thread or program writes lands
//! between two messages and not inside one. It takes its text through a [`Sink`], which escapes it.

use std::fmt;
use std::io;

use anstyle::{AnsiColor, Style};

#[cfg(feature = "cli")]
use crate::error::escape_keeping_layout;
use crate::error::{Line, Sink, Voice, escape};

/// Whether a stream is written in colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Styling {
    Plain,
    Styled,
}

/// What a message is, said by the word it starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Label {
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
    /// Each one line.
    hints: Vec<String>,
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
        };
        hints.iter().fold(message, |message, hint| message.hint(hint))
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
    pub(crate) fn hint(mut self, text: &str) -> Message {
        self.hints.push(sentence(&escape(text), Voice::Goetia, Voice::Goetia));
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

/// Writes `message` to `out` with one write.
pub(crate) fn write_notice(out: &mut dyn io::Write, styling: Styling, message: &Message) -> io::Result<()> {
    out.write_all(message.compose(styling).as_bytes())
}

#[cfg(test)]
#[path = "message_tests.rs"]
mod message_tests;
