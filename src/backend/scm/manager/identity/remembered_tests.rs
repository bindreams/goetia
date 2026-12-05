use std::sync::Mutex;

use super::*;
use crate::backend::scm::sid::{Sid, sid_from_parts};
use crate::error::Error;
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

/// A prompt that gives the answers the test states, in order, and records the account of each ask.
struct Stated {
    answers: Mutex<Vec<Result<String>>>,
    asked: Mutex<Vec<String>>,
}

impl Stated {
    fn answering(answers: Vec<Result<String>>) -> Self {
        Self {
            answers: Mutex::new(answers),
            asked: Mutex::default(),
        }
    }
}

impl PasswordPrompt for &Stated {
    fn ask(&self, request: &PasswordRequest<'_>) -> Result<String> {
        self.asked.lock().unwrap().push(request.account.to_owned());
        self.answers.lock().unwrap().remove(0)
    }
}

/// Asks `prompt` for the password of `account`, whose SID is `sid`, for daemon `daemon`.
fn ask(prompt: &dyn PasswordPrompt, account: &str, sid: &Sid, daemon: &str) -> Result<String> {
    prompt.ask(&PasswordRequest {
        account,
        sid,
        id: &id(daemon),
        kind: DaemonKind::Task,
    })
}

/// Each account is asked for its own password, once: a later ask for it (another daemon, the install's write after
/// its ask before the lock) takes its answer. Every spelling of an account has its SID, so it is one account.
#[skuld::test]
fn each_account_is_asked_once_for_its_own_password() {
    let stated = Stated::answering(vec![Ok("alice's".to_owned()), Ok("bob's".to_owned())]);
    let prompt = Remembered::new(&stated);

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
    let prompt = Remembered::new(&stated);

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

/// A failure of the prompt is reported with its cause, for that ask and every later one for the account, and names
/// the variable as the way forward; another account is still asked.
#[skuld::test]
fn a_failed_prompt_is_reported_with_its_cause_every_time() {
    let failed = Error::PromptFailed {
        account: "alice".to_owned(),
        kind: DaemonKind::Task,
        source: Box::new(std::io::Error::other("the console went away")),
    };
    let stated = Stated::answering(vec![Err(failed), Ok("bob's".to_owned())]);
    let prompt = Remembered::new(&stated);

    for daemon in ["nightly", "weekly"] {
        let err = ask(&prompt, "alice", &alice(), daemon).unwrap_err();
        assert_eq!(
            err.report().to_string(),
            "failed to ask for the password of task account `alice`: the console went away. Set \
             GOETIA_SERVICE_PASSWORD and run the command again."
        );
    }
    assert_eq!(ask(&prompt, "bob", &bob(), "nightly").unwrap(), "bob's");
    assert_eq!(*stated.asked.lock().unwrap(), ["alice", "bob"]);
}

/// Ctrl+C at the prompt stops the command: that ask and every later one, for any account, fail as interrupted, and
/// nothing more is asked.
#[skuld::test]
fn an_interrupted_prompt_fails_every_later_ask_of_any_account() {
    let interrupted = Error::PromptInterrupted {
        account: "alice".to_owned(),
        kind: DaemonKind::Task,
    };
    let stated = Stated::answering(vec![Err(interrupted)]);
    let prompt = Remembered::new(&stated);

    for (account, sid) in [("alice", alice()), ("bob", bob()), ("alice", alice())] {
        let err = ask(&prompt, account, &sid, "nightly").unwrap_err();
        assert!(err.interrupted(), "{account}: {err:?}");
    }
    assert_eq!(*stated.asked.lock().unwrap(), ["alice"]);
}
