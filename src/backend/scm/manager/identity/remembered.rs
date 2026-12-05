//! The prompt the manager asks: the one it was given, asked once per account.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use super::{Given, PasswordPrompt, PasswordRequest};
use crate::backend::scm::sid::Sid;
use crate::error::{Error, Result, SharedError};
use crate::spec::Id;

/// A prompt asked at most once per account, by the SID [`PasswordRequest::sid`] carries: a later ask for the account
/// (another daemon, another spelling, the install's write after its ask before the lock) takes the first one's
/// outcome without asking, and a cancel or a failure to ask says it of the later request's own account and kind; any
/// other error of the prompt is reported as it is, under the later request's daemon. An interrupt
/// ([`Error::PromptInterrupted`]) is the command's: every later ask, for any account, fails with it and nothing more is
/// asked. It keeps the answer each daemon's write passed ([`Remembered::written`]), so that an account that refuses
/// it forgets the answer ([`Remembered::refused`]).
///
/// Asks wait for one another: the lock is held across the given prompt's ask, so an account is never asked twice at
/// once.
pub(in crate::backend::scm) struct Remembered {
    inner: Box<dyn PasswordPrompt>,
    memo: Mutex<Memo>,
}

#[derive(Default)]
struct Memo {
    /// The outcome of each account's ask, by SID.
    asked: HashMap<Sid, Outcome>,
    /// The prompt's answer each daemon's latest write passed, by the daemon's id. A daemon whose latest write
    /// passed the variable's password, or that no write passed one, has none.
    written: HashMap<String, Typed>,
    /// Whether a person interrupted a prompt, which stops the command.
    interrupted: bool,
}

/// An answer of the prompt, and the account it was given for.
#[derive(Clone)]
struct Typed {
    sid: Sid,
    password: String,
}

/// How an account's ask went, without the request it was made for.
#[derive(Clone)]
enum Outcome {
    Answered(String),
    /// [`Error::PromptCancelled`].
    Cancelled,
    /// [`Error::PromptFailed`], by its cause.
    Failed(SharedError),
    /// Any other error of the prompt, kept as it is.
    Other(Arc<Error>),
}

impl Outcome {
    /// The outcome `asked` gives, which was not an interrupt.
    fn of(asked: Result<String>) -> Outcome {
        match asked {
            Ok(password) => Outcome::Answered(password),
            Err(Error::PromptCancelled { .. }) => Outcome::Cancelled,
            Err(Error::PromptFailed { source, .. }) => Outcome::Failed(Arc::from(source)),
            Err(other) => Outcome::Other(Arc::new(other)),
        }
    }

    /// This outcome as the answer to `request`. `replayed`: an earlier request's ask had it, so an error of another
    /// class, made for that request, is set under this one's daemon.
    fn answer(&self, request: &PasswordRequest<'_>, replayed: bool) -> Result<String> {
        let (account, kind) = (request.account.to_owned(), request.kind);
        match self {
            Outcome::Answered(password) => Ok(password.clone()),
            Outcome::Cancelled => Err(Error::PromptCancelled { account, kind }),
            Outcome::Failed(cause) => Err(Error::PromptFailed {
                account,
                kind,
                source: Box::new(Arc::clone(cause)),
            }),
            Outcome::Other(kept) if replayed => Err(Error::Step {
                what: format!(
                    "no password of {kind} account `{account}` for `{}`, whose ask failed earlier",
                    request.id
                ),
                source: Box::new(Error::kept(kept)),
            }),
            Outcome::Other(kept) => Err(Error::kept(kept)),
        }
    }
}

impl Remembered {
    pub(in crate::backend::scm) fn new(inner: impl PasswordPrompt + 'static) -> Self {
        Self {
            inner: Box::new(inner),
            memo: Mutex::default(),
        }
    }

    /// Records that daemon `id`'s write passes `given`, in place of what its earlier write passed.
    pub(in crate::backend::scm) fn written(&self, id: &Id, given: &Given) {
        let mut memo = self.memo();
        match given {
            Given::Variable(_) => memo.written.remove(id.as_str()),
            Given::Prompt { sid, password } => memo.written.insert(
                id.to_string(),
                Typed {
                    sid: sid.clone(),
                    password: password.clone(),
                },
            ),
        };
    }

    /// After daemon `id`'s account refused the password its latest write passed: whether that was the prompt's
    /// answer. If the account's answer is still that one, it is forgotten, so that the next ask for the account asks
    /// again; an answer given since stays.
    pub(in crate::backend::scm) fn refused(&self, id: &Id) -> bool {
        let mut memo = self.memo();
        let Some(Typed { sid, password }) = memo.written.get(id.as_str()).cloned() else {
            return false;
        };
        if matches!(memo.asked.get(&sid), Some(Outcome::Answered(current)) if *current == password) {
            memo.asked.remove(&sid);
        }
        true
    }

    fn memo(&self) -> std::sync::MutexGuard<'_, Memo> {
        self.memo.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl PasswordPrompt for Remembered {
    fn ask(&self, request: &PasswordRequest<'_>) -> Result<String> {
        let mut memo = self.memo();
        let interrupted = || Error::PromptInterrupted {
            account: request.account.to_owned(),
            kind: request.kind,
        };
        if memo.interrupted {
            return Err(interrupted());
        }
        if let Some(outcome) = memo.asked.get(request.sid) {
            return outcome.answer(request, true);
        }
        let asked = self.inner.ask(request);
        if asked.as_ref().is_err_and(Error::interrupted) {
            memo.interrupted = true;
            return Err(interrupted());
        }
        let outcome = Outcome::of(asked);
        let answer = outcome.answer(request, false);
        memo.asked.insert(request.sid.to_vec(), outcome);
        answer
    }
}

#[cfg(test)]
#[path = "remembered_tests.rs"]
pub(in crate::backend::scm) mod remembered_tests;
