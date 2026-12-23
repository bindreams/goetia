use std::sync::{Arc, Mutex};

use super::super::password_from;
use super::*;
use crate::backend::scm::sid::{Sid, sid_from_parts};
use crate::error::{Error, Result};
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
    answers: Arc<Mutex<Vec<std::result::Result<String, PromptError>>>>,
    pub(in crate::backend::scm) asked: Arc<Mutex<Vec<String>>>,
}

impl Stated {
    pub(in crate::backend::scm) fn answering(answers: Vec<std::result::Result<String, PromptError>>) -> Self {
        Self {
            answers: Arc::new(Mutex::new(answers)),
            asked: Arc::default(),
        }
    }
}

impl PasswordPrompt for Stated {
    fn ask(&self, request: &PasswordRequest<'_>) -> std::result::Result<String, PromptError> {
        self.asked.lock().unwrap().push(request.account.to_owned());
        self.answers.lock().unwrap().remove(0)
    }
}

/// Asks `prompt` for the password of `account`, whose SID is `sid`, for task `daemon`, as a write does.
fn ask(prompt: &Remembered, account: &str, sid: &Sid, daemon: &str) -> Result<Answer<String>> {
    ask_for(prompt, account, sid, daemon, DaemonKind::Task)
}

/// [`ask`] for a daemon of `kind`.
fn ask_for(prompt: &Remembered, account: &str, sid: &Sid, daemon: &str, kind: DaemonKind) -> Result<Answer<String>> {
    let unset = Err(std::env::VarError::NotPresent);
    password_from(unset, Ok(prompt), account, &id(daemon), kind, || Ok(sid.clone()))
}

fn known(password: &str) -> Answer<String> {
    Answer::Known(password.to_owned())
}

/// Each account is asked for its own password, once: the ask a person answers gives no password, and a later ask for
/// the account (the write once it has read again, another daemon) has it. Every spelling of an account has its SID, so
/// it is one account.
#[skuld::test]
fn each_account_is_asked_once_for_its_own_password() {
    let stated = Stated::answering(vec![Ok("alice's".to_owned()), Ok("bob's".to_owned())]);
    let prompt = Remembered::new(stated.clone());

    assert_eq!(ask(&prompt, "alice", &alice(), "nightly").unwrap(), Answer::Asked);
    assert_eq!(ask(&prompt, "bob", &bob(), "weekly").unwrap(), Answer::Asked);
    assert_eq!(ask(&prompt, "alice", &alice(), "nightly").unwrap(), known("alice's"));
    assert_eq!(ask(&prompt, r".\alice", &alice(), "weekly").unwrap(), known("alice's"));
    assert_eq!(ask(&prompt, r"HOST\bob", &bob(), "nightly").unwrap(), known("bob's"));
    assert_eq!(*stated.asked.lock().unwrap(), ["alice", "bob"]);
}

/// An ask that waited while a person answered another one (two threads share a manager) is as old as that one: it says
/// that someone was asked, though the answer is there, and the next ask has it.
#[skuld::test]
fn an_ask_that_waited_for_another_says_a_person_was_asked() {
    let stated = Stated::answering(vec![Ok("alice's".to_owned())]);
    let prompt = Remembered::new(stated.clone());
    assert_eq!(ask(&prompt, "alice", &alice(), "nightly").unwrap(), Answer::Asked);
    let request = PasswordRequest {
        account: "alice",
        sid: &alice(),
        id: &id("weekly"),
        kind: DaemonKind::Task,
    };

    let the_lock_was_not_free = None;
    assert_eq!(
        prompt.ask_holding(the_lock_was_not_free, &request).unwrap(),
        Answer::Asked
    );

    assert_eq!(prompt.ask(&request).unwrap(), known("alice's"));
    assert_eq!(*stated.asked.lock().unwrap(), ["alice"]);
}

/// Whether the lock was free is how an ask knows that it did not wait for another, during which a person may have typed.
#[skuld::test]
fn the_lock_is_free_only_while_nobody_holds_it() {
    let prompt = Remembered::new(Stated::answering(Vec::new()));
    let held = prompt.free_memo().expect("nobody holds it");

    assert!(prompt.free_memo().is_none());

    drop(held);
    assert!(prompt.free_memo().is_some());
}

/// Ctrl+D at the prompt fails the write that asked, and every later one for that account, as cancelled,
/// asking nothing more; another account is still asked.
#[skuld::test]
fn a_cancelled_prompt_fails_its_account_and_is_not_asked_again() {
    let stated = Stated::answering(vec![Err(PromptError::Cancelled), Ok("bob's".to_owned())]);
    let prompt = Remembered::new(stated.clone());

    for daemon in ["nightly", "weekly"] {
        let err = ask(&prompt, "alice", &alice(), daemon).unwrap_err();
        assert!(
            matches!(err.unkept(), Error::PromptCancelled { account, kind: DaemonKind::Task } if account == "alice"),
            "{err:?}"
        );
        assert!(!err.interrupted(), "a cancel stops nothing");
    }
    assert_eq!(ask(&prompt, "bob", &bob(), "nightly").unwrap(), Answer::Asked);
    assert_eq!(*stated.asked.lock().unwrap(), ["alice", "bob"]);
}

/// A later ask for a cancelled account says so of its own request: the account as it spelled it, and its kind.
#[skuld::test]
fn a_replayed_cancel_names_the_later_request() {
    let stated = Stated::answering(vec![Err(PromptError::Cancelled)]);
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
    let failed = PromptError::Failed(Box::new(std::io::Error::other("the console went away")));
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
    assert_eq!(ask(&prompt, "bob", &bob(), "nightly").unwrap(), Answer::Asked);
    assert_eq!(*stated.asked.lock().unwrap(), ["alice", "bob"]);
}

/// Ctrl+C at the prompt stops the command: that ask and every later one, for any account, fail as interrupted, and
/// nothing more is asked. Each error names its own request.
#[skuld::test]
fn an_interrupted_prompt_fails_every_later_ask_of_any_account() {
    let stated = Stated::answering(vec![Err(PromptError::Interrupted)]);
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

/// An account that refused its answer is asked again at its next ask; another account keeps its answer.
#[skuld::test]
fn a_forgotten_account_is_asked_again_and_the_others_are_not() {
    let stated = Stated::answering(vec![
        Ok("typo".to_owned()),
        Ok("bob's".to_owned()),
        Ok("right".to_owned()),
    ]);
    let prompt = Remembered::new(stated.clone());
    assert_eq!(ask(&prompt, "alice", &alice(), "nightly").unwrap(), Answer::Asked);
    assert_eq!(ask(&prompt, "alice", &alice(), "nightly").unwrap(), known("typo"));
    assert_eq!(ask(&prompt, "bob", &bob(), "nightly").unwrap(), Answer::Asked);

    prompt.forget(&alice());
    assert_eq!(ask(&prompt, r".\alice", &alice(), "weekly").unwrap(), Answer::Asked);
    assert_eq!(ask(&prompt, "alice", &alice(), "hourly").unwrap(), known("right"));
    assert_eq!(ask(&prompt, "bob", &bob(), "weekly").unwrap(), known("bob's"));
    assert_eq!(*stated.asked.lock().unwrap(), ["alice", "bob", r".\alice"]);
}

/// Forgetting every answer asks each account again, and does not lift an interrupt: the command stays stopped.
#[skuld::test]
fn forgetting_every_answer_asks_each_account_again_but_an_interrupt_stays() {
    let stated = Stated::answering(vec![
        Ok("alice's".to_owned()),
        Ok("bob's".to_owned()),
        Ok("alice's again".to_owned()),
        Ok("bob's again".to_owned()),
    ]);
    let prompt = Remembered::new(stated.clone());
    ask(&prompt, "alice", &alice(), "nightly").unwrap();
    ask(&prompt, "bob", &bob(), "nightly").unwrap();

    prompt.forget_every();
    for (account, sid, again) in [("alice", alice(), "alice's again"), ("bob", bob(), "bob's again")] {
        assert_eq!(ask(&prompt, account, &sid, "weekly").unwrap(), Answer::Asked);
        assert_eq!(ask(&prompt, account, &sid, "weekly").unwrap(), known(again));
    }
    assert_eq!(*stated.asked.lock().unwrap(), ["alice", "bob", "alice", "bob"]);

    let stopped = Remembered::new(Stated::answering(vec![Err(PromptError::Interrupted)]));
    assert!(ask(&stopped, "alice", &alice(), "nightly").unwrap_err().interrupted());
    stopped.forget_every();
    assert!(ask(&stopped, "bob", &bob(), "nightly").unwrap_err().interrupted());
}
