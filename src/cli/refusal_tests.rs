use super::*;
use crate::cli::Styling;
use crate::decide::{Outcome, Recovery};
use crate::error::{Error, Reason};

fn id() -> Id {
    Id::try_from("frpc").expect("`frpc` is a valid id")
}

fn hint(hint: &str) -> Recovery {
    Recovery {
        note: None,
        hint: hint.to_string().into(),
    }
}

/// `(exit code, stdout, stderr)` of what `refuse` writes for `mood`.
fn reported(
    mood: Mood,
    refuse: impl FnOnce(&Lines, &mut Vec<u8>, &mut EscapedStream<'_>) -> ExitCode,
) -> (ExitCode, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let id = id();
    let code = refuse(
        &Lines { id: &id, mood },
        &mut out,
        &mut EscapedStream::new(&mut err, Styling::Plain),
    );
    (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
}

fn conflict(mood: Mood, recovery: Option<Recovery>, diff: &str) -> (ExitCode, String, String) {
    reported(mood, |lines, out, err| {
        lines.conflict(diff, recovery.as_ref(), out, err)
    })
}

#[skuld::test]
fn a_conflict_that_force_resolves_names_force() {
    assert_eq!(
        conflict(Mood::Done, None, "-a\n+b\n"),
        (
            ExitCode::Conflict,
            "frpc: conflict (re-run with --force to overwrite)\n-a\n+b\n".to_string(),
            "[ERROR] `frpc` was changed outside goetia, so the install changed nothing.\n\
             Hint: `goetia daemon install --force` with the manifest of `frpc` overwrites it.\n"
                .to_string()
        )
    );
    assert_eq!(
        conflict(Mood::Would, None, "-a\n+b\n"),
        (
            ExitCode::Conflict,
            "frpc: would conflict (hand-edited outside goetia; `install --force` would overwrite it)\n-a\n+b\n"
                .to_string(),
            "[ERROR] `frpc` was changed outside goetia, so an install would refuse.\n\
             Hint: `goetia daemon install --force` with the manifest of `frpc` overwrites it.\n"
                .to_string()
        )
    );
}

#[skuld::test]
fn a_conflict_that_force_leaves_names_its_own_recovery() {
    assert_eq!(
        conflict(Mood::Done, Some(hint("Remove /x.d by hand")), ""),
        (
            ExitCode::Conflict,
            "frpc: conflict. Remove /x.d by hand\n".to_string(),
            "[ERROR] `frpc` was changed outside goetia, so the install changed nothing.\nHint: Remove /x.d by hand.\n"
                .to_string()
        )
    );
}

/// A recovery's note is part of the message on both streams, and its hint is a hint on stderr.
#[skuld::test]
fn what_is_in_the_way_is_said_before_what_to_do() {
    let recovery = Recovery {
        note: Some("`/x.d` is in the way".to_string()),
        hint: "Remove it".into(),
    };
    let (_, out, err) = conflict(Mood::Would, Some(recovery.clone()), "");
    assert_eq!(out, "frpc: would conflict. `/x.d` is in the way. Remove it\n");
    assert_eq!(
        err,
        "[ERROR] `frpc` was changed outside goetia, so an install would refuse. `/x.d` is in the way.\n\
         Hint: Remove it.\n"
    );

    let (_, out, err) = reported(Mood::Done, |lines, out, err| lines.foreign(&recovery, out, err));
    assert_eq!(
        out,
        "frpc: refused: not a goetia-managed service. `/x.d` is in the way. Remove it\n"
    );
    assert_eq!(
        err,
        "[ERROR] `frpc` was refused: not a goetia-managed service. `/x.d` is in the way.\nHint: Remove it.\n"
    );
}

/// One line on stdout, and on stderr the reason with what to do under it.
#[skuld::test]
fn each_refusal_is_told_on_both_streams_and_has_its_own_exit_code() {
    let other = Id::try_from("other").unwrap();
    let other_reason =
        "the service manager finds the installed daemon `other` at this id, and installing would replace it";
    for (mood, refused, unusable_code) in [
        (Mood::Done, "refused", ExitCode::Error),
        (Mood::Would, "would be refused", ExitCode::Indeterminate),
    ] {
        let led = match mood {
            Mood::Done => "`frpc` was refused",
            Mood::Would => "`frpc` would be refused",
        };
        let cases = [
            (
                reported(mood, |lines, out, err| lines.foreign(&hint("Move it"), out, err)),
                (
                    ExitCode::Error,
                    format!("frpc: {refused}: not a goetia-managed service. Move it\n"),
                    format!("[ERROR] {led}: not a goetia-managed service.\nHint: Move it.\n"),
                ),
            ),
            (
                reported(mood, |lines, out, err| lines.other_daemon(&other, out, err)),
                (
                    ExitCode::Error,
                    format!(
                        "frpc: {refused}: {other_reason}. Give this daemon a different id, or uninstall `other` first\n"
                    ),
                    format!(
                        "[ERROR] {led}: {other_reason}.\n\
                         Hint: Give this daemon a different id, or uninstall `other` first.\n"
                    ),
                ),
            ),
            (
                reported(mood, |lines, out, err| {
                    lines.unusable(&Reason::said("blob is damaged"), None, out, err)
                }),
                (
                    unusable_code,
                    format!("frpc: {refused}: blob is damaged\n"),
                    format!("[ERROR] {led}: blob is damaged.\n"),
                ),
            ),
        ];
        for (reported, expected) in cases {
            assert_eq!(reported, expected, "{mood:?}");
        }
    }
}

/// What the reason's own error says to do comes before the refusal's recovery.
#[skuld::test]
fn an_unusable_refusal_has_the_hints_of_its_reason_and_its_recovery() {
    let reason = Reason::failed(Error::ConcurrentChange {
        id: id().to_string(),
        path: None,
    });
    let (_, _, err) = reported(Mood::Done, |lines, out, err| {
        lines.unusable(&reason, Some(&"uninstall it".into()), out, err)
    });
    let (line, hints) = err.split_once('\n').expect("a line and its hints");
    assert!(line.starts_with("[ERROR] `frpc` was refused: "), "{err}");
    assert_eq!(hints, "Hint: Run the command again.\nHint: Uninstall it.\n");
}

#[skuld::test]
fn a_recovery_is_appended_to_an_unusable_refusal_after_the_reason() {
    let (_, out, _) = reported(Mood::Done, |lines, out, err| {
        lines.unusable(&Reason::said("blob is damaged"), Some(&"uninstall it".into()), out, err)
    });
    assert_eq!(out, "frpc: refused: blob is damaged. uninstall it\n");
}

#[skuld::test]
fn a_recovery_follows_a_reason_that_ends_in_a_period_without_doubling_it() {
    let reason = Reason::around(
        "scan failed (",
        Error::NotInstalled { id: id().to_string() },
        "). Ownership is unknown.",
    );
    let (_, out, _) = reported(Mood::Done, |lines, out, err| {
        lines.unusable(&reason, Some(&"uninstall it".into()), out, err)
    });
    assert!(
        out.ends_with(
            "Ownership is unknown. uninstall it
"
        ),
        "{out}"
    );
}

/// `recovery` and `reason` carry text from outside, and a line feed in one would start a line of
/// its own on either stream.
#[skuld::test]
fn what_a_refusal_quotes_is_escaped_so_it_starts_no_line() {
    let hostile = "a\nforged\u{1b}[31m\u{202e}";
    let escaped = r"\u{a}forged\u{1b}[31m\u{202e}";
    let noted_hostile = Recovery {
        note: Some(hostile.to_string()),
        hint: hostile.into(),
    };
    for mood in [Mood::Done, Mood::Would] {
        let reports = [
            conflict(mood, Some(noted_hostile.clone()), ""),
            reported(mood, |lines, out, err| lines.foreign(&noted_hostile, out, err)),
            reported(mood, |lines, out, err| {
                lines.unusable(&Reason::said(hostile), Some(&hostile.into()), out, err)
            }),
        ];
        for (n, (_, out, err)) in reports.iter().enumerate() {
            assert_eq!(out.lines().count(), 1, "{n} {mood:?}: {out}");
            for text in [out, err] {
                assert!(text.contains(escaped), "{n} {mood:?}: {text}");
                assert!(
                    !text.lines().any(|line| line.starts_with("forged")),
                    "{n} {mood:?}: {text}"
                );
                assert!(!text.contains(['\u{1b}', '\u{202e}']), "{n} {mood:?}: {text}");
            }
        }
    }
}

/// A reason holding a command's stderr prints as `list` prints it: the line strict, the stderr in
/// the layout, and goetia's recovery after it.
#[skuld::test]
fn an_unusable_refusal_writes_a_childs_stderr_in_the_layout() {
    let command = Error::Command {
        command: "systemctl show x".to_string(),
        status: crate::error::error_tests::exit_status(1),
        stderr: "first\n[ERROR] forged\u{1b}[31m".to_string(),
    };
    let reason = Reason::failed(command);
    let shown = reason.to_string();
    assert!(shown.ends_with("first\n[ERROR] forged\\u{1b}[31m"), "{shown:?}");
    for mood in [Mood::Done, Mood::Would] {
        let (_, out, err) = reported(mood, |lines, out, err| {
            lines.unusable(&reason, Some(&"uninstall it".into()), out, err)
        });
        let (line, led) = match mood {
            Mood::Done => ("refused", "was refused"),
            Mood::Would => ("would be refused", "would be refused"),
        };
        assert_eq!(out, format!("frpc: {line}: {shown}. uninstall it\n"), "{mood:?}");
        assert_eq!(
            err,
            format!(
                "[ERROR] `frpc` {led}: {}\nHint: Uninstall it.\n",
                shown.replace('\n', "\n    ")
            ),
            "{mood:?}"
        );
    }
}

#[skuld::test]
fn only_a_conflict_or_a_refusal_is_a_refusal() {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let id = id();
    let lines = Lines {
        id: &id,
        mood: Mood::Done,
    };
    let create = Outcome::Create;
    assert!(matches!(
        lines.refusal(&create, &mut out, &mut EscapedStream::new(&mut err, Styling::Plain)),
        ControlFlow::Continue(NotRefused::Create)
    ));
    let up_to_date = Outcome::UpToDate;
    assert!(matches!(
        lines.refusal(&up_to_date, &mut out, &mut EscapedStream::new(&mut err, Styling::Plain)),
        ControlFlow::Continue(NotRefused::UpToDate)
    ));
    let update = Outcome::Update {
        spec_diff: "d".to_string(),
    };
    assert!(matches!(
        lines.refusal(&update, &mut out, &mut EscapedStream::new(&mut err, Styling::Plain)),
        ControlFlow::Continue(NotRefused::Update { spec_diff: "d" })
    ));
    let stale = Outcome::Stale {
        from_version: "0".to_string(),
    };
    assert!(matches!(
        lines.refusal(&stale, &mut out, &mut EscapedStream::new(&mut err, Styling::Plain)),
        ControlFlow::Continue(NotRefused::Stale { from_version: "0" })
    ));
    assert!(out.is_empty() && err.is_empty());
    for (outcome, code) in [
        (
            Outcome::Conflict {
                artifact_diff: String::new(),
                unclearable_recovery: None,
            },
            ExitCode::Conflict,
        ),
        (
            Outcome::RefuseForeign {
                recovery: hint("Move it"),
            },
            ExitCode::Error,
        ),
        (
            Outcome::RefuseOtherDaemon {
                installed: Id::try_from("other").unwrap(),
            },
            ExitCode::Error,
        ),
        (
            Outcome::RefuseUnusable {
                reason: Reason::said("damaged"),
                recovery: None,
            },
            ExitCode::Error,
        ),
    ] {
        assert!(
            matches!(lines.refusal(&outcome, &mut out, &mut EscapedStream::new(&mut err, Styling::Plain)), ControlFlow::Break(c) if c == code),
            "{outcome:?}"
        );
    }
}
