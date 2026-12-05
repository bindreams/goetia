use std::sync::{Arc, Mutex};

use super::*;
use crate::backend::scm::sid::{Sid, sid_from_parts};
use crate::error::{Error, PasswordSource};
use crate::spec::{DaemonKind, Id};

fn id(name: &str) -> Id {
    Id::try_from(name.to_owned()).unwrap()
}

fn alice() -> Sid {
    sid_from_parts(5, &[21, 1, 2, 3, 1001])
}

fn bob() -> Sid {
    sid_from_parts(5, &[21, 1, 2, 3, 1002])
}

/// A prompt that gives the answers the test states, in order, and records the account of each ask. A clone shares
/// both, so a test keeps one after a manager takes another.
#[derive(Clone)]
pub(in crate::backend::scm) struct Stated {
    answers: Arc<Mutex<Vec<Result<String>>>>,
    pub(in crate::backend::scm) asked: Arc<Mutex<Vec<String>>>,
}

impl Stated {
    pub(in crate::backend::scm) fn answering(answers: Vec<Result<String>>) -> Self {
        Self {
            answers: Arc::new(Mutex::new(answers)),
            asked: Arc::default(),
        }
    }
}

impl PasswordPrompt for Stated {
    fn ask(&self, request: &PasswordRequest<'_>) -> Result<String> {
        self.asked.lock().unwrap().push(request.account.to_owned());
        self.answers.lock().unwrap().remove(0)
    }
}

/// Asks `prompt` for the password of `account`, whose SID is `sid`, for task `daemon`.
fn ask(prompt: &dyn PasswordPrompt, account: &str, sid: &Sid, daemon: &str) -> Result<String> {
    ask_for(prompt, account, sid, daemon, DaemonKind::Task)
}

/// [`ask`] for a daemon of `kind`.
fn ask_for(prompt: &dyn PasswordPrompt, account: &str, sid: &Sid, daemon: &str, kind: DaemonKind) -> Result<String> {
    prompt.ask(&PasswordRequest {
        account,
        sid,
        id: &id(daemon),
        kind,
    })
}

/// Each account is asked for its own password, once: a later ask for it (another daemon, the install's write after
/// its ask before the lock) takes its answer. Every spelling of an account has its SID, so it is one account.
#[skuld::test]
fn each_account_is_asked_once_for_its_own_password() {
    let stated = Stated::answering(vec![Ok("alice's".to_owned()), Ok("bob's".to_owned())]);
    let prompt = Remembered::new(stated.clone());

    assert_eq!(ask(&prompt, "alice", &alice(), "nightly").unwrap(), "alice's");
    assert_eq!(ask(&prompt, "bob", &bob(), "weekly").unwrap(), "bob's");
    assert_eq!(ask(&prompt, r".\alice", &alice(), "weekly").unwrap(), "alice's");
    assert_eq!(ask(&prompt, r"HOST\bob", &bob(), "nightly").unwrap(), "bob's");
    assert_eq!(*stated.asked.lock().unwrap(), ["alice", "bob"]);
}

/// Esc or Ctrl+D at the prompt fails the write that asked, and every later one for that account, as cancelled,
/// asking nothing more; another account is still asked.
#[skuld::test]
fn a_cancelled_prompt_fails_its_account_and_is_not_asked_again() {
    let cancelled = Error::PromptCancelled {
        account: "alice".to_owned(),
        kind: DaemonKind::Task,
    };
    let stated = Stated::answering(vec![Err(cancelled), Ok("bob's".to_owned())]);
    let prompt = Remembered::new(stated.clone());

    for daemon in ["nightly", "weekly"] {
        let err = ask(&prompt, "alice", &alice(), daemon).unwrap_err();
        assert!(
            matches!(err.unkept(), Error::PromptCancelled { account, kind: DaemonKind::Task } if account == "alice"),
            "{err:?}"
        );
        assert!(!err.interrupted(), "a cancel stops nothing");
    }
    assert_eq!(ask(&prompt, "bob", &bob(), "nightly").unwrap(), "bob's");
    assert_eq!(*stated.asked.lock().unwrap(), ["alice", "bob"]);
}

/// A later ask for a cancelled account says so of its own request: the account as it spelled it, and its kind.
#[skuld::test]
fn a_replayed_cancel_names_the_later_request() {
    let cancelled = Error::PromptCancelled {
        account: "alice".to_owned(),
        kind: DaemonKind::Task,
    };
    let stated = Stated::answering(vec![Err(cancelled)]);
    let prompt = Remembered::new(stated.clone());

    ask(&prompt, "alice", &alice(), "nightly").unwrap_err();
    let err = ask_for(&prompt, r".\alice", &alice(), "frpc", DaemonKind::Service).unwrap_err();
    assert!(
        matches!(err.unkept(), Error::PromptCancelled { account, kind: DaemonKind::Service } if account == r".\alice"),
        "{err:?}"
    );
    assert_eq!(*stated.asked.lock().unwrap(), ["alice"]);
}

/// A failure of the prompt is reported with its cause, for that ask and every later one for the account, each naming
/// its own request, and names the variable as the way forward; another account is still asked.
#[skuld::test]
fn a_failed_prompt_is_reported_with_its_cause_every_time() {
    let failed = Error::PromptFailed {
        account: "alice".to_owned(),
        kind: DaemonKind::Task,
        source: Box::new(std::io::Error::other("the console went away")),
    };
    let stated = Stated::answering(vec![Err(failed), Ok("bob's".to_owned())]);
    let prompt = Remembered::new(stated.clone());

    for (account, kind, named) in [
        ("alice", DaemonKind::Task, "task account `alice`"),
        (r".\alice", DaemonKind::Service, r"service account `.\alice`"),
    ] {
        let err = ask_for(&prompt, account, &alice(), "nightly", kind).unwrap_err();
        assert_eq!(
            err.report().to_string(),
            format!(
                "failed to ask for the password of {named}: the console went away. Set GOETIA_SERVICE_PASSWORD and \
                 run the command again."
            )
        );
    }
    assert_eq!(ask(&prompt, "bob", &bob(), "nightly").unwrap(), "bob's");
    assert_eq!(*stated.asked.lock().unwrap(), ["alice", "bob"]);
}

/// Ctrl+C at the prompt stops the command: that ask and every later one, for any account, fail as interrupted, and
/// nothing more is asked. Each error names its own request.
#[skuld::test]
fn an_interrupted_prompt_fails_every_later_ask_of_any_account() {
    let interrupted = Error::PromptInterrupted {
        account: "alice".to_owned(),
        kind: DaemonKind::Task,
    };
    let stated = Stated::answering(vec![Err(interrupted)]);
    let prompt = Remembered::new(stated.clone());

    for (account, sid, kind) in [
        ("alice", alice(), DaemonKind::Task),
        ("bob", bob(), DaemonKind::Task),
        (r".\alice", alice(), DaemonKind::Service),
    ] {
        let err = ask_for(&prompt, account, &sid, "nightly", kind).unwrap_err();
        assert!(err.interrupted(), "{account}: {err:?}");
        assert!(
            matches!(err.unkept(), Error::PromptInterrupted { account: a, kind: k } if a == account && *k == kind),
            "{account}: {err:?}"
        );
    }
    assert_eq!(*stated.asked.lock().unwrap(), ["alice"]);
}

/// An error of a library's prompt that is not one of a prompt's own (a cancel, a failure to ask, an interrupt) is
/// reported as it is, at that ask and every later one for the account: its class, and so its exit code and remedy,
/// survive. A later ask for another daemon names its own request around it, since the error was made for the first;
/// a later ask for the same daemon (the install's write after its ask ahead) has nothing to add.
#[skuld::test]
fn an_error_of_another_class_is_reported_as_it_is() {
    let other = || Error::StopActionUnreadable {
        id: "nightly".to_owned(),
        source: Box::new(Error::NotInstalled {
            id: "nightly".to_owned(),
        }),
    };
    let stated = Stated::answering(vec![Err(other())]);
    let prompt = Remembered::new(stated.clone());

    let first = ask(&prompt, "alice", &alice(), "nightly").unwrap_err();
    let again = ask(&prompt, "alice", &alice(), "nightly").unwrap_err();
    for err in [&first, &again] {
        assert!(
            matches!(err, Error::Kept(_))
                && matches!(err.unkept(), Error::StopActionUnreadable { id, .. } if id == "nightly"),
            "{err:?}"
        );
    }
    let later = ask(&prompt, "alice", &alice(), "weekly").unwrap_err();
    let Error::Step { what, source } = &later else {
        panic!("{later:?}")
    };
    assert_eq!(
        what,
        "no password of task account `alice` for `weekly`: the account's ask failed earlier"
    );
    assert!(
        matches!(source.unkept(), Error::StopActionUnreadable { id, .. } if id == "nightly"),
        "{later:?}"
    );
    for err in [&first, &again, &later] {
        assert_eq!(err.cause().remedy(), other().remedy(), "{err:?}");
        assert_eq!(err.cause().is_indeterminate(), other().is_indeterminate(), "{err:?}");
    }
    assert_eq!(*stated.asked.lock().unwrap(), ["alice"]);
}

/// Asks `prompt` for the password of `account`, whose SID is `sid`, for daemon `daemon` of `kind`, and records in
/// `ledger` that the daemon's write passed it; the password.
fn write(prompt: &Remembered, ledger: &Ledger, account: &str, sid: &Sid, daemon: &str, kind: DaemonKind) -> String {
    let given = prompt
        .given(&PasswordRequest {
            account,
            sid,
            id: &id(daemon),
            kind,
        })
        .unwrap();
    ledger.written(&id(daemon), Some(&given));
    given.into_password()
}

/// An answer asked for ahead of an install that then wrote nothing (it found the daemon up to date, or its write
/// failed) was given to no write: a refused logon of that daemon is not the prompt's, and its account's answer stays.
#[skuld::test]
fn an_answer_no_write_passed_is_not_forgotten() {
    let stated = Stated::answering(vec![Ok("right".to_owned()), Ok("asked again".to_owned())]);
    let (prompt, ledger) = (Remembered::new(stated.clone()), Ledger::default());
    assert_eq!(ask(&prompt, "alice", &alice(), "nightly").unwrap(), "right");

    assert_eq!(ledger.refused(&id("nightly"), Some(&prompt)), PasswordSource::Earlier);
    assert_eq!(ask(&prompt, "alice", &alice(), "weekly").unwrap(), "right");
    assert_eq!(*stated.asked.lock().unwrap(), ["alice"]);
}

/// A refused logon forgets only the answer its daemon's write passed: an answer typed for the account since (after
/// another daemon's write was rejected) stays for the account's next daemon. One typed since with the same text is the
/// same wrong password, and is forgotten too.
#[skuld::test]
fn a_refused_logon_forgets_only_the_answer_its_write_passed() {
    for (retyped, next, asks) in [("right", "right", 2), ("typo", "asked again", 3)] {
        let stated = Stated::answering(vec![
            Ok("typo".to_owned()),
            Ok(retyped.to_owned()),
            Ok("asked again".to_owned()),
        ]);
        let (prompt, ledger) = (Remembered::new(stated.clone()), Ledger::default());
        for daemon in ["frpc", "nightly"] {
            assert_eq!(
                write(&prompt, &ledger, "alice", &alice(), daemon, DaemonKind::Task),
                "typo"
            );
        }
        assert_eq!(ledger.refused(&id("nightly"), Some(&prompt)), PasswordSource::Prompt);
        assert_eq!(
            write(&prompt, &ledger, "alice", &alice(), "weekly", DaemonKind::Task),
            retyped
        );

        assert_eq!(
            ledger.refused(&id("frpc"), Some(&prompt)),
            PasswordSource::Prompt,
            "frpc's password came from the prompt"
        );
        assert_eq!(ask(&prompt, "alice", &alice(), "hourly").unwrap(), next, "{retyped}");
        assert_eq!(stated.asked.lock().unwrap().len(), asks, "{retyped}");
    }
}

/// Daemons whose writes passed the same wrong answer are each told it came from the prompt, whichever is refused
/// first; the account is asked again after.
#[skuld::test]
fn daemons_given_one_wrong_answer_are_each_told_it_came_from_the_prompt() {
    let stated = Stated::answering(vec![Ok("typo".to_owned()), Ok("right".to_owned())]);
    let (prompt, ledger) = (Remembered::new(stated.clone()), Ledger::default());
    for daemon in ["frpc", "sshd"] {
        assert_eq!(
            write(&prompt, &ledger, r".\alice", &alice(), daemon, DaemonKind::Service),
            "typo"
        );
    }

    assert_eq!(ledger.refused(&id("frpc"), Some(&prompt)), PasswordSource::Prompt);
    assert_eq!(ledger.refused(&id("sshd"), Some(&prompt)), PasswordSource::Prompt);
    assert_eq!(ask(&prompt, "alice", &alice(), "nightly").unwrap(), "right");
    assert_eq!(*stated.asked.lock().unwrap(), [r".\alice", "alice"]);
}

/// A daemon whose latest write passed the variable's password is told so, and its refused logon forgets nothing,
/// even when an earlier write of it passed the prompt's answer.
#[skuld::test]
fn a_refused_logon_of_the_variables_password_forgets_nothing() {
    let stated = Stated::answering(vec![Ok("typed".to_owned()), Ok("asked again".to_owned())]);
    let (prompt, ledger) = (Remembered::new(stated.clone()), Ledger::default());
    assert_eq!(
        write(&prompt, &ledger, "alice", &alice(), "nightly", DaemonKind::Task),
        "typed"
    );
    ledger.written(&id("nightly"), Some(&Given::Variable("set".to_owned())));

    assert_eq!(ledger.refused(&id("nightly"), Some(&prompt)), PasswordSource::Variable);
    assert_eq!(ask(&prompt, "alice", &alice(), "weekly").unwrap(), "typed");
    assert_eq!(*stated.asked.lock().unwrap(), ["alice"]);
}

/// A write rejected for the prompt's answer forgets it, if it is still the account's, and says the prompt gave it; one
/// rejected for the variable's forgets nothing.
#[skuld::test]
fn a_rejected_write_forgets_the_answer_it_passed() {
    let stated = Stated::answering(vec![Ok("typo".to_owned()), Ok("right".to_owned())]);
    let prompt = Remembered::new(stated.clone());
    let (sid, nightly) = (alice(), id("nightly"));
    let typo = prompt
        .given(&PasswordRequest {
            account: "alice",
            sid: &sid,
            id: &nightly,
            kind: DaemonKind::Task,
        })
        .unwrap();

    assert!(!prompt.rejected(&Given::Variable("set".to_owned())));
    assert_eq!(ask(&prompt, "alice", &alice(), "weekly").unwrap(), "typo");
    assert!(prompt.rejected(&typo));
    assert_eq!(ask(&prompt, "alice", &alice(), "weekly").unwrap(), "right");
    assert!(prompt.rejected(&typo), "a stale answer is still the prompt's");
    assert_eq!(ask(&prompt, "alice", &alice(), "hourly").unwrap(), "right");
    assert_eq!(*stated.asked.lock().unwrap(), ["alice", "alice"]);
}
