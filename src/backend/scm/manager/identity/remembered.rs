//! The prompt the manager asks: the one it was given, asked once per account.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use super::{PasswordPrompt, PasswordRequest};
use crate::backend::scm::sid::Sid;
use crate::error::{Error, Result, SharedError};
use crate::spec::Id;

/// A prompt asked at most once per account, by the SID [`PasswordRequest::sid`] carries: a later ask for the account
/// (another daemon, another spelling, the install's write after its ask before the lock) takes the first one's
/// outcome without asking, and a cancel or a failure to ask says it of the later request's own account and kind; any
/// other error of the prompt is reported as it is, under the later request's daemon when that is another. An
/// interrupt ([`Error::PromptInterrupted`]) is the command's: every later ask, for any account, fails with it and
/// nothing more is asked. An account that refuses its answer is [forgotten](Remembered::forget), and asked again.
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
    /// Whether a person interrupted a prompt, which stops the command.
    interrupted: bool,
}

/// How an account's ask went, without the request it was made for.
#[derive(Clone)]
enum Outcome {
    Answered(String),
    /// [`Error::PromptCancelled`].
    Cancelled,
    /// [`Error::PromptFailed`], by its cause.
    Failed(SharedError),
    /// Any other error of the prompt, kept as it is, and the daemon whose ask it was made for.
    Other {
        kept: Arc<Error>,
        id: Id,
    },
}

impl Outcome {
    /// The outcome `asked` gives for `request`, which was not an interrupt.
    fn of(asked: Result<String>, request: &PasswordRequest<'_>) -> Outcome {
        match asked {
            Ok(password) => Outcome::Answered(password),
            Err(Error::PromptCancelled { .. }) => Outcome::Cancelled,
            Err(Error::PromptFailed { source, .. }) => Outcome::Failed(Arc::from(source)),
            Err(other) => Outcome::Other {
                kept: Arc::new(other),
                id: request.id.clone(),
            },
        }
    }

    /// This outcome as the answer to `request`. An error of another class, made for another daemon's request, is set
    /// under this one's daemon.
    fn answer(&self, request: &PasswordRequest<'_>) -> Result<String> {
        let (account, kind) = (request.account.to_owned(), request.kind);
        match self {
            Outcome::Answered(password) => Ok(password.clone()),
            Outcome::Cancelled => Err(Error::PromptCancelled { account, kind }),
            Outcome::Failed(cause) => Err(Error::PromptFailed {
                account,
                kind,
                source: Box::new(Arc::clone(cause)),
            }),
            Outcome::Other { kept, id } if id != request.id => Err(Error::Step {
                what: format!(
                    "no password of {kind} account `{account}` for `{}`: the account's ask failed earlier",
                    request.id
                ),
                source: Box::new(Error::kept(kept)),
            }),
            Outcome::Other { kept, .. } => Err(Error::kept(kept)),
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

    /// Forgets what the account of `sid` was given, so that its next ask asks again: what a logon that refused the
    /// password a write passed does. It is forgotten whatever gave that password, and whatever the cause of the
    /// refusal (a locked-out account, no right to log on as a service): the command cannot tell them apart, and asking
    /// again costs a person one prompt, where keeping a wrong answer would fail every later daemon of the account.
    pub(in crate::backend::scm) fn forget(&self, sid: &[u8]) {
        self.memo().asked.remove(sid);
    }

    /// [`Self::forget`] for every account: when the account that refused cannot be told.
    pub(in crate::backend::scm) fn forget_every(&self) {
        self.memo().asked.clear();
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
            return outcome.answer(request);
        }
        let asked = self.inner.ask(request);
        if asked.as_ref().is_err_and(Error::interrupted) {
            memo.interrupted = true;
            return Err(interrupted());
        }
        let outcome = Outcome::of(asked, request);
        let answer = outcome.answer(request);
        memo.asked.insert(request.sid.to_vec(), outcome);
        answer
    }
}

#[cfg(test)]
#[path = "remembered_tests.rs"]
pub(in crate::backend::scm) mod remembered_tests;
