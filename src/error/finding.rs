//! What goetia found out for itself: why a start that the manager refused did not run ([`Finding`]), and why the lookup
//! of an account gave none ([`AccountFault`]).

use std::fmt;
use std::path::{Path, PathBuf};

use super::{BoxError, Error, Pieces};
use crate::manager::Exit;

/// What goetia found wrong with what a start needs, looking after the service manager reported that it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// The lookup of the account the daemon runs as found none.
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
    /// Says that the lookup found no such account: "on this machine" for a uid and for a name with no domain.
    fn not_found(&self) -> String {
        match self {
            AccountKey::Name(name) if name.strip_prefix(r".\").unwrap_or(name).contains(['\\', '@']) => {
                format!("`{name}` was not found")
            }
            AccountKey::Name(name) => format!("user `{name}` was not found on this machine"),
            AccountKey::Uid(uid) => format!("uid {uid} was not found on this machine"),
            AccountKey::Sid(sid) => format!("the SID `{sid}` was not found"),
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
#[derive(Debug, thiserror::Error)]
pub enum AccountFault {
    /// The lookup found no such account. The system can answer so for an account whose server it does not reach too.
    /// `refusal` is what the lookup failed with, where the system answers with an error: the message gives its code
    /// alone, so it is not the `source()`.
    NotFound {
        account: AccountKey,
        refusal: Option<std::io::Error>,
    },
    /// The lookup failed, for `source`, and says nothing of whether the account exists.
    LookupFailed { account: AccountKey, source: BoxError },
    /// `value`, which the spec's `field` holds if there is one, is no SID. `source` is the system's refusal of it.
    NotASid {
        field: Option<&'static str>,
        value: String,
        source: Option<BoxError>,
    },
    /// A `user.id` for Windows, on Unix.
    SidOnUnix { sid: String },
    /// A `user.id` for Unix, on Windows.
    UidOnWindows { uid: u32 },
    /// `value`, which the spec's `field` holds if there is one, exists and is `kind`, such as a group.
    NotAUser {
        field: Option<&'static str>,
        value: String,
        kind: &'static str,
    },
    /// systemd refuses a unit that runs as this uid.
    UidNotForUnit { uid: u32 },
    /// The uid or gid that means "unchanged" where an owner is set.
    IdOfNoAccount { id: u32 },
    /// A SID stands where one of the three service accounts of a task was expected.
    NotAServiceAccount { sid: String },
}

impl AccountFault {
    /// The account, if this says that the lookup found none.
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
                let Some(refusal) = refusal else { return message };
                let message = match refusal.raw_os_error() {
                    Some(code) => coded(message, RefusalCode::Os(code)),
                    None => message,
                };
                return message.hidden(refusal);
            }
            AccountFault::LookupFailed { account, .. } => format!("could not look up {account}"),
            AccountFault::NotASid { field, value, .. } => {
                let field = field.map(|field| format!("{field}: ")).unwrap_or_default();
                format!("`{field}{value}` is not a SID")
            }
            AccountFault::SidOnUnix { sid } => {
                format!("`user.id: {sid}` is a Windows SID, which names no Unix account")
            }
            AccountFault::UidOnWindows { uid } => {
                format!("`user.id: {uid}` is a numeric uid, which names no Windows account")
            }
            AccountFault::NotAUser { field, value, kind } => {
                let account = written(*field, "account", value);
                format!("{account} is not a user account (it is {kind})")
            }
            AccountFault::UidNotForUnit { uid } => {
                format!("systemd will not run a unit as uid {uid}: it is not a valid uid")
            }
            AccountFault::IdOfNoAccount { id } => {
                format!("id {id} names no account: `chown` reads it as \"unchanged\"")
            }
            AccountFault::NotAServiceAccount { sid } => {
                format!("`{sid}` is not SYSTEM, LocalService or NetworkService")
            }
        };
        Pieces::new().text(text)
    }
}

impl fmt::Display for AccountFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.pieces().fmt(f)
    }
}

/// `value` under the spec's `field` that holds it, or under `noun` where none does. It is plain; the report escapes it.
/// No account stands alone in backticks, since a daemon can have its name and would then pass for named
/// (`Error::names_daemon`).
pub(crate) fn written(field: Option<&str>, noun: &str, value: &str) -> String {
    match field {
        Some(field) => format!("`{field}: {value}`"),
        None => format!("{noun} {value}"),
    }
}

impl Error {
    /// The error of a lookup that found no `account` and gave no error of its own.
    pub(crate) fn no_account(account: AccountKey) -> Error {
        Error::AccountLookup {
            what: AccountFault::NotFound { account, refusal: None },
        }
    }
}

/// The code a refused start gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalCode {
    /// How the program ended, or what goetia-shim stopped with in its place.
    Exit(Exit),
    /// What the operating system's own call failed with.
    Os(i32),
}

/// An OS error is written as the standard library writes it after the system's text.
impl fmt::Display for RefusalCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RefusalCode::Exit(exit) => exit.fmt(f),
            RefusalCode::Os(code) => write!(f, "os error {code}"),
        }
    }
}

/// `message`, then the `code` of a refusal, in parentheses.
pub(super) fn coded(message: Pieces<'_>, code: RefusalCode) -> Pieces<'_> {
    message.text(format!(". ({code})"))
}

#[cfg(test)]
#[path = "finding_tests.rs"]
mod finding_tests;
