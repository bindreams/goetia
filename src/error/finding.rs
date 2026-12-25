//! What goetia found out for itself: why a start that the manager refused did not run ([`Finding`]), and why the lookup
//! of an account gave none ([`AccountFault`]).

use std::fmt;
use std::path::{Path, PathBuf};

use super::{Error, Pieces};

/// Why a program did not start, seen after the service manager had refused it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// The account the daemon runs as does not exist.
    AccountNotFound { account: AccountKey },
    /// There is nothing at the daemon's `cwd`.
    DirectoryMissing { path: PathBuf },
    /// The daemon's `cwd` is not a directory.
    NotADirectory { path: PathBuf },
    /// There is nothing at the program's path.
    ProgramMissing { path: PathBuf },
    /// The program's path is a directory, a FIFO or another thing that is no file.
    NotAFile { path: PathBuf },
    /// Nobody may execute the program.
    NotExecutable { path: PathBuf },
    /// `program` is a script, and there is nothing at the path its `#!` line gives, `interpreter`.
    InterpreterMissing { program: PathBuf, interpreter: PathBuf },
    /// `program` is a script, and nobody may execute the `interpreter` its `#!` line gives.
    InterpreterNotExecutable { program: PathBuf, interpreter: PathBuf },
    /// The file is not a program for this Windows.
    NotAProgram { path: PathBuf },
}

impl Finding {
    pub(super) fn pieces(&self) -> Pieces<'_> {
        let path = |path: &Path, is: &'static str| Pieces::new().quoted(path.display().to_string()).text(is);
        let interpreter = |program: &Path, interpreter: &Path, which: &'static str| {
            path(program, " names the interpreter ")
                .quoted(interpreter.display().to_string())
                .text(which)
        };
        match self {
            Finding::AccountNotFound { account } => Pieces::new().text(account.not_found()),
            Finding::DirectoryMissing { path: cwd } => {
                Pieces::new().text("its `cwd` ").then(path(cwd, " does not exist"))
            }
            Finding::NotADirectory { path: cwd } => {
                Pieces::new().text("its `cwd` ").then(path(cwd, " is not a directory"))
            }
            Finding::ProgramMissing { path: program } => path(program, " does not exist"),
            Finding::NotAFile { path: program } => path(program, " is not a file"),
            Finding::NotExecutable { path: program } => path(program, " is not executable"),
            Finding::InterpreterMissing {
                program,
                interpreter: named,
            } => interpreter(program, named, ", which does not exist"),
            Finding::InterpreterNotExecutable {
                program,
                interpreter: named,
            } => interpreter(program, named, ", which is not executable"),
            Finding::NotAProgram { path: program } => path(program, " is not a program this Windows can run"),
        }
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.pieces().fmt(f)
    }
}

/// What an account was looked up by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountKey {
    Name(String),
    Uid(u32),
    /// A SID, as a string.
    Sid(String),
}

impl AccountKey {
    /// Says that there is no such account. "On this machine" is said only of a name with no domain in it.
    fn not_found(&self) -> String {
        match self {
            AccountKey::Name(name) if name.strip_prefix(r".\").unwrap_or(name).contains(['\\', '@']) => {
                format!("`{name}` was not found")
            }
            AccountKey::Name(name) => format!("user `{name}` was not found on this machine"),
            AccountKey::Uid(uid) => format!("no account has uid {uid} on this machine"),
            AccountKey::Sid(sid) => format!("no account has the SID `{sid}`"),
        }
    }
}

impl fmt::Display for AccountKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AccountKey::Name(name) => write!(f, "user `{name}`"),
            AccountKey::Uid(uid) => write!(f, "uid {uid}"),
            AccountKey::Sid(sid) => write!(f, "the SID `{sid}`"),
        }
    }
}

/// Why a [`User`](crate::spec::User) is no account a daemon can run as: see
/// [`Error::AccountLookup`].
#[derive(Debug)]
pub enum AccountFault {
    /// There is no such account. `refusal` is what the lookup failed with, where the system answers with an error: the
    /// message gives its code alone.
    NotFound {
        account: AccountKey,
        refusal: Option<std::io::Error>,
    },
    /// The lookup failed, for the error's `source`, and says nothing of whether the account exists.
    LookupFailed { account: AccountKey },
    /// `value`, a field with its value or a value alone, is no SID.
    NotASid { value: String },
    /// A `user.id` for Windows, on Unix.
    SidOnUnix { sid: String },
    /// A `user.id` for Unix, on Windows.
    UidOnWindows { uid: u32 },
    /// `subject` exists and is `kind`, such as a group.
    NotAUser { subject: String, kind: &'static str },
    /// systemd refuses a unit that runs as this uid.
    UidNotForUnit { uid: u32 },
    /// The uid or gid that means "unchanged" where an owner is set.
    IdOfNoAccount { id: u32 },
    /// A SID stands where one of the three service accounts of a task was expected.
    NotAServiceAccount { sid: String },
}

impl AccountFault {
    /// The account, if this says that it does not exist.
    pub fn missing(&self) -> Option<&AccountKey> {
        match self {
            AccountFault::NotFound { account, .. } => Some(account),
            _ => None,
        }
    }

    pub(super) fn pieces(&self) -> Pieces<'_> {
        let text = match self {
            AccountFault::NotFound { account, refusal } => {
                let message = Pieces::new().text(account.not_found());
                return match refusal {
                    Some(refusal) => coded(message, os_code(refusal)).hidden(refusal),
                    None => message,
                };
            }
            AccountFault::LookupFailed { account } => format!("could not look up {account}"),
            AccountFault::NotASid { value } => format!("`{value}` is not a SID"),
            AccountFault::SidOnUnix { sid } => {
                format!("`user.id: {sid}` is a Windows SID, which names no Unix account")
            }
            AccountFault::UidOnWindows { uid } => {
                format!("`user.id: {uid}` is a numeric uid, which names no Windows account")
            }
            AccountFault::NotAUser { subject, kind } => format!("{subject} is not a user account (it is {kind})"),
            AccountFault::UidNotForUnit { uid } => {
                format!("systemd will not run a unit as uid {uid}: it is not a valid uid")
            }
            AccountFault::IdOfNoAccount { id } => format!("id {id} names no account"),
            AccountFault::NotAServiceAccount { sid } => {
                format!("`{sid}` is not SYSTEM, LocalService or NetworkService")
            }
        };
        Pieces::new().text(text)
    }
}

impl Error {
    /// The error of a lookup that found no `account` and gave no error of its own.
    pub(crate) fn no_account(account: AccountKey) -> Error {
        Error::AccountLookup {
            what: AccountFault::NotFound { account, refusal: None },
            source: None,
        }
    }
}

/// `message`, then the `code` a refusal gave, in parentheses.
pub(super) fn coded(message: Pieces<'_>, code: Option<String>) -> Pieces<'_> {
    match code {
        Some(code) => message.text(format!(". ({code})")),
        None => message,
    }
}

/// The code of an OS failure, as the standard library writes it after the system's text.
pub(super) fn os_code(e: &super::report::Dyn) -> Option<String> {
    super::report::os_error_in(e).map(|code| format!("os error {code}"))
}

#[cfg(test)]
#[path = "finding_tests.rs"]
mod finding_tests;
