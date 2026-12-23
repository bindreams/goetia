//! The prompt the manager asks: the one it was given, asked once per account.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};

use super::{Answer, PasswordPrompt, PasswordRequest};
use crate::backend::scm::sid::Sid;
use crate::error::{PromptError, SharedError};

/// A prompt asked at most once per account, by the SID [`PasswordRequest::sid`] carries. The ask a person answers is
/// [`Answer::Asked`], without the password; a later ask for the account (the write once it has read again, another
/// daemon, another spelling) is [`Answer::Known`] with it, and asks nobody. A cancel or a failure to ask is an error, of
/// that ask and of every later one for the account, reported with the later request's account and kind. An
/// interrupt is the command's: every later ask, for any account, is one too and nothing more is asked. An account that
/// refuses its answer is [forgotten](Remembered::forget), and asked again.
///
/// Asks wait for one another: the lock is held across the given prompt's ask, so an account is never asked twice at
/// once. An ask that waited for another is [`Answer::Asked`] too: a person may have been typing meanwhile.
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
    fn password(&self) -> Result<String, PromptError> {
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

    fn memo(&self) -> MutexGuard<'_, Memo> {
        self.memo.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The password of `request`'s account, or that a person was waited for.
    pub(in crate::backend::scm) fn ask(&self, request: &PasswordRequest<'_>) -> Result<Answer<String>, PromptError> {
        self.ask_holding(self.free_memo(), request)
    }

    /// The lock, or `None` while another ask holds it.
    fn free_memo(&self) -> Option<MutexGuard<'_, Memo>> {
        match self.memo.try_lock() {
            Ok(memo) => Some(memo),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// [`Self::ask`] with the lock if it was `free`; `None` waits for whoever holds it.
    fn ask_holding(
        &self,
        free: Option<MutexGuard<'_, Memo>>,
        request: &PasswordRequest<'_>,
    ) -> Result<Answer<String>, PromptError> {
        let waited = free.is_none();
        let mut memo = free.unwrap_or_else(|| self.memo());
        if memo.interrupted {
            return Err(PromptError::Interrupted);
        }
        if let Some(outcome) = memo.asked.get(request.sid) {
            let password = outcome.password()?;
            return Ok(if waited { Answer::Asked } else { Answer::Known(password) });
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
        let answer = outcome.password().map(|_| Answer::Asked);
        memo.asked.insert(request.sid.to_vec(), outcome);
        answer
    }
}

#[cfg(test)]
#[path = "remembered_tests.rs"]
pub(in crate::backend::scm) mod remembered_tests;
