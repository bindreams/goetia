//! The prompt the manager asks: the one it was given, asked once per account.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use super::{PasswordPrompt, PasswordRequest};
use crate::backend::scm::sid::Sid;
use crate::error::{Error, Result};

/// `P`, asked at most once per account, by the SID [`PasswordRequest::sid`] carries: a later ask for the account
/// (another daemon, another spelling, the install's write after its ask before the lock) takes the first one's
/// outcome without asking. An interrupt ([`Error::PromptInterrupted`]) is the command's: every later ask, for any
/// account, fails with it and nothing more is asked.
///
/// Asks wait for one another: the lock is held across `P`'s ask, so an account is never asked twice at once.
pub(in crate::backend::scm) struct Remembered<P> {
    inner: P,
    memo: Mutex<Memo>,
}

#[derive(Default)]
struct Memo {
    /// The outcome of each account's ask, by SID.
    asked: HashMap<Sid, std::result::Result<String, Arc<Error>>>,
    /// The interrupt that stopped the command, if one did.
    interrupted: Option<Arc<Error>>,
}

impl<P> Remembered<P> {
    pub(in crate::backend::scm) fn new(inner: P) -> Self {
        Self {
            inner,
            memo: Mutex::default(),
        }
    }
}

impl<P: PasswordPrompt> PasswordPrompt for Remembered<P> {
    fn ask(&self, request: &PasswordRequest<'_>) -> Result<String> {
        let mut memo = self.memo.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(interrupted) = &memo.interrupted {
            return Err(Error::kept(interrupted));
        }
        let outcome = match memo.asked.get(request.sid) {
            Some(outcome) => outcome.clone(),
            None => {
                let outcome = self.inner.ask(request).map_err(Arc::new);
                match &outcome {
                    Err(e) if e.interrupted() => memo.interrupted = Some(Arc::clone(e)),
                    _ => {
                        memo.asked.insert(request.sid.to_vec(), outcome.clone());
                    }
                }
                outcome
            }
        };
        outcome.map_err(|e| Error::kept(&e))
    }
}

#[cfg(test)]
#[path = "remembered_tests.rs"]
mod remembered_tests;
