//! A local account a test creates and removes.

use std::sync::{Arc, Mutex};

use goetia::backend::scm::manager::{PasswordPrompt, PasswordRequest};
use goetia::error::PromptError;
use goetia::spec::{AccountId, DaemonKind, User};

use super::{cleanup, cmd, install_lock};

/// A local account, deleted on drop.
pub struct LocalUserGuard {
    name: String,
}

impl LocalUserGuard {
    pub fn create(name: &str, password: &str) -> Self {
        // Built after the add, not before: `/add` is atomic, so on failure nothing
        // was created and a guard would delete an account this test did not make.
        cmd::run("net.exe", &["user", name, password, "/add"]).expect_ok();
        Self { name: name.to_string() }
    }

    /// A local account with a random name (Windows caps them at 20 characters) and [`Self::PASSWORD`].
    pub fn create_random() -> Self {
        Self::create(&format!("gt{:08x}", rand::random::<u32>()), Self::PASSWORD)
    }

    /// The password of the accounts tests make: at most 14 characters, since a longer one makes
    /// `net user ... /add` ask about pre-Windows-2000 compatibility and wait on stdin.
    pub const PASSWORD: &'static str = "Goetia!Test12";

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The account in each spelling a `user:` may have on Windows: the bare name, `.\name`, `HOST\name` and the SID.
    pub fn spellings(&self) -> [User; 4] {
        let host = std::env::var("COMPUTERNAME").expect("Windows sets COMPUTERNAME");
        [
            User::Name(self.name.clone()),
            User::Name(format!(r".\{}", self.name)),
            User::Name(format!(r"{host}\{}", self.name)),
            User::Id(AccountId::Sid(goetia::testing::shown_sid(&self.sid()))),
        ]
    }

    pub fn sid(&self) -> Vec<u8> {
        goetia::testing::sid_for_account_name(&self.name)
            .unwrap_or_else(|e| panic!("resolve the SID of `{}`: {}", self.name, e.report()))
    }

    /// Whether the account holds the logon right `right`, such as `SeBatchLogonRight`.
    pub fn holds(&self, right: &str) -> bool {
        goetia::testing::account_holds_right(&self.sid(), right)
    }

    /// Takes `right` away from the account.
    pub fn revoke(&self, right: &str) {
        goetia::testing::revoke_right(&self.sid(), right);
    }
}

impl Drop for LocalUserGuard {
    fn drop(&mut self) {
        // `net.exe` exits 2 for every error; the message names the Win32 one, and 2221 is
        // NERR_UserNotFound ("NET HELPMSG 2221"), the account already gone.
        cleanup::warn_left_behind(cmd::run_cleanup_unless(
            "net.exe",
            &[&["user", &self.name, "/delete"]],
            |run| run.stderr.contains("2221"),
        ));
    }
}

/// A prompt that answers [`LocalUserGuard::PASSWORD`] (after the answers [`Self::answering_first`] states) and records
/// each ask in a call list, such as a `FakeProvider`'s, so the list shows when it was asked among the install's
/// steps: as [`Self::ASK`], or as [`Self::ASK_UNDER_LOCK`] when the asking thread holds the install lock. The manager
/// asks it once per account.
pub struct RecordingPrompt {
    calls: Arc<Mutex<Vec<&'static str>>>,
    /// The SID of the account of each ask, in order.
    asked: Arc<Mutex<Vec<Vec<u8>>>>,
    /// The kind of the daemon of each ask, in order.
    kinds: Arc<Mutex<Vec<DaemonKind>>>,
    /// The answers given before [`LocalUserGuard::PASSWORD`], in order.
    first: Mutex<Vec<&'static str>>,
}

impl RecordingPrompt {
    pub const ASK: &'static str = "ask";
    pub const ASK_UNDER_LOCK: &'static str = "ask under the install lock";

    pub fn new(calls: &Arc<Mutex<Vec<&'static str>>>) -> Self {
        Self {
            calls: Arc::clone(calls),
            asked: Arc::default(),
            kinds: Arc::default(),
            first: Mutex::default(),
        }
    }

    /// This prompt, giving `answers` before [`LocalUserGuard::PASSWORD`].
    pub fn answering_first(self, answers: &[&'static str]) -> Self {
        Self {
            first: Mutex::new(answers.to_vec()),
            ..self
        }
    }

    /// The SIDs of the accounts of its asks, in order; it outlives the prompt the manager holds.
    pub fn asked(&self) -> Arc<Mutex<Vec<Vec<u8>>>> {
        Arc::clone(&self.asked)
    }

    /// The kinds of the daemons of its asks, as [`Self::asked`] gives the accounts.
    pub fn kinds(&self) -> Arc<Mutex<Vec<DaemonKind>>> {
        Arc::clone(&self.kinds)
    }
}

impl PasswordPrompt for RecordingPrompt {
    fn ask(&self, request: &PasswordRequest<'_>) -> Result<String, PromptError> {
        self.asked.lock().unwrap().push(request.sid.to_vec());
        self.kinds.lock().unwrap().push(request.kind);
        let call = match install_lock::held_by_this_thread() {
            true => Self::ASK_UNDER_LOCK,
            false => Self::ASK,
        };
        self.calls.lock().unwrap().push(call);
        let mut first = self.first.lock().unwrap();
        let answer = if first.is_empty() {
            LocalUserGuard::PASSWORD
        } else {
            first.remove(0)
        };
        Ok(answer.to_owned())
    }
}

/// A prompt no test expects to be asked.
pub struct NeverAsked;

impl PasswordPrompt for NeverAsked {
    fn ask(&self, request: &PasswordRequest<'_>) -> Result<String, PromptError> {
        panic!("the password of `{}` was asked for", request.account)
    }
}
