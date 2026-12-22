//! The prompt the manager asks: the one it was given, asked once per account.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use super::{PasswordPrompt, PasswordRequest};
use crate::backend::scm::sid::Sid;
use crate::error::{PromptError, SharedError};

/// A prompt asked at most once per account, by the SID [`PasswordRequest::sid`] carries: a later ask for the account
/// (another daemon, another spelling, the install's write after its ask before the lock) takes the first one's
/// outcome without asking, and a cancel or a failure to ask is reported with the later request's account and kind. An
/// interrupt is the command's: every later ask, for any account, is one too and nothing more is asked. An account that
/// refuses its answer is [forgotten](Remembered::forget), and asked again.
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

/// How an account's ask went. An interrupt is no account's: see [`Memo::interrupted`].
enum Outcome {
    Answered(String),
    Cancelled,
    /// The prompt failed, by its cause.
    Failed(SharedError),
}

impl Outcome {
    fn answer(&self) -> Result<String, PromptError> {
        match self {
            Outcome::Answered(password) => Ok(password.clone()),
            Outcome::Cancelled => Err(PromptError::Cancelled),
            Outcome::Failed(cause) => Err(PromptError::Failed(Box::new(Arc::clone(cause)))),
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

    /// Forgets what the account of `sid` was given, so that its next ask asks again. For when a logon refuses the
    /// password a write passed.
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
    fn ask(&self, request: &PasswordRequest<'_>) -> Result<String, PromptError> {
        let mut memo = self.memo();
        if memo.interrupted {
            return Err(PromptError::Interrupted);
        }
        if let Some(outcome) = memo.asked.get(request.sid) {
            return outcome.answer();
        }
        let outcome = match self.inner.ask(request) {
            Ok(password) => Outcome::Answered(password),
            Err(PromptError::Cancelled) => Outcome::Cancelled,
            Err(PromptError::Failed(cause)) => Outcome::Failed(Arc::from(cause)),
            Err(PromptError::Interrupted) => {
                memo.interrupted = true;
                return Err(PromptError::Interrupted);
            }
        };
        let answer = outcome.answer();
        memo.asked.insert(request.sid.to_vec(), outcome);
        answer
    }
}

#[cfg(test)]
#[path = "remembered_tests.rs"]
pub(in crate::backend::scm) mod remembered_tests;
