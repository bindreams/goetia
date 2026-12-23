use std::io;

use super::read_password;
use crate::error::PromptError;

const MESSAGE: &str = "Password:";

/// What a console that reads `units`, and no more, gives the ask, and what the person sees. A read past them fails.
fn typed(units: &[u16]) -> (Result<String, PromptError>, String) {
    let mut units = units.iter().copied();
    let mut shown = String::new();
    let answer = read_password(
        MESSAGE,
        || units.next().ok_or_else(|| io::Error::other("nothing more is typed")),
        |text| {
            shown.push_str(text);
            Ok(())
        },
    );
    assert_eq!(units.next(), None, "a key was typed after the answer");
    (answer, shown)
}

fn keys(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// Each case types its keys and then Enter: the password, and what is shown between the prompt and the end of its
/// line.
#[skuld::test]
fn enter_submits_what_was_typed_and_a_star_is_shown_per_character() {
    for (case, typed_keys, password, stars) in [
        ("characters", keys("aB 1"), "aB 1", "****"),
        ("letters of another layout", keys("пароль"), "пароль", "******"),
        ("a character of two units", keys("a\u{1F511}"), "a\u{1F511}", "**"),
        ("Backspace", keys("ab\u{8}c"), "ac", "**\u{8} \u{8}*"),
        ("Ctrl+Backspace", keys("ab\u{7F}c"), "ac", "**\u{8} \u{8}*"),
        (
            "Backspace over two units",
            keys("a\u{1F511}\u{8}"),
            "a",
            "**\u{8} \u{8}",
        ),
        ("Backspace on an empty line", keys("\u{8}a"), "a", "*"),
        // Every control character with no meaning here: the others of Ctrl+letter, Tab, Ctrl+Enter, a C1 one.
        (
            "control characters",
            keys("a\u{0}\u{1}\u{2}\u{5}\u{6}\u{7}\t\n\u{B}\u{C}\u{E}\u{F}\u{10}\u{16}\u{1A}\u{1C}\u{1F}\u{85}b"),
            "ab",
            "**",
        ),
        ("half a pair, then a character", vec![0xD83D, 0x61], "a", "*"),
        ("the other half alone", vec![0xDD11, 0x61], "a", "*"),
        (
            "two first halves, then the second",
            vec![0xD83D, 0xD83D, 0xDD11],
            "\u{1F511}",
            "*",
        ),
        ("half a pair, then Enter", vec![0x61, 0xD83D], "a", "*"),
    ] {
        let mut units = typed_keys;
        units.push(0x0D);

        let (answer, shown) = typed(&units);

        assert_eq!(answer.unwrap(), password, "{case}");
        assert_eq!(shown, format!("Password: {stars}\r\n"), "{case}");
    }
}

/// A stray Enter would register a daemon whose every logon fails, so an empty line is refused and asked again.
#[skuld::test]
fn an_empty_line_is_refused_and_asked_again() {
    let (answer, shown) = typed(&keys("\ra\u{8}\rx\r"));

    assert_eq!(answer.unwrap(), "x");
    let refused = "a password is required\r\nPassword: ";
    assert_eq!(shown, format!("Password: \r\n{refused}*\u{8} \u{8}\r\n{refused}*\r\n"));
}

/// Ctrl+C, Ctrl+D and Esc end the ask at once, whatever was typed, and leave the cursor on a new line.
#[skuld::test]
fn ctrl_c_interrupts_and_ctrl_d_or_esc_cancels() {
    let (answer, shown) = typed(&keys("a\u{3}"));
    assert!(matches!(answer, Err(PromptError::Interrupted)), "{answer:?}");
    assert_eq!(shown, "Password: *\r\n");

    for (key, unit) in [("Ctrl+D", 0x04), ("Esc", 0x1B)] {
        let (answer, shown) = typed(&[0x61, unit]);
        assert!(matches!(answer, Err(PromptError::Cancelled)), "{key}: {answer:?}");
        assert_eq!(shown, "Password: *\r\n", "{key}");
    }
}

/// A console that cannot be read, or a star that cannot be shown, fails the ask with that error and leaves the cursor on
/// a new line, where the command's own error goes.
#[skuld::test]
fn a_failed_read_or_star_fails_the_ask_and_ends_its_line() {
    let (answer, shown) = typed(&keys("a"));
    let Err(PromptError::Failed(cause)) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(cause.to_string(), "nothing more is typed");
    assert_eq!(shown, "Password: *\r\n");

    let mut shown = String::new();
    let answer = read_password(
        MESSAGE,
        || Ok(u16::from(b'a')),
        |text| match text {
            "*" => Err(io::Error::other("no star can be shown")),
            text => {
                shown.push_str(text);
                Ok(())
            }
        },
    );
    let Err(PromptError::Failed(cause)) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(cause.to_string(), "no star can be shown");
    assert_eq!(shown, "Password: \r\n");
}

/// When the line cannot be ended after a failed read either, the read's error is the one reported.
#[skuld::test]
fn a_failed_read_is_reported_over_a_failed_end_of_its_line() {
    let answer = read_password(
        MESSAGE,
        || Err(io::Error::other("nothing is typed")),
        |text| match text {
            "\r\n" => Err(io::Error::other("nothing can be shown")),
            _ => Ok(()),
        },
    );
    let Err(PromptError::Failed(cause)) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(cause.to_string(), "nothing is typed");
}

/// A prompt that cannot be shown fails the ask, unless the person interrupted it: that stops the command whatever
/// else failed.
#[skuld::test]
fn a_failed_write_fails_the_ask_unless_it_was_interrupted() {
    let ask = |units: &str, writes: usize| {
        let mut units = units.encode_utf16();
        let mut left = writes;
        read_password(
            MESSAGE,
            || Ok(units.next().expect("a key")),
            |_| {
                left = left
                    .checked_sub(1)
                    .ok_or_else(|| io::Error::other("nothing can be shown"))?;
                Ok(())
            },
        )
    };
    // The writes that work: none, the prompt, the prompt and the star.
    for (units, writes) in [("", 0), ("a", 1), ("a\r", 2), ("\u{4}", 1)] {
        let answer = ask(units, writes);
        let Err(PromptError::Failed(cause)) = answer else {
            panic!("{units:?} after {writes}: {answer:?}")
        };
        assert_eq!(cause.to_string(), "nothing can be shown", "{units:?} after {writes}");
    }
    let answer = ask("\u{3}", 1);
    assert!(matches!(answer, Err(PromptError::Interrupted)), "{answer:?}");
}
