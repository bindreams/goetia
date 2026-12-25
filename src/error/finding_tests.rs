use super::*;

/// The whole report of each, its hints included.
#[track_caller]
fn assert_said(what: AccountFault, said: &str) {
    let e = Error::AccountLookup { what };
    assert_eq!(e.report().to_string(), said);
}

#[skuld::test]
fn a_finding_is_one_sentence_that_names_what_was_looked_at() {
    let program = || PathBuf::from("/opt/x y");
    let interpreter = || PathBuf::from("bin/sh\r");
    for (finding, said) in [
        (
            Finding::AccountNotFound {
                account: AccountKey::Name("ghost".to_string()),
            },
            "user `ghost` was not found on this machine",
        ),
        (
            Finding::DirectoryMissing { path: program() },
            "its `cwd` /opt/x y does not exist",
        ),
        (
            Finding::NotADirectory { path: program() },
            "its `cwd` /opt/x y is not a directory",
        ),
        (Finding::ProgramMissing { path: program() }, "/opt/x y does not exist"),
        (Finding::NotAFile { path: program() }, "/opt/x y is not a file"),
        (Finding::NotExecutable { path: program() }, "/opt/x y is not executable"),
        (
            Finding::InterpreterMissing {
                program: program(),
                interpreter: interpreter(),
            },
            "/opt/x y names the interpreter bin/sh\r, which does not exist",
        ),
        (
            Finding::InterpreterNotExecutable {
                program: program(),
                interpreter: interpreter(),
            },
            "/opt/x y names the interpreter bin/sh\r, which is not executable",
        ),
        (
            Finding::NotAProgram { path: program() },
            "/opt/x y is not a program this Windows can run",
        ),
    ] {
        assert_eq!(finding.to_string(), said);
    }
}

/// "On this machine" is said only of a name that has no domain, whose account can only be looked for here, and of a uid.
#[skuld::test]
fn a_missing_account_is_said_to_be_missing_here_only_where_it_can_only_be_here() {
    let name = |name: &str| AccountKey::Name(name.to_string());
    for (account, said) in [
        (name("ghost"), "user `ghost` was not found on this machine"),
        (name(r".\ghost"), r"user `.\ghost` was not found on this machine"),
        (name(r"CORP\svc"), r"`CORP\svc` was not found"),
        (name("svc@corp"), "`svc@corp` was not found"),
        (AccountKey::Uid(7), "uid 7 was not found on this machine"),
        (
            AccountKey::Sid("S-1-5-21-1".to_string()),
            "the SID `S-1-5-21-1` was not found",
        ),
    ] {
        assert_said(
            AccountFault::NotFound {
                account: account.clone(),
                refusal: None,
            },
            said,
        );
        // Of a refusal the code alone is said.
        assert_said(
            AccountFault::NotFound {
                account,
                refusal: Some(std::io::Error::from_raw_os_error(1332)),
            },
            &format!("{said}. (os error 1332)"),
        );
    }
}

#[skuld::test]
fn a_lookup_that_says_nothing_of_the_account_says_what_failed() {
    for (account, said) in [
        (
            AccountKey::Name("ghost".to_string()),
            "could not look up user `ghost`: denied",
        ),
        (AccountKey::Uid(7), "could not look up uid 7: denied"),
        (
            AccountKey::Sid("S-1-5-21-1".to_string()),
            "could not look up the SID `S-1-5-21-1`: denied",
        ),
    ] {
        let source = "denied".into();
        assert_said(AccountFault::LookupFailed { account, source }, said);
    }
}

#[skuld::test]
fn a_user_that_is_no_account_is_refused_by_its_form() {
    let sid = || "S-1-5-21-1".to_string();
    for (what, said) in [
        (
            AccountFault::NotASid {
                field: Some("user.id"),
                value: "x".to_string(),
                source: Some("refused".into()),
            },
            "`user.id: x` is not a SID: refused",
        ),
        (
            AccountFault::NotASid {
                field: None,
                value: "[1, 2]".to_string(),
                source: None,
            },
            "`[1, 2]` is not a SID",
        ),
        (
            AccountFault::SidOnUnix { sid: sid() },
            "`user.id: S-1-5-21-1` is a Windows SID, which names no Unix account",
        ),
        (
            AccountFault::UidOnWindows { uid: 7 },
            "`user.id: 7` is a numeric uid, which names no Windows account. Use `user.name`, or `user.id` with a SID.",
        ),
        (
            AccountFault::NotAUser {
                field: Some("user.name"),
                value: "Users".to_string(),
                kind: "a local group",
            },
            "`user.name: Users` is not a user account (it is a local group)",
        ),
        (
            AccountFault::NotAUser {
                field: None,
                value: "Users".to_string(),
                kind: "a local group",
            },
            "account Users is not a user account (it is a local group)",
        ),
        (
            AccountFault::UidNotForUnit { uid: 65535 },
            "systemd will not run a unit as uid 65535: it is not a valid uid",
        ),
        (
            AccountFault::IdOfNoAccount { id: 7 },
            "id 7 names no account: `chown` reads it as \"unchanged\"",
        ),
        (
            AccountFault::NotAServiceAccount { sid: sid() },
            "`S-1-5-21-1` is not SYSTEM, LocalService or NetworkService",
        ),
    ] {
        assert!(what.missing().is_none(), "{what:?}");
        assert_said(what, said);
    }
}
