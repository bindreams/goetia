use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::rc::Rc;

use clap::Parser as _;
use clap::error::ErrorKind;

use super::*;
use crate::cli::Cli;
use crate::cli::messages::print_labeled;
use crate::error::EscapedStream;
use crate::message::Label;

fn args(line: &[&str]) -> Vec<OsString> {
    std::iter::once("goetia")
        .chain(line.iter().copied())
        .map(OsString::from)
        .collect()
}

#[skuld::test]
fn the_flag_the_variables_and_the_terminal_decide() {
    use Choice::{Forced, IfAnsi, Plain};
    use ColorWhen::{Always, Auto, Never};

    // (--color, NO_COLOR, FORCE_COLOR, TERM, is a terminal, the choice)
    for (when, no_color, force_color, term, is_terminal, choice) in [
        (Auto, None, None, None, true, IfAnsi),
        (Auto, None, None, Some("xterm-256color"), true, IfAnsi),
        (Auto, None, None, None, false, Plain),
        // The flag beats both variables.
        (Always, Some("1"), None, None, false, Forced),
        (Always, None, None, Some("dumb"), false, Forced),
        (Never, None, Some("1"), None, true, Plain),
        // Whatever a variable's value is, unless it is empty.
        (Auto, Some("1"), None, None, true, Plain),
        (Auto, Some("0"), None, None, true, Plain),
        (Auto, Some(""), None, None, true, IfAnsi),
        (Auto, None, Some("1"), None, false, Forced),
        (Auto, None, Some("0"), None, false, Forced),
        (Auto, None, Some("false"), None, false, Forced),
        (Auto, None, Some(""), None, false, Plain),
        // FORCE_COLOR beats NO_COLOR.
        (Auto, Some("1"), Some("1"), None, true, Forced),
        (Auto, Some("1"), Some(""), None, true, Plain),
        // A terminal that shows no colour.
        (Auto, None, None, Some("dumb"), true, Plain),
        (Auto, None, Some("1"), Some("dumb"), true, Forced),
    ] {
        let env = ColorEnv::new(
            no_color.map(OsStr::new),
            force_color.map(OsStr::new),
            term.map(OsStr::new),
        );
        assert_eq!(
            decide(when, &env, is_terminal),
            choice,
            "--color={when:?} NO_COLOR={no_color:?} FORCE_COLOR={force_color:?} TERM={term:?} terminal={is_terminal}"
        );
    }
}

#[skuld::test]
fn a_forced_stream_is_styled_even_where_ansi_is_refused() {
    for (choice, takes_ansi, styled) in [
        (Choice::IfAnsi, true, Styling::Styled),
        (Choice::IfAnsi, false, Styling::Plain),
        (Choice::Forced, true, Styling::Styled),
        (Choice::Forced, false, Styling::Styled),
    ] {
        assert_eq!(*styling(choice, move || takes_ansi), styled, "{choice:?}, {takes_ansi}");
    }
    // Asking a console turns its handling of the codes on, which a plain stream has no use for.
    assert_eq!(*styling(Choice::Plain, || panic!("asked")), Styling::Plain);
}

/// Asking a console changes its mode for every program on it, so a stream is asked at its first text in colour and not
/// before, and only once: that answer holds for what is written after it.
#[skuld::test]
fn a_stream_is_asked_once_at_its_first_text_in_colour() {
    for (choice, takes_ansi, styled) in [
        (Choice::IfAnsi, true, true),
        (Choice::IfAnsi, false, false),
        (Choice::Forced, false, true),
    ] {
        let context = format!("{choice:?}, {takes_ansi}");
        let asked = Rc::new(Cell::new(0));
        let count = Rc::clone(&asked);
        let lazy = styling(choice, move || {
            count.set(count.get() + 1);
            takes_ansi
        });
        let label = if styled {
            "\x1b[1m\x1b[31m[ERROR]\x1b[0m"
        } else {
            "[ERROR]"
        };

        let mut written = Vec::new();
        let mut stream = EscapedStream::from(Stream::lazy(&mut written, &lazy));
        writeln!(stream, "frpc: started").unwrap();
        stream.flush().unwrap();
        assert_eq!(asked.get(), 0, "{context}: plain text");
        for _ in 0..2 {
            print_labeled(&mut stream, Label::Error, None, |sink| sink.write_str("no"));
            assert_eq!(asked.get(), 1, "{context}");
        }
        drop(stream);
        let text = String::from_utf8(written).unwrap();
        assert_eq!(text, format!("frpc: started\n{label} No.\n{label} No.\n"), "{context}");

        // `main` hands the streams out twice, to `parse` and to `dispatch`.
        let mut written = Vec::new();
        let mut stream = EscapedStream::from(Stream::lazy(&mut written, &lazy));
        print_labeled(&mut stream, Label::Error, None, |sink| sink.write_str("no"));
        assert_eq!(asked.get(), 1, "{context}: handed out again");
    }
}

/// Help and usage errors ask only the stream they go to, and only if they have a colour to write.
#[skuld::test]
fn help_and_a_usage_error_ask_the_stream_they_are_written_to_in_colour() {
    for (line, asked_out, asked_err) in [
        (&["--help"][..], 1, 0),
        (&["daemon", "bogus"], 0, 1),
        // clap gives it no colour.
        (&["--version"], 0, 0),
        // Written plain, because of the code that was typed.
        (&["daemon", "x\x1b[2Jy"], 0, 0),
        (&["daemon", "list"], 0, 0),
    ] {
        let asked = [(); 2].map(|()| Rc::new(Cell::new(0)));
        let [out_styling, err_styling] = asked.clone().map(|asked| {
            styling(Choice::IfAnsi, move || {
                asked.set(asked.get() + 1);
                true
            })
        });
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let _ = crate::cli::parse(
            args(line),
            Stream::lazy(&mut out, &out_styling),
            Stream::lazy(&mut err, &err_styling),
        );
        assert_eq!(asked.map(|asked| asked.get()), [asked_out, asked_err], "{line:?}");
    }
}

#[skuld::test]
fn color_is_read_off_the_command_line_wherever_it_is_written() {
    use ColorWhen::{Always, Auto, Never};

    for (line, when) in [
        (&["daemon", "list"][..], Auto),
        (&["--color=never", "daemon", "list"], Never),
        (&["--color", "never", "daemon", "list"], Never),
        (&["daemon", "list", "--color=always"], Always),
        (&["daemon", "list", "--color", "always"], Always),
        (&["-h", "--color=never"], Never),
        (&["--help", "--color=always"], Always),
        (&["daemon", "bogus", "--nosuchflag", "--color=never"], Never),
        (&["--color=always", "daemon", "--color=never", "list"], Never),
        // The last one that says something.
        (&["--color=never", "--color=bad"], Never),
        (&["--color=bad"], Auto),
        (&["--color"], Auto),
        (&["--color", "--color=never"], Never),
        // Neither what follows `--`, nor a flag's value, nor a near miss is read as the flag.
        (&["daemon", "stop", "--", "--color=never"], Auto),
        (&["daemon", "show", "-f=--color=never"], Auto),
        (&["daemon", "show", "--file=--color=never"], Auto),
        (&["--colors=never"], Auto),
        (&["--color=Never"], Auto),
    ] {
        assert_eq!(color_when(&args(line)), when, "{line:?}");
    }
    // A program's own name is no flag.
    assert_eq!(color_when(&["--color=never".into()]), Auto);
}

/// goetia reads `--color` before clap does, so that help and usage errors obey it: on a line clap accepts, the
/// two agree.
#[skuld::test]
fn the_scan_reads_what_clap_reads() {
    for line in [
        &["daemon", "show"][..],
        &["--color=always", "daemon", "show"],
        &["--color", "always", "daemon", "show"],
        &["daemon", "show", "--color=never"],
        &["daemon", "show", "--color", "never"],
        &["daemon", "stop", "--color", "auto", "never"],
        &["daemon", "stop", "--", "--color=never"],
        // Given at two levels, the last one counts.
        &["--color=always", "daemon", "show", "--color=never"],
        &["--color=never", "daemon", "--color=always", "show"],
    ] {
        let args = args(line);
        let cli = Cli::try_parse_from(&args).unwrap_or_else(|e| panic!("{line:?}: {e}"));
        assert_eq!(color_when(&args), cli.color, "{line:?}");
    }

    // Twice at one level is a usage error, written as the last one says.
    let twice = args(&["daemon", "show", "--color=always", "--color=never"]);
    let refused = Cli::try_parse_from(&twice).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::ArgumentConflict);
    assert_eq!(color_when(&twice), ColorWhen::Never);
}

/// A variable whose value is not UTF-8 counts as set.
#[cfg(unix)]
#[skuld::test]
fn a_variable_that_is_not_utf_8_is_set() {
    use std::os::unix::ffi::OsStrExt as _;

    let env = ColorEnv::new(Some(OsStr::from_bytes(b"\xff")), None, None);
    assert_eq!(decide(ColorWhen::Auto, &env, true), Choice::Plain);
}
