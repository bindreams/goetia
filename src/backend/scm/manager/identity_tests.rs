use super::*;
use crate::backend::scm::sid::{sid_from_parts, system};
use crate::elevation::test_support::process_user_sid;

#[skuld::test]
fn root_resolves_to_an_empty_unused_identity() {
    // `generate::registration` maps `User::Root` to `account: None`
    // (`LocalSystem`) without ever consulting `Identity` — see its own doc
    // comment — so the exact value here is unobservable, only that no
    // lookup is attempted (and therefore cannot fail).
    let identity = resolve(&User::Root).expect("Root never fails to resolve");
    assert_eq!(identity.user, "");
}

#[skuld::test]
fn name_resolves_to_itself_with_no_lookup() {
    let identity = resolve(&User::Name("bindreams".to_string())).expect("Name never fails to resolve");
    assert_eq!(identity.user, "bindreams");
}

#[skuld::test]
fn numeric_uid_is_rejected_with_a_hint_naming_the_alternative() {
    let err = resolve(&User::Id(AccountId::Uid(1000))).expect_err("Windows has no UID account mapping");
    assert_eq!(
        err.report().to_string(),
        "`user.id: 1000` is a numeric uid, which names no Windows account. Use `user.name`, or `user.id` with a SID."
    );
}

#[skuld::test]
fn sid_resolves_a_well_known_sid_to_an_account_name() {
    // S-1-5-18 (LocalSystem) is a fixed, universal well-known SID:
    // `LookupAccountSidW` resolves it without elevation on any Windows host,
    // exercising `account_name_from_sid_string`'s real Win32 sizing/fetch
    // dance and `DOMAIN\Name` formatting.
    let identity = resolve(&User::Id(AccountId::Sid("S-1-5-18".to_string()))).expect("S-1-5-18 always resolves");
    assert!(!identity.user.is_empty());
    assert!(
        identity.user.to_ascii_uppercase().contains("SYSTEM"),
        "expected the LocalSystem account name, got {:?}",
        identity.user
    );
}

#[skuld::test]
fn sid_rejects_a_malformed_sid_string() {
    let err = resolve(&User::Id(AccountId::Sid("not-a-sid".to_string()))).expect_err("not a valid SID string");
    assert!(matches!(err, Error::AccountLookup { .. }), "{err:?}");
    assert_eq!(err.to_string(), "`user.id: not-a-sid` is not a SID");
    // Why is the system's to say.
    let report = err.report().to_string();
    assert!(report.starts_with("`user.id: not-a-sid` is not a SID: "), "{report}");
    assert!(report.ends_with("(os error 1337)"), "{report}");
}

// password ============================================================================================================

/// What a [`Stated`] prompt answers.
#[derive(Clone, Copy)]
enum Reply {
    Typed(&'static str),
    Cancelled,
    Interrupted,
    Failed,
}

/// What a [`Stated`] prompt was asked: the account, its SID, the daemon and its kind.
type Asked = (String, Sid, String, DaemonKind);

/// A prompt that answers as the test states and records each request it was asked. A clone shares the record.
#[derive(Clone)]
struct Stated {
    answer: Reply,
    asked: std::sync::Arc<std::sync::Mutex<Vec<Asked>>>,
}

impl Stated {
    fn new(answer: Reply) -> Self {
        Self {
            answer,
            asked: Default::default(),
        }
    }

    /// This prompt as a manager holds it.
    fn remembered(&self) -> Remembered {
        Remembered::new(self.clone())
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }
}

impl PasswordPrompt for Stated {
    fn ask(&self, request: &PasswordRequest<'_>) -> std::result::Result<String, PromptError> {
        let asked = (
            request.account.to_owned(),
            request.sid.to_vec(),
            request.id.to_string(),
            request.kind,
        );
        self.asked.lock().unwrap().push(asked);
        match self.answer {
            Reply::Typed(password) => Ok(password.to_owned()),
            Reply::Cancelled => Err(PromptError::Cancelled),
            Reply::Interrupted => Err(PromptError::Interrupted),
            Reply::Failed => Err(PromptError::Failed("the console went away".into())),
        }
    }
}

fn nightly() -> Id {
    Id::try_from("nightly".to_string()).unwrap()
}

/// The SID the tests give alice.
fn alices_sid() -> Sid {
    sid_from_parts(5, &[21, 1, 2, 3, 1001])
}

/// The user of SID `sid` whom Windows names `name`, as the lookup of a user account finds them.
pub(in crate::backend::scm) fn user_account(sid: Sid, name: &str) -> UserAccount {
    UserAccount {
        sid,
        name: name.to_owned(),
    }
}

/// Alice's account.
fn alice() -> UserAccount {
    user_account(alices_sid(), "alice")
}

/// What the prompt is asked for alice's password, for task `nightly`.
fn asked_for_alice() -> Asked {
    ("alice".to_owned(), alices_sid(), "nightly".to_owned(), DaemonKind::Task)
}

/// The password of alice, for task `nightly`, over `var`, asking `prompt`. Her SID is looked up only to ask.
fn password_of_alice(
    var: std::result::Result<String, std::env::VarError>,
    prompt: Prompt<'_>,
) -> Result<Answer<String>> {
    password_from(var, prompt, "alice", &nightly(), DaemonKind::Task, || Ok(alices_sid()))
}

fn known(password: &str) -> Answer<String> {
    Answer::Known(password.to_owned())
}

fn not_unicode() -> std::env::VarError {
    use std::os::windows::ffi::OsStringExt as _;
    // An unpaired surrogate: not representable as `String`, but a valid `OsString` on Windows.
    std::env::VarError::NotUnicode(std::ffi::OsString::from_wide(&[0xD800]))
}

#[skuld::test]
fn the_variable_is_the_password_and_the_prompt_is_not_asked() {
    let prompt = Stated::new(Reply::Typed("typed"));
    assert_eq!(
        password_of_alice(Ok("hunter2".to_string()), Ok(&prompt.remembered())).unwrap(),
        known("hunter2")
    );
    assert_eq!(prompt.asked(), [], "the variable takes precedence");
}

/// The prompt is asked for the account by its SID, which the caller found, and its answer is the password of the next
/// ask.
#[skuld::test]
fn without_the_variable_the_prompt_is_asked_for_the_account_and_its_answer_is_the_password() {
    let prompt = Stated::new(Reply::Typed("typed"));
    let remembered = prompt.remembered();
    for expected in [Answer::Asked, known("typed")] {
        assert_eq!(
            password_of_alice(Err(std::env::VarError::NotPresent), Ok(&remembered)).unwrap(),
            expected
        );
    }
    assert_eq!(prompt.asked(), [asked_for_alice()]);
}

/// How the prompt ended is this account's error, naming it and the daemon's kind: a cancel, an interrupt, or a failure
/// with its cause.
#[skuld::test]
fn a_prompt_that_gives_no_password_is_the_accounts_error() {
    let ended = |answer| {
        let prompt = Stated::new(answer);
        password_of_alice(Err(std::env::VarError::NotPresent), Ok(&prompt.remembered())).unwrap_err()
    };

    let cancelled = ended(Reply::Cancelled);
    assert!(
        matches!(&cancelled, Error::PromptCancelled { account, kind: DaemonKind::Task } if account == "alice"),
        "{cancelled:?}"
    );
    let interrupted = ended(Reply::Interrupted);
    assert!(
        matches!(&interrupted, Error::PromptInterrupted { account, kind: DaemonKind::Task } if account == "alice"),
        "{interrupted:?}"
    );
    assert_eq!(
        ended(Reply::Failed).report().to_string(),
        "failed to ask for the password of task account `alice`: the console went away. Set GOETIA_SERVICE_PASSWORD \
         and run the command again."
    );
}

/// The account's SID is found only to ask: with the variable set, or nobody to ask, it is not looked for, and a
/// failed lookup fails the ask.
#[skuld::test]
fn the_sid_is_looked_up_only_to_ask() {
    let id = nightly();
    let prompt = Stated::new(Reply::Typed("typed"));
    let remembered = prompt.remembered();
    for (var, prompt) in [
        (Ok("hunter2".to_owned()), Ok(&remembered)),
        (Err(not_unicode()), Ok(&remembered)),
        (Err(std::env::VarError::NotPresent), Err(PromptAbsence::Declined)),
    ] {
        let _ = password_from(var, prompt, "alice", &id, DaemonKind::Task, || {
            panic!("the SID was looked up with nothing to ask")
        });
    }

    let failed = password_from(
        Err(std::env::VarError::NotPresent),
        Ok(&remembered),
        "alice",
        &id,
        DaemonKind::Task,
        || Err(Error::os("resolve SID", std::io::Error::other("no domain controller"))),
    );
    assert!(
        matches!(&failed, Err(Error::Os { what, .. }) if what == "resolve SID"),
        "{failed:?}"
    );
    assert_eq!(prompt.asked(), []);
}

#[skuld::test]
fn an_empty_variable_or_answer_is_the_empty_password() {
    assert_eq!(
        password_of_alice(Ok(String::new()), Err(PromptAbsence::NoPrompt)).unwrap(),
        known("")
    );
    let remembered = Stated::new(Reply::Typed("")).remembered();
    for expected in [Answer::Asked, known("")] {
        assert_eq!(
            password_of_alice(Err(std::env::VarError::NotPresent), Ok(&remembered)).unwrap(),
            expected
        );
    }
}

/// Without the variable and with nobody to ask, the password is required, saying why nobody was asked: no prompt
/// (a library caller), or a caller that cannot or will not ask.
#[skuld::test]
fn without_the_variable_or_a_prompt_the_password_is_required() {
    for absence in [
        PromptAbsence::NoPrompt,
        PromptAbsence::Declined,
        PromptAbsence::NoConsole,
        PromptAbsence::StderrRedirected,
        PromptAbsence::NoConsoleAndStderrRedirected,
        PromptAbsence::NoConsoleWindow,
        PromptAbsence::DeclinedWithoutConsole,
    ] {
        let err = password_of_alice(Err(std::env::VarError::NotPresent), Err(absence)).unwrap_err();
        assert!(
            matches!(&err, Error::PasswordRequired { account, kind: DaemonKind::Task, absence: a } if account == "alice" && *a == absence),
            "{err:?}"
        );
    }
}

/// What the read of an install made ahead of its lock finds.
#[derive(Clone, Copy)]
enum Plan {
    Writes,
    WritesNothing,
    Fails,
}

/// What the account's lookup finds.
#[derive(Clone, Copy)]
enum Lookup {
    User,
    /// LocalSystem, a built-in or a virtual account.
    Service,
    /// No account, or one that is no user: the write refuses it.
    NoUser,
    /// The lookup itself failed (a domain controller out of reach).
    Fails,
}

/// How [`ask_ahead`] ends.
#[derive(Debug, PartialEq)]
enum End {
    GoesOn,
    /// [`Error::PasswordRequired`], with why nobody was asked.
    Required(PromptAbsence),
    /// [`Error::InvalidPassword`].
    Invalid,
    /// Any other error.
    Fails,
}

/// [`ask_ahead`]'s contract, case by case: what is looked up, planned and asked, and how it ends.
#[skuld::test]
fn ahead_of_an_install_a_users_write_has_its_password_or_fails() {
    use End::{Fails, GoesOn, Invalid, Required};
    let unset = || Err(std::env::VarError::NotPresent);
    let garbled = || Err(not_unicode());
    let set = || Ok("hunter2".to_owned());
    let typed = Ok(Reply::Typed("typed"));
    let (nobody, declined) = (Err(PromptAbsence::NoConsole), Err(PromptAbsence::Declined));
    let (writes, user) = (Plan::Writes, Lookup::User);
    let nothing = Plan::WritesNothing;
    // (variable, prompt, lookup, plan, looked up, planned, asked, end)
    #[rustfmt::skip]
    let cases = [
        (set(), typed, user, writes, false, false, false, GoesOn),
        (set(), nobody, user, writes, false, false, false, GoesOn),
        (garbled(), typed, user, writes, true, true, false, Invalid),
        (garbled(), typed, user, nothing, true, true, false, GoesOn),
        (garbled(), typed, user, Plan::Fails, true, true, false, GoesOn),
        (garbled(), nobody, user, writes, true, true, false, Invalid),
        (garbled(), typed, Lookup::Service, writes, true, false, false, GoesOn),
        (unset(), typed, Lookup::Service, writes, true, false, false, GoesOn),
        (unset(), typed, Lookup::NoUser, writes, true, false, false, GoesOn),
        (unset(), typed, user, nothing, true, true, false, GoesOn),
        // An install that writes nothing needs no account, so it does not fail for one that cannot be looked up.
        (unset(), typed, Lookup::Fails, nothing, true, true, false, GoesOn),
        (unset(), typed, Lookup::Fails, writes, true, true, false, Fails),
        (unset(), typed, user, Plan::Fails, true, true, true, GoesOn),
        (unset(), typed, user, writes, true, true, true, GoesOn),
        (unset(), Ok(Reply::Failed), user, writes, true, true, true, Fails),
        (unset(), nobody, user, writes, true, true, false, Required(PromptAbsence::NoConsole)),
        (unset(), declined, user, writes, true, true, false, Required(PromptAbsence::Declined)),
        (unset(), nobody, user, nothing, true, true, false, GoesOn),
        (unset(), nobody, user, Plan::Fails, true, true, false, GoesOn),
        (unset(), nobody, Lookup::Service, writes, true, false, false, GoesOn),
        (unset(), nobody, Lookup::NoUser, writes, true, false, false, GoesOn),
    ];
    for (case, (var, prompt, lookup, plan, looked_up, planned, asked, end)) in cases.into_iter().enumerate() {
        let stated = prompt.map(Stated::new);
        let remembered = stated.as_ref().map(Stated::remembered);
        let prompt = remembered.as_ref().map_err(|absence| **absence);
        let (plans, lookups) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        let plan = || {
            plans.set(plans.get() + 1);
            match plan {
                Plan::Writes => Ok(true),
                Plan::WritesNothing => Ok(false),
                Plan::Fails => Err(Error::os("read the installed task", std::io::Error::other("refused"))),
            }
        };
        let lookup = || {
            lookups.set(lookups.get() + 1);
            match lookup {
                Lookup::User => Ok(DaemonAccount::User(alice())),
                Lookup::Service => Ok(DaemonAccount::Service(system())),
                Lookup::NoUser => Err(Error::no_account(AccountKey::Name("alice".to_owned()))),
                Lookup::Fails => Err(Error::os("resolve SID", std::io::Error::other("no domain controller"))),
            }
        };
        let ahead = ask_ahead_from(var, prompt, "alice", &nightly(), DaemonKind::Task, lookup, plan);
        let ended = match &ahead {
            Ok(()) => GoesOn,
            Err(Error::PasswordRequired { absence, .. }) => Required(*absence),
            Err(Error::InvalidPassword { .. }) => Invalid,
            Err(_) => Fails,
        };
        assert_eq!(ended, end, "case {case}: {ahead:?}");
        assert_eq!(lookups.get(), usize::from(looked_up), "case {case}: looked up");
        assert_eq!(plans.get(), usize::from(planned), "case {case}: planned");
        let expected = if asked { vec![asked_for_alice()] } else { vec![] };
        assert_eq!(
            stated.map_or_else(|_| vec![], |stated| stated.asked()),
            expected,
            "case {case}: asked by the SID the lookup found"
        );
    }
}

/// A read ahead that failed counts as a write: when the lookup or the prompt fails too, the install fails with the
/// read's failure first, which may be the cause, and the other's after it.
#[skuld::test]
fn a_failed_read_ahead_is_reported_with_the_lookup_or_ask_that_then_failed() {
    let typed = Reply::Typed("typed");
    // (lookup fails, prompt, the other failure)
    for (lookup_fails, answer, other) in [
        (
            false,
            Reply::Failed,
            "failed to ask for the password of task account `alice`",
        ),
        (true, typed, "failed to resolve SID"),
    ] {
        let prompt = Stated::new(answer);
        let plan = || Err(Error::os("read the installed task", std::io::Error::other("refused")));
        let lookup = || match lookup_fails {
            false => Ok(DaemonAccount::User(alice())),
            true => Err(Error::os("resolve SID", std::io::Error::other("no domain controller"))),
        };
        let err = ask_ahead_from(
            Err(std::env::VarError::NotPresent),
            Ok(&prompt.remembered()),
            "alice",
            &nightly(),
            DaemonKind::Task,
            lookup,
            plan,
        )
        .unwrap_err();
        let Error::Both { first, then } = &err else {
            panic!("the read's failure is not reported: {err:?}");
        };
        assert!(
            matches!(&**first, Error::Os { what, .. } if what == "read the installed task"),
            "{err:?}"
        );
        assert!(then.to_string().starts_with(other), "{err:?}");
    }
}

#[skuld::test]
fn password_var_not_unicode_errs_rather_than_downgrading_to_none() {
    let prompt = Stated::new(Reply::Typed("typed"));
    let err = password_of_alice(Err(not_unicode()), Ok(&prompt.remembered()))
        .expect_err("malformed password must not silently become \"no password\"");
    assert_eq!(prompt.asked(), [], "a malformed variable is set: nothing is asked");
    assert!(matches!(err, Error::InvalidPassword { .. }), "{err:?}");
    assert_eq!(
        err.report().to_string(),
        "`GOETIA_SERVICE_PASSWORD` is set but its value is not valid Unicode"
    );
}

// account_name_of_sid =================================================================================================

#[skuld::test]
fn a_sid_in_bytes_resolves_to_its_account_name() {
    let name = account_name_of_sid(&system()).expect("LocalSystem always resolves");
    assert!(name.contains("SYSTEM"), "{name}");
}

#[skuld::test]
fn bytes_that_are_not_a_sid_are_an_error_not_a_read_past_them() {
    let err = account_name_of_sid(&[1, 3, 0, 0, 0, 0, 0, 5, 1, 0]).expect_err("truncated");
    assert!(matches!(err, Error::AccountLookup { .. }), "{err:?}");
}

#[skuld::test]
fn a_nul_in_a_sid_string_is_refused_not_cut_there() {
    // Cut at the NUL, this would resolve `S-1-5-18`.
    let err = account_name_from_sid_string("S-1-5-18\0junk").expect_err("a NUL ends nothing here");
    assert!(matches!(err, Error::AccountLookup { .. }), "{err:?}");
    assert_eq!(err.to_string(), "`user.id: S-1-5-18\0junk` is not a SID");
}

#[skuld::test]
fn a_nul_in_an_account_name_is_refused_not_cut_there() {
    let err = sid_for_account_name("SYSTEM\0junk", Some("user.name")).expect_err("a NUL ends nothing here");
    assert!(matches!(err, Error::AccountLookup { .. }), "{err:?}");
    assert_eq!(err.to_string(), "could not look up user `SYSTEM\0junk`");
}

// A lookup that finds no account ======================================================================================

#[skuld::test]
fn a_well_formed_sid_no_account_has_is_not_found() {
    let sid = sid_from_parts(5, &[21, 1, 2, 3, 999999]);
    for looked_up in [
        account_name_from_sid_string("S-1-5-21-1-2-3-999999"),
        account_name_of_sid(&sid),
    ] {
        let err = looked_up.expect_err("no such account");
        assert_eq!(
            err.report().to_string(),
            "the SID `S-1-5-21-1-2-3-999999` was not found. (os error 1332)"
        );
    }
}

/// The name is quoted as written: `.\` is not replaced by this machine's name, nor `\n` read as a line feed.
#[skuld::test]
fn an_unknown_account_name_is_not_found_with_the_systems_code_alone() {
    for (name, said) in [
        (
            "goetia-no-such-account-7f3a",
            "user `goetia-no-such-account-7f3a` was not found on this machine. (os error 1332)",
        ),
        (
            r".\goetia-no-such-account-7f3a",
            r"user `.\goetia-no-such-account-7f3a` was not found on this machine. (os error 1332)",
        ),
        (
            r"GOETIA-NO-SUCH-DOMAIN\nobody",
            r"`GOETIA-NO-SUCH-DOMAIN\nobody` was not found. (os error 1332)",
        ),
    ] {
        for field in [Some("user.name"), None] {
            let err = sid_for_account_name(name, field).expect_err("no such account");
            assert_eq!(err.report().to_string(), said, "{field:?}");
            assert_eq!(err.raw_os_error(), Some(1332), "{field:?}");
        }
    }
}

// An account that is not a user =======================================================================================

#[skuld::test]
fn a_name_that_is_no_user_account_is_refused() {
    // Each names nothing, or something that is not a user: granting the right to it would change who may
    // log on as a service on the whole host. The names that need a password are also pinned in order,
    // through `apply`, in `manager_tests.rs`; `apply` skips the check for `""`, `NT SERVICE\` and
    // `NT AUTHORITY\SYSTEM`, which need none, so they are pinned only here.
    for (name, said) in [
        ("", "`user.name: ` is not a user account (it is a domain)"),
        (r"\", r"`user.name: \` is not a user account (it is a domain)"),
        (r".\", r"`user.name: .\` is not a user account (it is a domain)"),
        (
            r"NT SERVICE\",
            r"`user.name: NT SERVICE\` is not a user account (it is a well-known group)",
        ),
        (
            "Administrators",
            "`user.name: Administrators` is not a user account (it is a local group)",
        ),
        (
            "Users",
            "`user.name: Users` is not a user account (it is a local group)",
        ),
        (
            r"NT AUTHORITY\SYSTEM",
            r"`user.name: NT AUTHORITY\SYSTEM` is not a user account (it is a well-known group)",
        ),
    ] {
        let err = require_user_account(name, Some(Written::Name(name))).expect_err(name);
        assert_eq!(err.report().to_string(), said, "`{name}`");
    }
}

#[skuld::test]
fn a_group_is_refused_saying_it_is_not_a_user() {
    let err = require_user_account("Administrators", Some(Written::Name("Administrators"))).expect_err("a group");
    assert_eq!(
        err.to_string(),
        "`user.name: Administrators` is not a user account (it is a local group)"
    );
}

#[skuld::test]
fn a_sid_that_resolves_to_a_group_is_refused_naming_the_sid_as_written() {
    // `S-1-1-0` resolves to `Everyone`; the refusal quotes what the user wrote.
    let account = resolve(&User::Id(AccountId::Sid("S-1-1-0".to_string())))
        .expect("Everyone resolves")
        .user;
    let err = require_user_account(&account, Some(Written::Sid("S-1-1-0"))).expect_err("a group");
    assert!(matches!(err, Error::AccountLookup { .. }), "{err:?}");
    assert_eq!(
        err.to_string(),
        "`user.id: S-1-1-0` is not a user account (it is a well-known group)"
    );
}

#[skuld::test]
fn a_refused_account_without_a_written_value_is_named_as_it_is() {
    let err = require_user_account("Administrators", None).expect_err("a group");
    assert_eq!(
        err.to_string(),
        "account Administrators is not a user account (it is a local group)"
    );
}

#[skuld::test]
fn the_account_this_test_runs_as_is_accepted_if_it_is_a_user_and_refused_if_it_is_not() {
    // The token's own SID, written as `user.id`: a user account on a developer host, `SYSTEM` (a well-known
    // group) on a service host. Both are lookups only.
    let token_sid = process_user_sid();
    let written = sid_display(&token_sid);
    let (_, name, kind) = resolve_sid_string(&written).expect("the token user resolves");
    let result = require_user_account(&name, Some(Written::Sid(&written)));
    if kind == SidTypeUser {
        let user = result.expect("a user account is accepted");
        assert_eq!(user.sid, token_sid);
        assert_eq!(user.name, name);
    } else {
        let err = result.expect_err("not a user account");
        assert!(err.to_string().contains("is not a user account"), "{err}");
    }
}

#[skuld::test]
fn the_account_this_test_runs_as_resolves_back_to_its_own_sid() {
    // Whatever kind of account this is (a user, or `SYSTEM` on a service host), its name resolves to its SID.
    let sid = process_user_sid();
    let name = account_name_of_sid(&sid).expect("the token user has a name");
    let (found, _kind) = sid_for_account_name(&name, None).expect("the current user resolves by name");
    assert_eq!(found, sid);
}

/// SCM refuses a bare name (error 1057), so a user is named as Windows names the SID that was found, whether the spec
/// wrote the name, the bare name or the SID.
#[skuld::test]
fn a_user_is_named_as_windows_names_its_sid_however_the_spec_wrote_it() {
    let sid = process_user_sid();
    let shown = sid_display(&sid);
    let (_, name, kind) = resolve_sid_string(&shown).expect("the token user resolves");
    let (_, bare) = name.split_once('\\').expect("an account's name has its domain");
    for written in [Written::Name(&name), Written::Name(bare), Written::Sid(&shown)] {
        let (Written::Name(account) | Written::Sid(account)) = written;
        let result = require_user_account(account, Some(written));
        if kind == SidTypeUser {
            let user = result.expect("a user account is accepted");
            assert_eq!((&user.sid, &user.name), (&sid, &name), "{written:?}");
        } else {
            // `SYSTEM`, on a service host.
            result.expect_err("not a user account");
        }
    }
}

/// SCM is given a user's own name, not the one the definition spells, and any other account as it is spelled.
#[skuld::test]
fn scm_is_given_a_users_own_name_and_any_other_account_as_spelled() {
    let alice = user_account(alices_sid(), r"HOST\alice");
    assert_eq!(
        DaemonAccount::User(alice).service_name(Some("alice")),
        Some(r"HOST\alice")
    );
    let service = DaemonAccount::Service(system());
    assert_eq!(service.service_name(Some(r"NT SERVICE\frpc")), Some(r"NT SERVICE\frpc"));
    assert_eq!(service.service_name(None), None);
}

// The name an account is looked up by =================================================================================

/// `.\` is this machine, so what follows it is no account of a wider scope: `LocalService` is one of `NT AUTHORITY`.
#[skuld::test]
fn a_built_in_is_no_account_of_this_machine() {
    let err = sid_for_account_name(r".\LocalService", Some("user.name")).expect_err("no such account here");
    assert!(matches!(err, Error::AccountLookup { .. }), "{err:?}");
}

/// What a scripted name lookup answers.
#[derive(Clone, Copy)]
enum Named {
    User,
    Domain,
    None,
    /// The lookup itself failed.
    Fails,
}

/// Which names are looked up for each spelling, in order, and what comes of it: `.\name` as an account of this machine
/// (`HOST`), and a name that is a domain once more so, since Windows lets a user be named as the computer.
#[skuld::test]
fn a_name_is_looked_up_as_written_and_a_dot_as_this_machine() {
    use Named::{Domain, Fails, None as Nothing, User};
    let sid = |last: u32| sid_from_parts(5, &[21, last]);
    // (spelling, each lookup and its answer, the SID and kind found; `None` for no account, `Err` for a failure)
    type Found = std::result::Result<Option<(u32, i32)>, ()>;
    type Case = (&'static str, &'static [(&'static str, Named)], Found);
    let cases: [Case; 9] = [
        ("alice", &[("alice", User)], Ok(Some((1, SidTypeUser)))),
        (r".\alice", &[(r"HOST\alice", User)], Ok(Some((1, SidTypeUser)))),
        (r".\nobody", &[(r"HOST\nobody", Nothing)], Ok(None)),
        (r"DOM\alice", &[(r"DOM\alice", User)], Ok(Some((1, SidTypeUser)))),
        // A user named as the computer.
        (
            "HOST",
            &[("HOST", Domain), (r"HOST\HOST", User)],
            Ok(Some((2, SidTypeUser))),
        ),
        // No user is: the domain is what the name names.
        (
            "HOST",
            &[("HOST", Domain), (r"HOST\HOST", Nothing)],
            Ok(Some((1, SidTypeDomain))),
        ),
        ("HOST", &[("HOST", Domain), (r"HOST\HOST", Fails)], Err(())),
        // Only a name that says no domain itself is looked up again.
        (r"DOM\", &[(r"DOM\", Domain)], Ok(Some((1, SidTypeDomain)))),
        ("dom@example", &[("dom@example", Domain)], Ok(Some((1, SidTypeDomain)))),
    ];
    for (case, (spelling, script, expected)) in cases.into_iter().enumerate() {
        let mut asked = Vec::new();
        let found = named_account(
            spelling,
            || Ok("HOST".to_owned()),
            |name| {
                asked.push(name.to_owned());
                let nth = asked.len();
                match script.get(nth - 1).map(|(_, answer)| *answer) {
                    Some(User) => Ok((sid(nth as u32), SidTypeUser)),
                    Some(Domain) => Ok((sid(nth as u32), SidTypeDomain)),
                    Some(Nothing) => Err(Error::no_account(AccountKey::Name(name.to_owned()))),
                    Some(Fails) => Err(Error::os("resolve SID", std::io::Error::other("no domain controller"))),
                    None => panic!("case {case}: `{name}` was looked up too"),
                }
            },
        );
        let names: Vec<&str> = script.iter().map(|(name, _)| *name).collect();
        assert_eq!(asked, names, "case {case}: `{spelling}`");
        let expected = expected.map(|found| found.map(|(nth, kind)| (sid(nth), kind)));
        assert_eq!(
            known_account(found).map_err(drop),
            expected,
            "case {case}: `{spelling}`"
        );
    }
}

/// This machine's name is read only for a name that needs it, and a read that fails is the lookup's failure.
#[skuld::test]
fn this_machines_name_is_read_only_for_a_name_that_needs_it() {
    let user = |_: &str| Ok((alices_sid(), SidTypeUser));
    for name in ["alice", r"DOM\alice"] {
        named_account(name, || panic!("the machine's name was read for `{name}`"), user).unwrap();
    }
    let unread = || Err(Error::os("read the name", std::io::Error::other("refused")));
    let failed = named_account(r".\alice", unread, user).expect_err("the machine's name could not be read");
    assert!(
        matches!(&failed, Error::Os { what, .. } if what == "read the name"),
        "{failed:?}"
    );
}

// lookup_growing ======================================================================================================

fn alices_name() -> Subject {
    Subject::new(Some("user.name"), "alice")
}

/// A lookup call that plays `steps` in order: each sets the two lengths and answers with a status, `0` for success.
fn scripted<const N: usize>(
    steps: [(u32, u32, u32); N],
) -> impl FnMut(*mut u16, &mut u32, *mut u16, &mut u32) -> std::io::Result<()> {
    let mut steps = steps.into_iter();
    move |_first, first_len, _domain, domain_len| {
        let (status, first, domain) = steps.next().expect("the call ran more often than scripted");
        *first_len = first;
        *domain_len = domain;
        if status == 0 {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(status as i32))
        }
    }
}

#[skuld::test]
fn a_lookup_that_needs_more_grows_the_buffers_to_what_it_reported_and_cuts_them_to_what_it_wrote() {
    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER as MORE;
    let call = scripted([(MORE, 10, 4), (0, 3, 2)]);

    let (first, domain) = lookup_growing(alices_name, LookupStep::Name, call).expect("the second call fits");

    assert_eq!((first.len(), domain.len()), (3, 2));
}

#[skuld::test]
fn a_lookup_that_asks_for_no_more_than_it_has_stops_with_an_os_error() {
    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER as MORE;
    // Asking again with the same lengths would change nothing, whether on the first call or a later one.
    let first_call = lookup_growing(alices_name, LookupStep::Name, scripted([(MORE, 0, 0)])).expect_err("no progress");
    let later_call =
        lookup_growing(alices_name, LookupStep::Name, scripted([(MORE, 5, 3), (MORE, 5, 3)])).expect_err("no progress");
    for err in [first_call, later_call] {
        assert!(matches!(err, Error::Os { .. }), "{err:?}");
        assert_eq!(err.to_string(), "failed to look up `user.name: alice`");
    }
}

#[skuld::test]
fn a_lookup_that_grows_one_buffer_and_not_the_other_keeps_the_larger() {
    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER as MORE;
    // The second answer needs less of the first buffer than it has, and more of the second. Each call
    // gets the lengths of the buffers it is passed; the first must not shrink between calls.
    let mut seen = Vec::new();
    let mut answers = scripted([(MORE, 10, 0), (MORE, 4, 6), (0, 4, 6)]);
    let call = |first: *mut u16, first_len: &mut u32, domain: *mut u16, domain_len: &mut u32| {
        seen.push((*first_len, *domain_len));
        answers(first, first_len, domain, domain_len)
    };
    let (first, domain) = lookup_growing(alices_name, LookupStep::Name, call).expect("it fits at last");
    assert_eq!((first.len(), domain.len()), (4, 6));
    assert_eq!(seen, [(0, 0), (10, 0), (10, 6)]);
}

#[skuld::test]
fn a_success_that_wrote_nothing_or_reports_more_than_it_was_given_is_an_os_error() {
    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER as MORE;
    let empty = lookup_growing(alices_name, LookupStep::Name, scripted([(MORE, 4, 2), (0, 0, 0)])).expect_err("empty");
    let past_first =
        lookup_growing(alices_name, LookupStep::Name, scripted([(MORE, 4, 2), (0, 5, 0)])).expect_err("past");
    let past_domain =
        lookup_growing(alices_name, LookupStep::Name, scripted([(MORE, 4, 2), (0, 4, 3)])).expect_err("past");
    // Success on the first call, with no buffer: the lengths cannot fit it.
    let unsized_ = lookup_growing(alices_name, LookupStep::Name, scripted([(0, 1, 0)])).expect_err("past");
    for err in [empty, past_first, past_domain, unsized_] {
        assert!(matches!(err, Error::Os { .. }), "{err:?}");
        assert_eq!(err.to_string(), "failed to look up `user.name: alice`");
    }
}

#[skuld::test]
fn a_lookup_that_fails_otherwise_goes_to_account_error() {
    let none_mapped = lookup_growing(alices_name, LookupStep::Name, scripted([(1332, 0, 0)])).expect_err("no account");
    assert!(matches!(none_mapped, Error::AccountLookup { .. }), "{none_mapped:?}");
    let other = lookup_growing(alices_name, LookupStep::Name, scripted([(8, 0, 0)])).expect_err("out of memory");
    assert!(matches!(other, Error::Os { .. }), "{other:?}");
}

#[skuld::test]
fn a_sid_is_cut_to_the_length_its_sub_authority_count_gives() {
    let sid = sid_from_parts(5, &[21, 1, 2]);
    let mut padded = sid.clone();
    padded.extend_from_slice(&[0; 9]);
    assert_eq!(whole_sid_prefix(padded), Some(sid.clone()));
    assert_eq!(whole_sid_prefix(sid[..sid.len() - 1].to_vec()), None);
    assert_eq!(whole_sid_prefix(Vec::new()), None);
    assert_eq!(whole_sid_prefix(vec![1]), None);
    assert_eq!(whole_sid_prefix(vec![2, 0, 0, 0, 0, 0, 0, 5]), None);
}

// Right ===============================================================================================================

#[skuld::test]
fn each_right_is_named_as_windows_names_it() {
    assert_eq!(Right::Service.name(), "SeServiceLogonRight");
    assert_eq!(Right::Batch.name(), "SeBatchLogonRight");
}

// account_error =======================================================================================================

#[skuld::test]
fn an_input_code_is_an_account_lookup_and_any_other_code_is_an_os_failure() {
    use LookupStep::{Name, ParseSid, Sid, VirtualSid};
    use windows_sys::Win32::Foundation::{
        ERROR_INVALID_PARAMETER, ERROR_INVALID_SID, ERROR_NONE_MAPPED, ERROR_NOT_ENOUGH_MEMORY,
    };
    let failed = |step, code: u32| account_error(alices_name(), step, std::io::Error::from_raw_os_error(code as i32));
    for step in [Name, Sid, ParseSid, VirtualSid] {
        for code in [ERROR_NONE_MAPPED, ERROR_INVALID_SID, ERROR_INVALID_PARAMETER] {
            let err = failed(step, code);
            let Error::AccountLookup { what, .. } = &err else {
                panic!("{step:?}, {code}: {err:?}");
            };
            // An account is said to be missing only by the code that says so, of a lookup of an account.
            let missing = code == ERROR_NONE_MAPPED && matches!(step, Name | Sid);
            assert_eq!(what.missing().is_some(), missing, "{step:?}, {code}");
            assert_eq!(err.raw_os_error(), Some(code as i32), "{step:?}, {code}");
        }
        let err = failed(step, ERROR_NOT_ENOUGH_MEMORY);
        assert!(matches!(err, Error::Os { .. }), "{step:?}: {err:?}");
    }
}

// known_account =======================================================================================================

/// Only an account the system says does not exist is "no account known": any other failure of the lookup (a
/// transient RPC or domain-controller error) is the error, so that it is no licence to take the registration for another account's.
#[skuld::test]
fn a_failed_lookup_is_no_account_only_when_the_account_does_not_exist() {
    let sid = system();
    assert_eq!(known_account(Ok(sid.clone())).unwrap(), Some(sid));

    let transient = Error::os(
        "look up account alice",
        std::io::Error::from_raw_os_error(windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as i32),
    );
    let failed = known_account::<Sid>(Err(transient)).unwrap_err();
    assert!(
        std::error::Error::source(&failed).is_some(),
        "the lookup's own error is kept: {failed:?}"
    );
}

#[skuld::test]
fn known_account_reads_a_missing_account_as_none() {
    let missing = sid_for_account_name("goetia-no-such-account-7f3a", None);
    assert_eq!(known_account(missing).expect("a missing account is an answer"), None);
}

/// The write refuses the account, so nobody is asked for its password first.
#[skuld::test]
fn an_install_asks_no_password_for_a_missing_account() {
    let name = "goetia-no-such-account-7f3a";
    let prompt = Stated::new(Reply::Typed("typed"));
    ask_ahead_from(
        Err(std::env::VarError::NotPresent),
        Ok(&prompt.remembered()),
        name,
        &nightly(),
        DaemonKind::Task,
        || require_user_account(name, Some(Written::Name(name))).map(DaemonAccount::User),
        || Ok(true),
    )
    .expect("the install goes on, and its write refuses the account");
    assert_eq!(prompt.asked(), []);
}

// service_account_sid =================================================================================================

/// A service with no account, and every spelling of a built-in that goetia registers or Windows reads back,
/// runs as that built-in's well-known SID, with no lookup.
#[skuld::test]
fn a_services_built_in_account_is_its_well_known_sid() {
    for (account, sid) in [
        (None, system()),
        (Some("LocalSystem"), system()),
        (Some(r"NT AUTHORITY\LocalService"), sid_from_parts(5, &[19])),
        (Some(r"nt authority\local service"), sid_from_parts(5, &[19])),
        (Some(r"NT AUTHORITY\NetworkService"), sid_from_parts(5, &[20])),
        (Some("NetworkService"), sid_from_parts(5, &[20])),
    ] {
        assert_eq!(service_account_sid(account, None).unwrap(), sid, "{account:?}");
    }
}

/// A spec that gave a SID names that SID, as `require_user_account` does: the account name it registers is not
/// looked up again, which could name another account.
#[skuld::test]
fn a_service_whose_spec_gave_a_sid_is_that_sid_with_no_lookup() {
    let users = sid_from_parts(5, &[32, 545]);

    let sid = service_account_sid(Some("no-such-account-goetia"), Some(Written::Sid("S-1-5-32-545")));

    assert_eq!(sid.unwrap(), users);
    let built_in = service_account_sid(Some("NetworkService"), Some(Written::Name("NetworkService")));
    assert_eq!(built_in.unwrap(), sid_from_parts(5, &[20]));
}

/// A virtual account's SID is computed from its service's name by the system, so it is had before the service
/// exists, with no lookup (`LookupAccountNameW` knows only names of services that exist). The name `Spooler` gives
/// what `NT SERVICE\Spooler` translates to, in any case.
#[skuld::test]
fn a_virtual_accounts_sid_is_had_before_its_service_exists() {
    let spooler = sid_from_parts(5, &[80, 3951239711, 1671533544, 1416304335, 3763227691, 3930497994]);
    assert_eq!(service_account_sid(Some(r"NT SERVICE\Spooler"), None).unwrap(), spooler);
    assert_eq!(service_account_sid(Some(r"nt service\SPOOLER"), None).unwrap(), spooler);

    let none = service_account_sid(Some(r"NT SERVICE\goetia-no-such-service"), None).unwrap();
    assert_eq!(none.len(), 8 + 4 * 6, "{none:?}");
    assert_eq!(none[..8], spooler[..8]);
    assert_ne!(none, spooler);
}
