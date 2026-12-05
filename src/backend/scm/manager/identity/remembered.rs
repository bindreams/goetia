//! The prompt the manager asks: the one it was given, asked once per account.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use super::{Given, PasswordPrompt, PasswordRequest};
use crate::backend::scm::sid::Sid;
use crate::error::{Error, PasswordSource, Result, SharedError};
use crate::spec::Id;

/// A prompt asked at most once per account, by the SID [`PasswordRequest::sid`] carries: a later ask for the account
/// (another daemon, another spelling, the install's write after its ask before the lock) takes the first one's
/// outcome without asking, and a cancel or a failure to ask says it of the later request's own account and kind; any
/// other error of the prompt is reported as it is, under the later request's daemon when that is another. An
/// interrupt ([`Error::PromptInterrupted`]) is the command's: every later ask, for any account, fails with it and
/// nothing more is asked. It keeps which answer each daemon's landed write passed ([`Remembered::written`]), so that
/// an account that refuses it forgets the answer ([`Remembered::refused`], [`Remembered::rejected`]).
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
    /// What each daemon's latest landed write passed, by the daemon's id. A daemon no write landed for has none.
    written: HashMap<String, Passed>,
    /// The generation of the latest answer, which the next answer of any account bumps.
    generation: u64,
    /// Whether a person interrupted a prompt, which stops the command.
    interrupted: bool,
}

/// One answer of the prompt: the account it was given for, and which of the answers it is. An answer typed for the
/// account since has another generation, even when the person typed the same text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::backend::scm) struct Answer {
    pub(in crate::backend::scm) sid: Sid,
    generation: u64,
}

/// What a daemon's write passed.
enum Passed {
    /// `GOETIA_SERVICE_PASSWORD`.
    Variable,
    Prompt(Answer),
}

/// How an account's ask went, without the request it was made for.
#[derive(Clone)]
enum Outcome {
    /// The answer, and its generation ([`Answer`]).
    Answered { password: String, generation: u64 },
    /// [`Error::PromptCancelled`].
    Cancelled,
    /// [`Error::PromptFailed`], by its cause.
    Failed(SharedError),
    /// Any other error of the prompt, kept as it is, and the daemon whose ask it was made for.
    Other { kept: Arc<Error>, id: Id },
}

impl Outcome {
    /// The outcome `asked` gives for `request`, which was not an interrupt. An answer has generation `generation`.
    fn of(asked: Result<String>, request: &PasswordRequest<'_>, generation: u64) -> Outcome {
        match asked {
            Ok(password) => Outcome::Answered { password, generation },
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
    fn answer(&self, request: &PasswordRequest<'_>) -> Result<Given> {
        let (account, kind) = (request.account.to_owned(), request.kind);
        match self {
            Outcome::Answered { password, generation } => Ok(Given::Prompt {
                answer: Answer {
                    sid: request.sid.to_vec(),
                    generation: *generation,
                },
                password: password.clone(),
            }),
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

    /// The password of `request.account`, as [`PasswordPrompt::ask`] gives it, and the answer it is.
    pub(in crate::backend::scm) fn given(&self, request: &PasswordRequest<'_>) -> Result<Given> {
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
        if asked.is_ok() {
            memo.generation += 1;
        }
        let outcome = Outcome::of(asked, request, memo.generation);
        let answer = outcome.answer(request);
        memo.asked.insert(request.sid.to_vec(), outcome);
        answer
    }

    /// Records that a write of daemon `id` that passed `given` landed, in place of what its earlier write passed.
    pub(in crate::backend::scm) fn written(&self, id: &Id, given: &Given) {
        let passed = match given {
            Given::Variable(_) => Passed::Variable,
            Given::Prompt { answer, .. } => Passed::Prompt(answer.clone()),
        };
        self.memo().written.insert(id.to_string(), passed);
    }

    /// After daemon `id`'s account refused to log on with the password its latest landed write passed: what gave it.
    /// When that was the prompt's answer and it is still the account's, it is forgotten, so that the next ask for the
    /// account asks again; an answer given since stays.
    ///
    /// It is forgotten too when the account refused for a cause of its own (locked out, no right to log on as a
    /// service): the command cannot tell the causes apart, and asking again costs a person one prompt, where keeping a
    /// wrong answer would fail every later daemon of the account.
    pub(in crate::backend::scm) fn refused(&self, id: &Id) -> PasswordSource {
        let mut memo = self.memo();
        let answer = match memo.written.get(id.as_str()) {
            None => return PasswordSource::Earlier,
            Some(Passed::Variable) => return PasswordSource::Variable,
            Some(Passed::Prompt(answer)) => answer.clone(),
        };
        memo.forget(&answer);
        PasswordSource::Prompt
    }

    /// After a write that passed `given` was rejected for it: whether the prompt gave it. The prompt's answer is
    /// forgotten as [`Self::refused`] forgets it.
    pub(in crate::backend::scm) fn rejected(&self, given: &Given) -> bool {
        match given {
            Given::Variable(_) => false,
            Given::Prompt { answer, .. } => {
                self.memo().forget(answer);
                true
            }
        }
    }

    fn memo(&self) -> std::sync::MutexGuard<'_, Memo> {
        self.memo.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Memo {
    /// Forgets `answer` if it is still its account's, so that the next ask for the account asks again.
    fn forget(&mut self, answer: &Answer) {
        let current = matches!(
            self.asked.get(&answer.sid),
            Some(Outcome::Answered { generation, .. }) if *generation == answer.generation
        );
        if current {
            self.asked.remove(&answer.sid);
        }
    }
}

impl PasswordPrompt for Remembered {
    fn ask(&self, request: &PasswordRequest<'_>) -> Result<String> {
        self.given(request).map(Given::into_password)
    }
}

#[cfg(test)]
#[path = "remembered_tests.rs"]
pub(in crate::backend::scm) mod remembered_tests;
