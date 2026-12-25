use std::path::PathBuf;

use super::*;
use crate::error::Error;
use crate::message::{Label, Styling};

/// What is printed under a message for `excerpts`, without the message's own indent.
fn printed(styling: Styling, excerpts: Vec<Excerpt>) -> String {
    let mut message = Message::new(Label::Info, |_| Ok(()));
    let bare = message.compose(styling);
    push_log_tail(&mut message, &LogTail(excerpts));
    message
        .compose(styling)
        .strip_prefix(&bare)
        .expect("the log is under the line")
        .lines()
        .map(|line| {
            let line = line
                .strip_prefix(crate::message::INDENT)
                .expect("every line is indented");
            format!("{line}\n")
        })
        .collect()
}

fn path() -> PathBuf {
    PathBuf::from("/var/log/x.log")
}

fn lines(lines: &[&[u8]]) -> Vec<Line> {
    lines
        .iter()
        .map(|line| Line::new(line.to_vec(), line.len() as u64))
        .collect()
}

fn file(gained: &[&[u8]]) -> Excerpt {
    Excerpt::File {
        path: path(),
        lines: lines(gained),
        emptied: false,
    }
}

fn journal(gained: &[&[u8]]) -> Excerpt {
    Excerpt::Journal {
        unit: "x.service".to_string(),
        lines: lines(gained),
    }
}

#[skuld::test]
fn each_place_has_a_header_and_its_lines_indented() {
    assert_eq!(
        printed(Styling::Plain, vec![journal(&[b"one", b"", b"two"]), file(&[b"three"])]),
        "Last lines of the journal for `x.service` since the start:\n    one\n    \n    two\n\
         Last lines of /var/log/x.log since the start:\n    three\n"
    );
}

#[skuld::test]
fn a_place_that_gained_nothing_is_one_line() {
    assert_eq!(
        printed(Styling::Plain, vec![file(&[]), journal(&[])]),
        "The log /var/log/x.log gained no lines during the start\n\
         The journal for `x.service` gained no lines during the start\n"
    );
}

#[skuld::test]
fn a_log_emptied_during_the_start_is_said_to_be() {
    let emptied = |gained: &[&[u8]]| Excerpt::File {
        path: path(),
        lines: lines(gained),
        emptied: true,
    };
    assert_eq!(
        printed(Styling::Plain, vec![emptied(&[b"one"]), emptied(&[])]),
        "Last lines of /var/log/x.log, which was emptied or replaced during the start:\n    one\n\
         The log /var/log/x.log was emptied or removed during the start\n"
    );
}

#[skuld::test]
fn a_place_with_no_log_and_one_that_cannot_be_read_are_one_line_each() {
    let no_log = Excerpt::NoLog(NoLog::NativeService { id: "x".to_string() });
    let no_program = Excerpt::NoLog(NoLog::BeforeProgram);
    let unread = Excerpt::Unread {
        place: LogPlace::File(path()),
        error: Box::new(Error::RawOs {
            os: std::io::Error::other("denied"),
        }),
    };
    assert_eq!(
        printed(Styling::Plain, vec![no_log, no_program, unread]),
        "Goetia keeps no log of `x`\nLaunchd keeps no output of a launch whose program did not run\n\
         The log /var/log/x.log could not be read: denied\n"
    );
}

/// The lines are a program's text, and the place is a manifest's: neither reaches the terminal as a control.
#[skuld::test]
fn the_block_is_escaped_and_never_styled() {
    for styling in [Styling::Plain, Styling::Styled] {
        let hostile = Excerpt::File {
            path: PathBuf::from("/a\nb.log"),
            lines: lines(&[b"\x1b[31mred\ta\rb \xff"]),
            emptied: false,
        };
        assert_eq!(
            printed(styling, vec![hostile]),
            "Last lines of /a\\u{a}b.log since the start:\n    \\u{1b}[31mred\ta\\u{d}b \u{fffd}\n",
            "{styling:?}"
        );
    }
}

#[skuld::test]
fn a_cut_line_says_how_much_was_left_out() {
    let cut = Excerpt::File {
        path: path(),
        lines: vec![Line {
            bytes: b"xxx".to_vec(),
            cut: Some(5904),
        }],
        emptied: false,
    };
    assert_eq!(
        printed(Styling::Plain, vec![cut]),
        "Last lines of /var/log/x.log since the start:\n    xxx... (5904 more bytes)\n"
    );
}
