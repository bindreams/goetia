//! The parent directories `logs` and `cwd` need, which a unit fails at start without, made by
//! [`CreatedDirs`] and judged for the one thing systemd does as root with them.

use std::path::Path;

use nix::unistd::Uid;

use crate::backend::account::{find_uid, resolve_account};
use crate::backend::created_dirs::{CreatedDirs, Owner, refuse_writable_log_dir};
use crate::error::{AccountFault, AccountKey, Error, Result};
use crate::spec::{AccountId, DaemonSpec, User};

/// Make the parent of `logs` and `cwd` where they are missing, refuse a log that root's `append:` open
/// could be led astray in, and hand `cwd` to a non-root account, all before this returns: the unit can
/// run as soon as the write that follows starts, and finds every directory as it is to be. systemd opens
/// the file before it drops privileges and follows a symlink, so a directory an account can write is a
/// way for it to make root append to any file. The log directory is therefore never handed over, a log
/// in or under `cwd` is refused (it is to be the account's), and so is an existing directory the
/// account can write, and an existing log that is a link or the account's.
///
/// Everything is judged first, on what [`CreatedDirs::plan`] read, and nothing is made until it all
/// passes, except one thing only what is made can show: a log's directory that is `cwd`, or in it, is
/// found when [`CreatedDirs::make`] reaches `cwd` (a file system that ignores case makes two names
/// one directory), and what was made is then taken back. Runs while still elevated.
///
/// A `user` that is a number systemd will never run is refused where the definition is rendered for an
/// install (see [`numeric_uid`]), not here. Here an account is looked up only when `cwd` is to be made
/// and handed to it: an install that hands nothing over does not need it to exist yet (`sysusers` or a
/// package may make it later), and an unknown name then fails before anything is made. A uid with no
/// passwd entry is handed the directory by number, with the group left as it was made.
pub(super) fn ensure_parent_dirs(spec: &DaemonSpec, created: &mut CreatedDirs) -> Result<()> {
    let common = spec.common();
    let logs_parent = common
        .logs
        .as_deref()
        .and_then(Path::parent)
        .filter(|parent| !parent.as_os_str().is_empty());
    let log = logs_parent.map(|parent| created.plan(parent)).transpose()?;
    let cwd = common.cwd.as_deref().map(|cwd| created.plan(cwd)).transpose()?;

    if let (Some(logs), Some(log)) = (&common.logs, &log) {
        refuse_writable_log_dir(logs, log, common.id.as_str(), created)?;
    }
    let owner = match &cwd {
        Some(cwd) if cwd.makes() => owner_of(&common.user)?,
        _ => None,
    };

    created.make(
        log.map(|log| (log, None))
            .into_iter()
            .chain(cwd.map(|cwd| (cwd, owner)))
            .collect(),
    )
}

/// Whom `cwd` is handed to for `user`. Root, by any spelling (uid 0 is root whatever names it), is
/// handed nothing: the directory is already root's. A uid that no passwd entry has is handed it by
/// number, with no group to read, so the group stays as made.
fn owner_of(user: &User) -> Result<Option<Owner>> {
    match numeric_uid(user)? {
        Some(0) => Ok(None),
        Some(uid) => match find_uid(uid)? {
            Some(account) => account.owner(),
            None => Owner::new(Uid::from_raw(uid), None).map(Some),
        },
        None if matches!(user, User::Root) => Ok(None),
        None => resolve_account(user)?.owner(),
    }
}

/// The uid `user` is, if it is a number: a uid, or a name that is the canonical decimal spelling of
/// one (digits only, no sign, no leading zero except `0`), which systemd reads as a uid and never looks
/// up as the name of an account made of digits. Any other spelling is a name, so `None`.
///
/// An error for 65535 and 4294967295, which `uid_is_valid` refuses: systemd does not load a unit that
/// names them (measured on systemd 255). Any other uid is accepted, whether or not a passwd entry has it
/// yet, as a name is: until the account exists every start of the unit fails with `217/USER`. The
/// refusal is the spec's, so `render_for_install` makes it, for `preview_install` and `install` alike.
pub(super) fn numeric_uid(user: &User) -> Result<Option<u32>> {
    let uid = match user {
        User::Id(AccountId::Uid(uid)) => *uid,
        User::Name(name) => match canonical_uid(name) {
            Some(uid) => uid,
            None => return Ok(None),
        },
        User::Root | User::Id(AccountId::Sid(_)) => return Ok(None),
    };
    if uid == 0xFFFF || uid == u32::MAX {
        return Err(Error::AccountLookup {
            what: AccountFault::UidNotForUnit { uid },
            source: None,
        });
    }
    Ok(Some(uid))
}

/// The account `user` names, if there is none: as systemd reads it, so a number is a uid. `None` also where the look
/// for it fails.
pub(super) fn missing_account(user: &User) -> Option<AccountKey> {
    match numeric_uid(user).ok()? {
        Some(uid) => find_uid(uid).ok()?.is_none().then_some(AccountKey::Uid(uid)),
        None => match resolve_account(user) {
            Err(Error::AccountLookup { what, .. }) => what.missing().cloned(),
            _ => None,
        },
    }
}

fn canonical_uid(name: &str) -> Option<u32> {
    let canonical = name.bytes().all(|b| b.is_ascii_digit()) && (name == "0" || !name.starts_with('0'));
    canonical.then(|| name.parse().ok()).flatten()
}

#[cfg(test)]
#[path = "dirs_tests.rs"]
mod dirs_tests;
