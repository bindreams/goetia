use std::fmt::Write as _;

use super::*;
use crate::error::Pieces;

fn message(label: Label, body: &str) -> Message {
    Message::new(label, |sink| sink.write_str(body))
}

#[skuld::test]
fn each_label_has_its_word_and_colour() {
    for (label, plain, styled) in [
        (Label::Error, "[ERROR] No.\n", "\x1b[1m\x1b[31m[ERROR]\x1b[0m No.\n"),
        (
            Label::Warning,
            "[WARNING] No.\n",
            "\x1b[1m\x1b[33m[WARNING]\x1b[0m No.\n",
        ),
        (Label::Info, "[INFO] No.\n", "\x1b[1m\x1b[36m[INFO]\x1b[0m No.\n"),
    ] {
        assert_eq!(message(label, "no").compose(Styling::Plain), plain);
        assert_eq!(message(label, "no").compose(Styling::Styled), styled);
    }
}

#[cfg(feature = "cli")]
#[skuld::test]
fn only_the_label_and_the_word_hint_are_styled() {
    let mut message = message(Label::Warning, "it broke").hint("mend it");
    message.push_line(1, "a line");
    assert_eq!(
        message.compose(Styling::Styled),
        "\x1b[1m\x1b[33m[WARNING]\x1b[0m It broke.\n    a line\n\x1b[1m\x1b[32mHint:\x1b[0m Mend it.\n"
    );
}

/// Each write, apart.
pub(crate) struct Writes(pub(crate) Vec<String>);

impl io::Write for Writes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.push(String::from_utf8(bytes.to_vec()).unwrap());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[skuld::test]
fn a_message_is_one_write() {
    let message = message(Label::Error, "it broke \x1b").hint("mend it").hint("or not");
    for styling in [Styling::Plain, Styling::Styled] {
        let mut writes = Writes(Vec::new());
        write_notice(&mut writes, styling, &message).unwrap();
        assert_eq!(writes.0, [message.compose(styling)]);
    }
}

#[cfg(feature = "cli")]
#[skuld::test]
fn lines_are_indented_by_level() {
    let mut message = Message::new(Label::Error, |sink| {
        Pieces::new()
            .text("run these:")
            .line_break()
            .text("one")
            .line_break()
            .text("two")
            .write_to(sink)
    });
    message.push_line(1, "a header:");
    message.push_line(2, "a line");
    message.push_line(1, "said:\nmore");
    assert_eq!(
        message.compose(Styling::Plain),
        "[ERROR] Run these:\n    one\n    two\n    a header:\n        a line\n    said:\n        more\n"
    );
}

#[cfg(feature = "cli")]
#[skuld::test]
fn hints_come_after_the_block_one_to_a_line() {
    let mut message = message(Label::Error, "it broke").hint("mend it").hint("try `x` again:");
    message.push_line(1, "a line");
    assert_eq!(
        message.compose(Styling::Plain),
        "[ERROR] It broke.\n    a line\nHint: Mend it.\nHint: Try `x` again:\n"
    );
}

/// A hint is a sentence held without its period, so what it ends in does not say that it has one.
#[skuld::test]
fn a_hint_gets_its_period_after_a_bracket_or_a_quote() {
    for (hint, line) in [
        ("mend it (all of it)", "Mend it (all of it)."),
        ("write \"x\"", "Write \"x\"."),
        ("mend it.", "Mend it."),
        ("run this:", "Run this:"),
    ] {
        assert_eq!(
            message(Label::Error, "it broke").hint(hint).compose(Styling::Plain),
            format!("[ERROR] It broke.\nHint: {line}\n")
        );
    }
}

#[skuld::test]
fn the_first_letter_and_the_period() {
    let words = Pieces::new;
    for (pieces, expected) in [
        (words().text("it broke"), "It broke."),
        (words().text("it broke."), "It broke."),
        (words().text("it broke!"), "It broke!"),
        (words().text("broke it?"), "Broke it?"),
        (words().text("run this:"), "Run this:"),
        (words().text("it broke (again)"), "It broke (again)"),
        (
            words().text("normalized x from \"a\" to \"b\""),
            "Normalized x from \"a\" to \"b\"",
        ),
        (words().text("`x` broke"), "`x` broke."),
        (words().text("run `x`"), "Run `x`."),
        // A path is not goetia's to spell.
        (
            words().quoted("env/x.env").text(":3: no value"),
            "env/x.env:3: no value.",
        ),
        (words().text("could not open ").quoted("env/x"), "Could not open env/x"),
        // Nor is what another program or library said.
        (
            words().text("failed: ").cause(&io::Error::other("no luck")),
            "Failed: no luck",
        ),
        (words().quoted("no luck"), "no luck"),
        // The first line's end is the text's before the break.
        (
            words().text("make it").line_break().quoted("mkdir x"),
            "Make it.\n    mkdir x",
        ),
        (
            words().text("make it: ").quoted("no").line_break().text("really"),
            "Make it: no\n    really",
        ),
    ] {
        let message = Message::new(Label::Error, |sink| pieces.write_to(sink));
        assert_eq!(message.compose(Styling::Plain), format!("[ERROR] {expected}\n"));
    }
}

/// What a child wrote keeps its lines, and none of them starts at the left edge, where it could pass for a message.
#[skuld::test]
fn a_childs_stderr_is_indented_and_left_as_it_was_said() {
    use crate::error::Error;
    use crate::error::error_tests::exit_status;

    let e = Error::command(
        "systemctl show x",
        exit_status(1),
        b"first\r\n[ERROR] forged\x1b[2J\nlast",
    );
    let shown = Message::new(Label::Error, |sink| e.write_report(sink)).compose(Styling::Plain);
    let (line, rest) = shown.split_once('\n').unwrap();
    assert!(line.ends_with(": first\r"), "{line:?}");
    assert_eq!(rest, "    [ERROR] forged\\u{1b}[2J\n    last\n");
}

#[cfg(feature = "cli")]
#[skuld::test]
fn control_characters_are_escaped_in_every_part() {
    let hostile = "a\x1b[2J\rb\n[ERROR] forged";
    let strict = r"a\u{1b}[2J\u{d}b\u{a}[ERROR] forged";
    let laid_out = "a\\u{1b}[2J\\u{d}b\n            [ERROR] forged";
    for styling in [Styling::Plain, Styling::Styled] {
        let mut message = Message::new(Label::Error, |sink| {
            Pieces::new().text(hostile).quoted(hostile).write_to(sink)
        })
        .hint(hostile);
        message.push_line(2, hostile);
        let text = message.compose(styling);
        let after_codes = text.replace("\x1b[1m\x1b[31m", "").replace("\x1b[1m\x1b[32m", "");
        assert_eq!(
            after_codes.replace("\x1b[0m", ""),
            format!(
                "[ERROR] A{}{strict}\n        {laid_out}\nHint: A{}.\n",
                &strict[1..],
                &strict[1..]
            ),
            "{styling:?}"
        );
    }
}

#[skuld::test]
fn a_notice_is_labelled_escaped_and_one_write() {
    let message = Message::said(Label::Info, "waiting for a\n[ERROR] forged\x1b[2J").hint("wait");
    let mut writes = Writes(Vec::new());

    write_notice(&mut writes, Styling::Plain, &message).unwrap();

    assert_eq!(
        writes.0,
        ["[INFO] Waiting for a\\u{a}[ERROR] forged\\u{1b}[2J.\nHint: Wait.\n"]
    );
}

/// goetia's work does not depend on what it says of it: a stderr that is closed or full ends nothing.
#[skuld::test]
fn a_notice_that_cannot_be_written_is_dropped() {
    let message = Message::said(Label::Info, "it broke");
    // A slice takes no more than its length.
    let mut full: &mut [u8] = &mut [];
    write_notice(&mut full, Styling::Plain, &message).expect_err("nothing fits");

    notice_to(&mut full, &message);
}

/// The line break is the notice's own: it goes where the notice goes.
#[skuld::test]
fn a_notice_after_an_open_line_starts_a_line_of_its_own() {
    let message = || Message::said(Label::Info, "it broke");
    assert_eq!(
        message().after_a_line(true).compose(Styling::Plain),
        "\n[INFO] It broke.\n"
    );
    assert_eq!(
        message().after_a_line(false).compose(Styling::Plain),
        "[INFO] It broke.\n"
    );
}

/// The styling is asked for at the first notice and not before: on Windows, to ask changes the console's mode.
#[skuld::test]
fn a_notice_is_plain_until_main_says_otherwise() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let styling = NoticeStyling::new();
    assert_eq!(styling.get(), Styling::Plain);

    let asked = Arc::new(AtomicUsize::new(0));
    let asks = Arc::clone(&asked);
    styling.set(move || {
        asks.fetch_add(1, Ordering::SeqCst);
        Styling::Styled
    });
    assert_eq!(asked.load(Ordering::SeqCst), 0, "no notice was written yet");

    assert_eq!((styling.get(), styling.get()), (Styling::Styled, Styling::Styled));
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}
