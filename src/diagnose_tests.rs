use std::fs;
use std::time::{Duration, Instant};

use skuld::temp_dir;

use super::*;
use crate::manager::Budget;

fn never() -> Deadline {
    Budget::Unbounded.start()
}

fn no_account() -> Option<AccountKey> {
    Some(AccountKey::Name("ghost".to_string()))
}

/// Looks, for `code`, at a start of `program` in `cwd`.
fn found(code: StartCode, program: &Path, cwd: Option<&Path>) -> Option<Finding> {
    let start = Start {
        missing_account: None,
        cwd: Cwd::of(cwd),
        programs: vec![program.to_path_buf()],
    };
    diagnose(code, never(), |_| Some(start))
}

#[skuld::test]
fn the_code_picks_the_check() {
    use Check::{Account, Cwd, Program, ProgramFormat};
    use StartCode::{Launchd78, Shim, StartService, Systemd};
    let exited = |code| Systemd(Exit::Code(code));
    let cases: [(StartCode, &[Check]); 22] = [
        (exited(200), &[Cwd]),
        (exited(203), &[Program]),
        (exited(217), &[Account]),
        // 216 is systemd's code for a group, which goetia never sets.
        (exited(216), &[]),
        (exited(1), &[]),
        (exited(2), &[]),
        // The number of a signal is no exit code.
        (Systemd(Exit::Signal(203)), &[]),
        (Launchd78, &[Cwd, Program]),
        (Shim(2), &[Program]),
        (Shim(3), &[Program]),
        (Shim(267), &[Cwd]),
        (Shim(216), &[ProgramFormat]),
        (Shim(0), &[]),
        (Shim(5), &[]),
        (Shim(193), &[]),
        // The daemon's own code: `RecordedExit` holds it apart.
        (Shim(1066), &[]),
        (StartService(2), &[Program]),
        (StartService(216), &[ProgramFormat]),
        // A logon: its account is looked up apart.
        (StartService(1069), &[]),
        // Not seen of a missing image.
        (StartService(3), &[]),
        (StartService(1053), &[]),
        (StartService(1054), &[]),
    ];
    for (code, checks) in cases {
        assert_eq!(code.checks(), checks, "{code:?}");
    }
}

#[skuld::test]
fn an_account_that_was_not_found_is_named_where_the_code_is_about_it() {
    type Look = fn() -> Option<AccountKey>;
    let account = AccountKey::Name("ghost".to_string());
    let looks: [(i32, Option<Look>, Option<Finding>); 4] = [
        (217, Some(no_account), Some(Finding::AccountNotFound { account })),
        (217, Some(|| None), None),
        (217, None, None),
        (203, Some(|| panic!("203 is not about the account")), None),
    ];
    for (code, look, finding) in looks {
        let start = Start {
            missing_account: look.map(|look| Box::new(look) as _),
            cwd: Cwd::Default,
            programs: vec![],
        };
        let code = StartCode::Systemd(Exit::Code(code));
        assert_eq!(diagnose(code, never(), |_| Some(start)), finding, "{code:?}");
    }
}

/// What the manager started is asked for only where there is something to look at in it.
#[skuld::test]
fn a_code_with_no_checks_asks_for_nothing() {
    let asked = |_| panic!("a code that says nothing was looked into");
    assert_eq!(diagnose(StartCode::StartService(1053), never(), asked), None);
}

#[skuld::test]
fn a_cwd_is_missing_or_no_directory_or_as_it_should_be(#[fixture(temp_dir)] dir: &Path) {
    let file = dir.join("file");
    fs::write(&file, "").unwrap();
    let program = dir.join("program");
    let path = |path: &Path| path.to_path_buf();
    for (cwd, finding) in [
        (
            dir.join("gone"),
            Some(Finding::DirectoryMissing { path: dir.join("gone") }),
        ),
        (path(&file), Some(Finding::NotADirectory { path: path(&file) })),
        (path(dir), None),
    ] {
        for code in [StartCode::Systemd(Exit::Code(200)), StartCode::Shim(267)] {
            assert_eq!(
                found(code, &program, Some(&cwd)),
                finding,
                "{code:?}, {}",
                cwd.display()
            );
        }
    }
    assert_eq!(found(StartCode::Shim(267), &program, None), None);
}

/// 78 does not say which it was. launchd needs the directory first.
#[skuld::test]
fn a_78_is_about_the_cwd_and_then_the_program(#[fixture(temp_dir)] dir: &Path) {
    let gone = dir.join("gone");
    let program = dir.join("program");
    let missing = Some(Finding::ProgramMissing { path: program.clone() });
    let no_cwd = Some(Finding::DirectoryMissing { path: gone.clone() });
    assert_eq!(found(StartCode::Launchd78, &program, Some(&gone)), no_cwd);
    assert_eq!(found(StartCode::Launchd78, &program, Some(dir)), missing);
    assert_eq!(found(StartCode::Launchd78, &program, None), missing);
}

/// Windows may take one of several files for the program. It is missing only if none of them is there.
#[skuld::test]
fn a_program_that_windows_did_not_run_is_missing_or_no_program(#[fixture(temp_dir)] dir: &Path) {
    let (short, long) = (dir.join("a"), dir.join("a b.exe"));
    let start = || Start {
        missing_account: None,
        cwd: Cwd::Default,
        programs: vec![short.clone(), long.clone()],
    };
    let missing = Some(Finding::ProgramMissing { path: short.clone() });
    for code in [StartCode::StartService(216), StartCode::Shim(216)] {
        assert_eq!(diagnose(code, never(), |_| Some(start())), missing, "{code:?}");
    }

    fs::write(&long, "not a program").unwrap();

    for code in [StartCode::StartService(216), StartCode::Shim(216)] {
        let finding = Some(Finding::NotAProgram { path: long.clone() });
        assert_eq!(diagnose(code, never(), |_| Some(start())), finding, "{code:?}");
    }
    let nothing_named = Start {
        programs: vec![],
        ..start()
    };
    assert_eq!(diagnose(StartCode::Shim(216), never(), |_| Some(nothing_named)), None);
}

/// The look ends with the start's own time, and in any case within [`Budget::DEFAULT`]. What `start` asks has the same
/// deadline as the look.
#[skuld::test]
fn a_look_has_the_starts_time_and_at_most_the_default(#[fixture(temp_dir)] dir: &Path) {
    let Budget::Bounded(most) = Budget::DEFAULT else {
        panic!("the default is bounded");
    };
    let gone = dir.join("gone");
    let handed = |deadline: Deadline| {
        let mut handed = None;
        let finding = diagnose(StartCode::Systemd(Exit::Code(203)), deadline, |deadline| {
            handed = deadline.at();
            Some(Start {
                missing_account: None,
                cwd: Cwd::Default,
                programs: vec![gone.clone()],
            })
        });
        (handed.expect("a look is bounded"), finding)
    };
    let missing = Some(Finding::ProgramMissing { path: gone.clone() });

    for longer in [never(), Budget::Bounded(most * 100).start()] {
        let before = Instant::now();
        let (at, finding) = handed(longer);
        assert!((before + most..=Instant::now() + most).contains(&at), "{longer:?}");
        assert_eq!(finding, missing);
    }

    let shorter = Budget::Bounded(most / 2).start();
    assert_eq!(handed(shorter), (shorter.at().expect("bounded"), missing));

    let spent = Budget::Bounded(Duration::ZERO).start();
    assert_eq!(handed(spent), (spent.at().expect("bounded"), None));
}

/// Each code is told as the manager gives it.
#[skuld::test]
fn the_code_of_a_refusal_is_the_managers() {
    for (code, said) in [
        (StartCode::Systemd(Exit::Code(203)), "exit code 203"),
        (StartCode::Launchd78, "exit code 78"),
        (StartCode::Shim(267), "exit code 267"),
        (StartCode::StartService(2), "os error 2"),
    ] {
        assert_eq!(RefusalCode::from(code).to_string(), said);
    }
}
