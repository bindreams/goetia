use std::fs;

use skuld::temp_dir;

use super::*;

fn no_account() -> Option<AccountKey> {
    Some(AccountKey::Name("ghost".to_string()))
}

/// Looks, for `code`, at a start of `program` in `cwd` as an account that exists.
fn found(code: StartCode, program: &Path, cwd: Option<&Path>) -> Option<Finding> {
    let start = Start {
        missing_account: &|| None,
        cwd: Cwd::used(cwd, cwd),
        programs: vec![program.to_path_buf()],
    };
    diagnose(code, &start)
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
        (StartService(1069), &[Account]),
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
fn an_account_that_does_not_exist_is_found() {
    let start = Start {
        missing_account: &no_account,
        cwd: Cwd::Default,
        programs: vec![],
    };
    for code in [StartCode::Systemd(Exit::Code(217)), StartCode::StartService(1069)] {
        let account = AccountKey::Name("ghost".to_string());
        assert_eq!(
            diagnose(code, &start),
            Some(Finding::AccountNotFound { account }),
            "{code:?}"
        );
    }
    assert_eq!(diagnose(StartCode::Systemd(Exit::Code(203)), &start), None);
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
        missing_account: &|| None,
        cwd: Cwd::Default,
        programs: vec![short.clone(), long.clone()],
    };
    let missing = Some(Finding::ProgramMissing { path: short.clone() });
    for code in [StartCode::StartService(216), StartCode::Shim(216)] {
        assert_eq!(diagnose(code, &start()), missing, "{code:?}");
    }

    fs::write(&long, "not a program").unwrap();

    for code in [StartCode::StartService(216), StartCode::Shim(216)] {
        let finding = Some(Finding::NotAProgram { path: long.clone() });
        assert_eq!(diagnose(code, &start()), finding, "{code:?}");
    }
    let nothing_named = Start {
        programs: vec![],
        ..start()
    };
    assert_eq!(diagnose(StartCode::Shim(216), &nothing_named), None);
}
