use super::{
    Label, UndeterminedEntry, print_error, print_labeled, print_undetermined_warnings, print_unusable_warnings,
    print_warnings, require_elevation, state_str,
};
use crate::cli::Styling;
use crate::error::{Error, EscapedStream, Reason};
use crate::manager::{Excerpt, LogTail, NoLog, State};
use crate::spec::{Id, Warning};

fn rendered(id: Option<Id>) -> String {
    let warnings = [Warning {
        id,
        message: "a message".to_string(),
    }];
    let mut out: Vec<u8> = Vec::new();
    print_warnings(&warnings, &mut EscapedStream::new(&mut out, Styling::Plain));
    String::from_utf8(out).expect("print_warnings writes utf-8")
}

#[skuld::test]
fn a_daemons_warning_is_printed_with_its_id() {
    let id = Id::try_from("frpc").expect("`frpc` is a valid id");
    assert_eq!(rendered(Some(id)), "warning: frpc: a message\n");
}

#[skuld::test]
fn a_manifest_level_warning_is_printed_with_no_id() {
    // `Warning::id` became `Option<Id>` for the drive-relative `-f`
    // advisory, which belongs to no daemon. Byte-exact, because the whole
    // of this arm is the absence of a prefix.
    assert_eq!(rendered(None), "warning: a message\n");
}

#[skuld::test]
fn a_subcommand_that_needs_elevation_is_named_in_backticks() {
    let mut err: Vec<u8> = Vec::new();

    assert!(
        require_elevation(
            "daemon install",
            &|| false,
            &mut EscapedStream::new(&mut err, Styling::Plain)
        )
        .is_err()
    );

    assert_eq!(
        String::from_utf8(err).unwrap(),
        "error: `daemon install` requires elevation (root/Administrator): re-run as root or Administrator\n"
    );
}

#[skuld::test]
fn a_warning_is_printed_with_control_and_direction_characters_escaped() {
    let warnings = [Warning {
        id: None,
        message: "manifest directory `-f a\nb\u{202e}`".to_string(),
    }];
    let mut out: Vec<u8> = Vec::new();
    print_warnings(&warnings, &mut EscapedStream::new(&mut out, Styling::Plain));
    assert_eq!(
        String::from_utf8(out).unwrap(),
        concat!(r"warning: manifest directory `-f a\u{a}b\u{202e}`", "\n")
    );
}

/// A service name read back from the manager, and the reason goetia gives for it, are text from
/// outside: the same sink rule as any other warning.
#[skuld::test]
fn an_unusable_or_undetermined_entry_is_printed_with_control_and_direction_characters_escaped() {
    let mut out: Vec<u8> = Vec::new();
    let unusable = std::collections::BTreeMap::from([("a\nb".to_string(), Reason::said("why\u{1b}[0m"))]);
    print_unusable_warnings(&unusable, &mut EscapedStream::new(&mut out, Styling::Plain));
    let undetermined = [
        UndeterminedEntry {
            name: Some("c\u{202e}d".to_string()),
            reason: Reason::said("no\u{2028}pe"),
        },
        UndeterminedEntry {
            name: None,
            reason: Reason::said("all\rgone"),
        },
    ];
    print_undetermined_warnings(&undetermined, &mut EscapedStream::new(&mut out, Styling::Plain));
    assert_eq!(
        String::from_utf8(out).unwrap(),
        concat!(
            r"warning: a\u{a}b: installed but unusable: why\u{1b}[0m",
            "\n",
            r"warning: c\u{202e}d: installation state could not be determined: no\u{2028}pe",
            "\n",
            r"warning: all\u{d}gone",
            "\n",
        )
    );
}

/// The index feeds `--json`, which takes the exact text: it holds a reason as it is, and
/// the sinks that print it escape.
#[skuld::test]
fn the_index_holds_a_reason_as_it_is() {
    use crate::manager::Installed;

    let index = super::partition_installed(vec![
        Installed::OursUnusable {
            name: "a".to_string(),
            reason: Reason::said("why\u{1b}[0m"),
        },
        Installed::Undetermined {
            name: None,
            reason: Reason::said("all\rgone"),
        },
    ]);
    assert_eq!(index.unusable["a"].unescaped().to_string(), "why\u{1b}[0m");
    assert_eq!(index.undetermined[0].reason.unescaped().to_string(), "all\rgone");
}

/// A child's stderr looks the same in `list`, `status` and `show` as in the report: its line
/// breaks stay.
#[skuld::test]
fn a_reason_wrapping_a_command_error_keeps_the_stderr_layout_of_the_report() {
    use crate::error::Error;
    use crate::error::error_tests::exit_status;

    let command = || Error::command("systemctl show x", exit_status(1), b"first\nerror: forged");
    let report = command().report().to_string();
    assert!(report.ends_with(": first\nerror: forged"), "{report:?}");

    let mut out: Vec<u8> = Vec::new();
    let unusable = std::collections::BTreeMap::from([("x".to_string(), Reason::failed(command()))]);
    print_unusable_warnings(&unusable, &mut EscapedStream::new(&mut out, Styling::Plain));
    let undetermined = [
        UndeterminedEntry {
            name: Some("y".to_string()),
            reason: Reason::failed(command()),
        },
        UndeterminedEntry {
            name: None,
            reason: Reason::failed(command()),
        },
    ];
    print_undetermined_warnings(&undetermined, &mut EscapedStream::new(&mut out, Styling::Plain));
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!(
            "warning: x: installed but unusable: {report}\nwarning: y: installation state could not be determined: {report}\nwarning: {report}\n"
        )
    );
}

#[skuld::test]
fn state_str_idle_is_idle() {
    assert_eq!(state_str(State::Idle), "idle");
}

/// `error:` is styled as clap styles its own, and the label of a warning differs from it. Fails if clap is built without
/// its `color` feature, whose styles are then plain.
#[skuld::test]
fn each_label_has_its_word_and_colour() {
    use anstyle::AnsiColor;
    use clap::CommandFactory as _;

    let error = AnsiColor::Red.on_default().bold();
    assert_eq!(
        *crate::cli::Cli::command().get_styles().get_error(),
        error,
        "clap's own"
    );
    for (label, word, style) in [
        (Label::Error, "error", error),
        (Label::Warning, "warning", AnsiColor::Yellow.on_default().bold()),
    ] {
        assert_eq!(label.word(), word);
        assert_eq!(label.style(), style, "{word}");
    }
}

/// The label and its colon are in colour, the message is not.
#[skuld::test]
fn a_label_is_styled_only_on_a_styled_stream() {
    for (styling, line) in [
        (Styling::Styled, "\x1b[1m\x1b[31merror:\x1b[0m frpc: a\\u{1b}b\n"),
        (Styling::Plain, "error: frpc: a\\u{1b}b\n"),
    ] {
        let mut err = Vec::new();
        print_labeled(
            &mut EscapedStream::new(&mut err, styling),
            Label::Error,
            Some("frpc"),
            |sink| std::fmt::Write::write_str(sink, "a\x1bb"),
        );
        assert_eq!(String::from_utf8(err).unwrap(), line, "{styling:?}");
    }
}

/// `restart` adds words to the start's error; the log stays under the line, once, and outside the label's style.
#[skuld::test]
fn an_errors_log_is_printed_under_its_line() {
    let failed = Error::Step {
        what: "stopped but failed to restart".to_string(),
        source: Box::new(Error::WithLogTail {
            log: LogTail(vec![Excerpt::NoLog(NoLog::NativeService { id: "x".to_string() })]),
            failed: Box::new(Error::NotRunning { id: "x".to_string() }),
        }),
    };
    let without_log = failed.report().to_string();
    let mut out: Vec<u8> = Vec::new();
    print_error(
        &mut EscapedStream::new(&mut out, Styling::Plain),
        Some("x"),
        "",
        &failed,
    );
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!("error: x: {without_log}\ngoetia keeps no log of `x`\n")
    );
}
