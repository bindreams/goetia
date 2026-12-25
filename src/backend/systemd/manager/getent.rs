//! `getent`, which looks an account up where systemd does: in every source the host's name service has, a directory
//! server included. The C library that goetia is linked with may read `/etc/passwd` alone.

use crate::backend::bounded::{Finished, Reservation, Role};
use crate::backend::client::{Client, Real, Wait};
use crate::error::AccountKey;
use crate::manager::budget::Deadline;
use crate::spec::User;

use super::dirs::numeric_uid;
use super::systemctl::environment;

/// What `getent` exits with when it found nothing under a key. It exits so for a server that it does not reach too.
const NOT_FOUND: i32 = 2;

/// `getent`, reached through a [`Client`].
pub(super) struct Getent {
    client: Box<dyn Client>,
}

impl Getent {
    pub(super) fn new(client: Box<dyn Client>) -> Getent {
        Getent { client }
    }

    /// The real `getent`. The environment is `systemctl`'s, whose removals include what tells `nss-systemd` to leave
    /// accounts out.
    pub(super) fn native() -> Getent {
        Getent::new(Box::new(Real::new(vec!["getent".to_string()], environment)))
    }

    /// The account `user` names, as systemd reads it, if `getent` found none by `deadline`. `None` also where it did not
    /// say: it is not on `PATH`, it failed in another way, or it did not end in time.
    pub(super) fn missing(&self, user: &User, deadline: Deadline) -> Option<AccountKey> {
        let account = key(user)?;
        let key = match &account {
            AccountKey::Name(name) => name.clone(),
            AccountKey::Uid(uid) => uid.to_string(),
            AccountKey::Sid(_) => return None,
        };
        let wait = Wait::Bounded {
            role: Role::UncountedQuery,
            deadline,
        };
        match self
            .client
            .run(&["passwd", "--", &key], wait, &mut Reservation::default())
        {
            Ok(Finished::Exited { status, .. }) => (status.code() == Some(NOT_FOUND)).then_some(account),
            Ok(Finished::Expired | Finished::Left(_)) | Err(_) => None,
        }
    }
}

/// What `getent` looks up as systemd does. Not root, whom systemd does not look up, and not a name that is a number to
/// `getent` alone.
fn key(user: &User) -> Option<AccountKey> {
    match (numeric_uid(user).ok()?, user) {
        (Some(uid), _) => Some(AccountKey::Uid(uid)),
        (None, User::Name(name)) if !is_number_to_getent(name) => Some(AccountKey::Name(name.clone())),
        (None, _) => None,
    }
}

/// Whether `getent` takes `name` for a uid: it does where C's `strtoul` reads all of it, blanks and a sign before the
/// digits included.
fn is_number_to_getent(name: &str) -> bool {
    let name = name.trim_start();
    let digits = name.strip_prefix(['+', '-']).unwrap_or(name);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
#[path = "getent_tests.rs"]
mod getent_tests;
