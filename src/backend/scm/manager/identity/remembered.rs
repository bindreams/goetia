//! The prompt the manager asks: the one it was given, asked once per account; and what each daemon's landed write
//! passed, which a refused logon reads.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use sha2::{Digest as _, Sha256};

use super::{Given, PasswordPrompt, PasswordRequest};
use crate::backend::scm::sid::Sid;
use crate::error::{Error, PasswordSource, Result, SharedError};
use crate::spec::Id;

/// A prompt asked at most once per account, by the SID [`PasswordRequest::sid`] carries: a later ask for the account
/// (another daemon, another spelling, the install's write after its ask before the lock) takes the first one's
/// outcome without asking, and a cancel or a failure to ask says it of the later request's own account and kind; any
/// other error of the prompt is reported as it is, under the later request's daemon when that is another. An
/// interrupt ([`Error::PromptInterrupted`]) is the command's: every later ask, for any account, fails with it and
/// nothing more is asked. An account that refuses an answer forgets it ([`Ledger::refused`], [`Remembered::rejected`]).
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
    /// The generation of the latest answer, which the next answer of any account bumps.
    generation: u64,
    /// Whether a person interrupted a prompt, which stops the command.
    interrupted: bool,
}

/// One answer of the prompt: the account it was given for, which of the answers it is, and a digest of its text. An
/// answer typed for the account since has another generation, even when the person typed the same text; the digest
/// tells that apart without keeping the text.
#[derive(Clone, PartialEq, Eq)]
pub(in crate::backend::scm) struct Answer {
    pub(in crate::backend::scm) sid: Sid,
    generation: u64,
    digest: [u8; 32],
}

impl std::fmt::Debug for Answer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Answer")
            .field("sid", &self.sid)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// The digest [`Answer`] keeps of `password`.
fn digest(password: &str) -> [u8; 32] {
    Sha256::digest(password).into()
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
                    digest: digest(password),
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

    /// Forgets `answer` if it is still its account's, or the account's answer since has its text, so that the next ask
    /// for the account asks again.
    pub(in crate::backend::scm) fn forget(&self, answer: &Answer) {
        self.memo().forget(answer);
    }

    /// After a write that passed `given` was rejected for it: whether the prompt gave it. The prompt's answer is
    /// forgotten ([`Self::forget`]).
    pub(in crate::backend::scm) fn rejected(&self, given: &Given) -> bool {
        match given {
            Given::Variable(_) => false,
            Given::Prompt { answer, .. } => {
                self.forget(answer);
                true
            }
        }
    }

    fn memo(&self) -> std::sync::MutexGuard<'_, Memo> {
        self.memo.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Memo {
    /// [`Remembered::forget`]: an answer typed since with the same text is the same wrong password.
    fn forget(&mut self, answer: &Answer) {
        let same = matches!(
            self.asked.get(&answer.sid),
            Some(Outcome::Answered { password, generation })
                if *generation == answer.generation || digest(password) == answer.digest
        );
        if same {
            self.asked.remove(&answer.sid);
        }
    }
}

/// What each daemon's latest landed write passed as its password, by the daemon's id, kept whether or not the manager
/// has a prompt. A daemon no write landed for, or whose latest landed write passed none, has none.
#[derive(Default)]
pub(in crate::backend::scm) struct Ledger {
    passed: Mutex<HashMap<String, Passed>>,
}

impl Ledger {
    /// Records that a write of daemon `id` that passed `given`, or no password, landed, in place of what its earlier
    /// write passed.
    pub(in crate::backend::scm) fn written(&self, id: &Id, given: Option<&Given>) {
        let mut passed = self.passed.lock().unwrap_or_else(PoisonError::into_inner);
        match given {
            None => passed.remove(id.as_str()),
            Some(Given::Variable(_)) => passed.insert(id.to_string(), Passed::Variable),
            Some(Given::Prompt { answer, .. }) => passed.insert(id.to_string(), Passed::Prompt(answer.clone())),
        };
    }

    /// After daemon `id`'s account refused to log on with the password its latest landed write passed: what gave it.
    /// When that was `prompt`'s answer, `prompt` forgets it ([`Remembered::forget`]), so that the next ask for the
    /// account asks again; an answer given since stays.
    ///
    /// It is forgotten too when the account refused for a cause of its own (locked out, no right to log on as a
    /// service): the command cannot tell the causes apart, and asking again costs a person one prompt, where keeping a
    /// wrong answer would fail every later daemon of the account.
    pub(in crate::backend::scm) fn refused(&self, id: &Id, prompt: Option<&Remembered>) -> PasswordSource {
        let answer = match self
            .passed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id.as_str())
        {
            None => return PasswordSource::Earlier,
            Some(Passed::Variable) => return PasswordSource::Variable,
            Some(Passed::Prompt(answer)) => answer.clone(),
        };
        if let Some(prompt) = prompt {
            prompt.forget(&answer);
        }
        PasswordSource::Prompt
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
