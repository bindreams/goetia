//! The write half of the task side: installing a task, changing a daemon between a service and a task,
//! and `enable` and `disable`.
//!
//! Everything a write needs is acquired before the first request to Task Scheduler: the account and the
//! password of a real user ([`Scm::logon`]), its logon right, the event source, and the record directory with
//! its permissions. A failure of any is a failure with nothing sent.
//!
//! An account change checks what it can before it deletes the old task ([`Scm::task_register_again`]). What can
//! still fail after the delete (a permissions write, a link made at `runs\<id>` by the old account during the
//! change, the create) leaves nothing at the id, and the error says so.
//!
//! A task is armed when it has triggers; an install makes it disarmed and keeps what is installed. `disable`
//! registers the stored XML with no `Triggers`, and `enable` the stored XML as it is when it has triggers,
//! and with the ones the blob's schedule compiles to when it has none; everything outside `<Triggers>` is
//! the stored XML's, so a hand edit of it survives, and a hand-added trigger goes at `disable`.
//! Re-registering a task that logs on with a
//! password takes the password: `enable` and `disable` of a real user's task read it as an install
//! does ([`Scm::password`]).

use std::path::Path;

use super::api::{Registered, Registration};
use super::live::Liveness;
use super::read::{StoredRegistration, sid_of_account};
use super::verbs::{Processes, System, gone};
use super::{TaskPath, TaskSnapshot};
use crate::backend::scm::default_log::{self, Naming, Step};
use crate::backend::scm::folder::{FolderOutcome, program_data};
use crate::backend::scm::generate::{self, ScmRegistration, WindowsDefinition};
use crate::backend::scm::instance::{Principal, TaskAccount};
use crate::backend::scm::manager::identity::{self, Answer, DaemonAccount, Right, Written};
use crate::backend::scm::manager::{
    Logon, Scm, ScmSnapshot, accounts_kept_before_change, apply_gated, make_default_log, prepare,
    registered_account_sid, written_user,
};
use crate::backend::scm::runs::{Runs, UNFINISHED_CHANGE, finish_change};
use crate::backend::scm::shim::acl::{CheckPermissions, FolderCheck, Judged};
use crate::backend::scm::shim::lock::InstallLock;
use crate::backend::scm::sid::{Sid, distinct, sid_from_parts, try_sid_display};
use crate::backend::scm::task_xml::{TaskXml, Token};
use crate::backend::{EnableOutcome, Identity, InstalledService, WriteOutcome};
use crate::error::{AccountFault, Error, Hint, Result, advised, force_install};
use crate::manager::{RunInFlight, State};
use crate::spec::{DaemonKind, DaemonSpec, Id};

/// The SID of one of the three well-known accounts a task can run as without a password
/// (`TaskAccount::Service`).
pub(super) fn well_known_sid(sid: &str) -> Result<Sid> {
    let subauthority = sid
        .strip_prefix("S-1-5-")
        .and_then(|rest| rest.parse::<u32>().ok())
        .filter(|subauthority| matches!(subauthority, 18..=20));
    match subauthority {
        Some(subauthority) => Ok(sid_from_parts(5, &[subauthority])),
        None => Err(Error::AccountLookup {
            what: AccountFault::NotAServiceAccount { sid: sid.to_owned() },
        }),
    }
}

/// The account a task runs as, found by lookup alone: what it logs on as and what the check of its own
/// `logs:` trusts.
pub(in crate::backend::scm) fn task_account(
    account: &TaskAccount,
    written: Option<Written<'_>>,
) -> Result<DaemonAccount> {
    match account {
        TaskAccount::Service(sid) => well_known_sid(sid).map(DaemonAccount::Service),
        TaskAccount::User(name) => identity::require_user_account(name, written).map(DaemonAccount::User),
    }
}

/// The password task `id`, registered as `stored`, is registered again with, for the test helper: a real user's, from
/// the variable alone.
#[cfg(any(test, feature = "testing"))]
pub(crate) fn registration_password(stored: &StoredAccount) -> Result<Option<String>> {
    let Some(user) = stored.user() else {
        return Ok(None);
    };
    match identity::variable_password()? {
        Some(password) => Ok(Some(password)),
        None => Err(Error::PasswordRequired {
            account: user.to_owned(),
            kind: DaemonKind::Task,
            absence: crate::error::PromptAbsence::NoPrompt,
        }),
    }
}

/// The record directory of task `id` under `program_data`, with the folders above it seen to
/// ([`Runs::ensure_roots`], which `folders` judges).
fn runs_in(program_data: &Path, id: &Id, folders: &FolderCheck) -> Result<Runs> {
    let runs = Runs::of(program_data, id);
    runs.ensure_roots(folders)?;
    Ok(runs)
}

/// [`runs_in`] under the machine's `%ProgramData%`, with the folders always judged: whatever the manager's
/// check of the shim's folder is, a standard user can make them first, and no caller has said another way
/// keeps them safe.
fn runs_for_write(id: &Id) -> Result<Runs> {
    runs_in(&program_data()?, id, &FolderCheck::new(CheckPermissions::Enable))
}

/// The account a stored task is registered as, and which of its two sources said so.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StoredAccount {
    /// The blob's, as its spec spells it: the registration may be for another account, so a verb that registers the
    /// task again compares ([`TaskSnapshot::other_account`]).
    Blob(TaskAccount),
    /// The principal's, since the stored XML does not read as a definition (the blob will not decode, a hand edit
    /// left no action): the task is registered again under it as it stands, so there is nothing to compare.
    Principal(Principal),
}

impl StoredAccount {
    /// What the task, stored as `registered`, is registered again as. A user is named as the stored principal names
    /// them, so that the XML and the call agree. An error when the blob names a user and the XML no principal.
    pub(crate) fn principal(&self, registered: &Registered) -> Result<Principal> {
        match self {
            StoredAccount::Blob(TaskAccount::Service(sid)) => Ok(Principal::Service(sid.clone())),
            // A user even if a hand edit changed the principal's logon type, so its password is still asked for.
            StoredAccount::Blob(TaskAccount::User(_)) => {
                Ok(Principal::User(stored_principal(registered)?.user_id().to_owned()))
            }
            StoredAccount::Principal(principal) => Ok(principal.clone()),
        }
    }

    /// The user whose password registers the task again: as the blob spells them, or as the principal names them where
    /// the blob cannot say. `None` for an account that has no password.
    pub(crate) fn user(&self) -> Option<&str> {
        match self {
            StoredAccount::Blob(TaskAccount::User(name)) | StoredAccount::Principal(Principal::User(name)) => {
                Some(name)
            }
            StoredAccount::Blob(TaskAccount::Service(_)) | StoredAccount::Principal(Principal::Service(_)) => None,
        }
    }
}

/// The account a stored task is registered as: the blob's when the XML reads as a definition, and otherwise its
/// principal's, so that a task whose blob will not decode can still be enabled and disabled. An error when
/// the XML cannot be read at all, or names no principal.
pub(crate) fn stored_account(registered: &Registered) -> Result<StoredAccount> {
    match TaskXml::parse(&registered.xml, &registered.data) {
        Ok(definition) => Ok(StoredAccount::Blob(definition.account())),
        Err(_) => stored_principal(registered).map(StoredAccount::Principal),
    }
}

/// The account the stored XML's principal names, as Task Scheduler stores it. An error when it names none.
fn stored_principal(registered: &Registered) -> Result<Principal> {
    TaskXml::principal(&registered.xml)?.ok_or_else(|| Error::blob("the task's XML names no principal"))
}

/// Refuses a retype of a daemon that runs: `old` is what is installed, `state` its state.
pub(super) fn refuse_running(id: &Id, old: DaemonKind, state: State) -> Result<()> {
    match state {
        State::Running => Err(Error::RetypeRunning {
            id: id.to_string(),
            old,
        }),
        State::Idle | State::Stopped | State::Failed | State::Unknown => Ok(()),
    }
}

// Install =============================================================================================================

impl Scm {
    /// `spec` as an install writes it: the host the provider would place is previewed, and a path
    /// Task Scheduler cannot hold is refused.
    pub(in crate::backend::scm) fn task_render_for_install(&self, spec: &DaemonSpec) -> Result<WindowsDefinition> {
        generate::install_registration(spec, &Identity { user: String::new() }, &|| self.provider()?.preview())
    }

    /// Writes the task `definition` is, to log on as `logon`: a create when nothing is installed, otherwise an update of
    /// `snapshot`'s task, armed when it has triggers, whatever its own flag (a create is disarmed); every
    /// registration writes the flag true. Only a forced install or one that finds the blob stale reaches an
    /// update over a task whose own flag is off: the flag is one of the compared settings, so a plain install
    /// of it is a conflict. A task installed over one of another account is registered again instead
    /// ([`Self::task_write_with`]). Write [`Self::task_write_with`] over the machine's own record directory and
    /// processes.
    ///
    /// **A limit, stated:** a task whose `runs\<id>` directory is gone or unusable starts no program: its
    /// shim cannot pin the records, logs their path and ends as a shim failure. Any install makes the
    /// directory again.
    pub(in crate::backend::scm) fn task_write(
        &self,
        definition: &TaskXml,
        snapshot: Option<&TaskSnapshot>,
        logon: &Logon,
    ) -> Result<WriteOutcome> {
        let runs = runs_for_write(definition.id())?;
        self.task_write_with(definition, snapshot, &runs, &mut System, logon, |account| {
            prepare(account, Right::Batch)
        })
    }

    /// [`Self::task_write`] with the record directory `runs`, `processes` (which judge the old task's
    /// run) and `prepare`, which sees to what the machine must hold for the account ([`prepare`]). `prepare` comes
    /// before the first request to Task Scheduler. [`WriteOutcome::Raced`] as [`Self::register_over`] answers it.
    ///
    /// An account is the same when the stored principal's SID is the new account's, and then the task is
    /// updated in place under the registration's own token (see [`Self::task_register`]). When the account
    /// differs, or the stored XML names no principal or one that names no account (which is a change), an
    /// update in place would keep the security descriptor the task was registered with, which names the old
    /// account only and so leaves the task unreadable by the new account's shim. So the task is registered
    /// again ([`Self::task_register_again`]): disabled, refused while the old one runs or anything holds its
    /// records (its shim still writes its record), then the registration alone is deleted (its records stay,
    /// narrowed to the new account) and created, under a fresh token, armed as the old one's triggers say.
    ///
    /// A create (no `snapshot`) is refused first if something holds the run records ([`refuse_held_records`]).
    ///
    /// A stored registration whose XML cannot be read at all, or whose account lookup failed for a reason other
    /// than "no such account", fails the write before anything is sent to Task Scheduler: that is not a change of
    /// account.
    pub(super) fn task_write_with<P: Processes>(
        &self,
        definition: &TaskXml,
        snapshot: Option<&TaskSnapshot>,
        runs: &Runs,
        processes: &mut P,
        logon: &Logon,
        prepare: impl FnOnce(&DaemonAccount) -> Result<()>,
    ) -> Result<WriteOutcome> {
        let id = definition.id();
        if snapshot.is_none() {
            refuse_held_records(id, runs)?;
        }
        // Read before `prepare` touches the machine.
        let stored = snapshot
            .map(|old| old.stored().map(|stored| (old, stored)))
            .transpose()?;
        prepare(&logon.account)?;
        let registering = match stored {
            Some((old, stored)) if stored.principal.as_ref() != Some(logon.account.sid()) => {
                return self.task_register_again(old, &stored, definition, runs, processes, logon);
            }
            Some((old, stored)) => Registering::Update {
                seen: old.registered(),
                armed: stored.has_triggers,
                token: stored.token,
            },
            None => Registering::Create { armed: false },
        };
        task_records(id, runs, logon.account.sid(), &[])?;
        self.task_register(id, definition, logon, registering)
    }

    /// The account change of [`Self::task_write_with`]. First the records and the default log are checked for
    /// what their creation would refuse ([`check_records`]), which depends on neither step below. A refusal
    /// sends nothing to Task Scheduler and places no marker; [`prepare`] has already granted the logon right
    /// and registered the event source. Then the task is disabled (its own flag, as an uninstall does it, which
    /// needs no password), whatever its flag was read as: a scheduled fire between the check of its runs and
    /// the delete would start a run as the old account that nothing waits for. Then, in order: the removal's
    /// marker is placed (no shim of the task pins the records from now on); the change is refused while a run
    /// is alive ([`Error::AccountChangeRunning`]) or the records are held ([`Error::AccountChangeHeld`]), the
    /// pin check sweeping the stale pins it finds; the registration is deleted; the records and the default
    /// log name the new account alone; and the task is created, armed as `stored` says: the old registration has
    /// a trigger that is switched on ([`StoredRegistration::has_triggers`]), whatever its own flag was.
    ///
    /// A refusal before the delete leaves the old task: the task's own flag is put back true, the marker (if it
    /// was placed) is taken away, and a flag or a marker that cannot be put back is reported with the failure.
    /// **After the delete** these can fail:
    /// - a permissions write;
    /// - a link made at `runs\<id>` by the old account during the change;
    /// - the create, which is also where Task Scheduler checks a real user's password.
    ///
    /// That leaves nothing at the id, which no flag is put back on: the error says the old task is removed and
    /// to install again (and, for one that was armed and whose new definition has a schedule, to enable it
    /// after, as an install makes it disarmed). The install that runs again clears the marker with its
    /// narrowing.
    ///
    /// **A scheduled run that falls in the window of the disable does not run.**
    fn task_register_again<P: Processes>(
        &self,
        old: &TaskSnapshot,
        stored: &StoredRegistration,
        definition: &TaskXml,
        runs: &Runs,
        processes: &mut P,
        logon: &Logon,
    ) -> Result<WriteOutcome> {
        let id = old.id();
        let path = TaskPath::of(id);
        check_records(id, runs)?;
        let disabled = match self.tasks.set_enabled(&path, false) {
            Ok(()) => true,
            Err(e) if gone(&e) => false,
            Err(e) => return Err(e),
        };
        if let Err(failed) = self.delete_for_account_change(old, runs, processes) {
            return Err(if disabled {
                self.enable_again(id, failed)
            } else {
                failed
            });
        }
        // No run of the old account can be left (it held a pin or was listed).
        let created = task_records(id, runs, logon.account.sid(), &[]).and_then(|()| {
            let registering = Registering::Create {
                armed: stored.has_triggers,
            };
            self.task_register(id, definition, logon, registering)
        });
        created.map_err(|e| Error::Step {
            what: format!(
                "`{id}` is not installed: its old task was removed, and installing it as another account failed"
            ),
            hints: vec![recreate(id, stored.has_triggers && definition.has_schedule())],
            source: Box::new(e),
        })
    }

    /// Puts the task's own flag back true after `failed`, which left the task: `failed` is the error, with
    /// the put-back's failure beside it. A task that is gone has no flag.
    fn enable_again(&self, id: &Id, failed: Error) -> Error {
        match self.tasks.set_enabled(&TaskPath::of(id), true) {
            Ok(()) => failed,
            Err(e) if gone(&e) => failed,
            Err(e) => Error::both_all([
                failed,
                Error::Step {
                    what: format!("could not enable `{id}` again"),
                    hints: Vec::new(),
                    source: Box::new(e),
                },
            ])
            .expect("two errors"),
        }
    }

    /// Places the marker, refuses a run or held records ([`Self::refuse_account_change_while_running`]), and
    /// deletes the registration. A failure takes the marker away; one that cannot be taken away is reported with
    /// it.
    fn delete_for_account_change<P: Processes>(
        &self,
        old: &TaskSnapshot,
        runs: &Runs,
        processes: &mut P,
    ) -> Result<()> {
        runs.close()?;
        self.refuse_account_change_while_running(old, runs, |pid| processes.alive(pid))
            .and_then(|()| match self.tasks.delete(&TaskPath::of(old.id())) {
                // The task is gone; a folder that stays is still there for the create.
                Ok(_) | Err(Error::TaskFolderKept { .. }) => Ok(()),
                Err(e) => Err(e),
            })
            .map_err(|failed| match runs.reopen() {
                Ok(()) => failed,
                Err(e) => {
                    Error::both_all([failed, Error::os("take the removal's marker away", e)]).expect("two errors")
                }
            })
    }

    /// Refuses installing `old`, a task, as another account while it runs ([`Error::AccountChangeRunning`]) or
    /// its records are held by something that is no run of it ([`Error::AccountChangeHeld`]). One pass over the
    /// pins, and the listing, whose `alive` judges the processes it names; neither waits. A run holds its pin
    /// for its whole life, so a pin that is held is no reason to skip the listing: it is what tells a run from
    /// a shim that is starting, a `run` or `stop`, or another program. A pin that cannot be judged is the error.
    fn refuse_account_change_while_running(
        &self,
        old: &TaskSnapshot,
        runs: &Runs,
        alive: impl FnMut(u32) -> std::io::Result<Liveness>,
    ) -> Result<()> {
        let pin = runs.held_pin()?;
        let id = || old.id().to_string();
        match (self.task_state_with(old, alive)?, pin) {
            (State::Running, _) => Err(Error::AccountChangeRunning { id: id() }),
            (_, Some(pin)) => Err(Error::AccountChangeHeld { id: id(), pin }),
            (State::Idle | State::Stopped | State::Failed | State::Unknown, None) => Ok(()),
        }
    }

    /// The registration itself, once what it needs is acquired. The one place a token is chosen.
    fn task_register(
        &self,
        id: &Id,
        definition: &TaskXml,
        logon: &Logon,
        registering: Registering<'_>,
    ) -> Result<WriteOutcome> {
        let (armed, token, seen) = match registering {
            Registering::Create { armed } => (armed, Token::fresh(), None),
            Registering::Update { seen, armed, token } => (armed, token.unwrap_or_else(Token::fresh), Some(seen)),
        };
        let principal = principal_of(&logon.account)?;
        let registered = self
            .register_over(
                &TaskPath::of(id),
                &definition.to_xml(&principal, armed, &token),
                &principal,
                logon.password.as_deref(),
                seen,
            )
            .map_err(|e| self.forgetting_rejected(e, || Ok(logon.account.sid().clone())))?;
        Ok(match registered {
            Registration::Created => WriteOutcome::Done,
            Registration::Raced => WriteOutcome::Raced,
        })
    }

    /// [`TaskApi::register`](super::api::TaskApi::register) over `seen`, the task as it was read: an update of it, or
    /// with `None` a create. [`Registration::Raced`] is returned only if the task then reads otherwise than `seen`, for
    /// the caller to go by. A task that still reads as `seen` is [`Error::TaskContradiction`]: nothing suggests another
    /// try would end differently.
    fn register_over(
        &self,
        path: &TaskPath,
        xml: &str,
        who: &Principal,
        password: Option<&str>,
        seen: Option<&Registered>,
    ) -> Result<Registration> {
        let update = seen.is_some();
        let registered = self.tasks.register(path, xml, who, password, update)?;
        if registered == Registration::Raced && self.tasks.get(path)?.as_ref() == seen {
            return Err(Error::TaskContradiction {
                task: path.as_str().to_owned(),
                update,
            });
        }
        Ok(registered)
    }
}

/// `account` as an install registers it: by its SID, since Task Scheduler does not take every spelling of a name
/// (`.\name`).
fn principal_of(account: &DaemonAccount) -> Result<Principal> {
    // An account that was looked up has a whole SID, so only Windows can refuse to show it.
    let sid = try_sid_display(account.sid())
        .ok_or_else(|| Error::os("show the SID of the task's account", std::io::Error::last_os_error()))?;
    Ok(match account {
        DaemonAccount::User(_) => Principal::User(sid),
        DaemonAccount::Service(_) => Principal::Service(sid),
    })
}

/// What [`Scm::task_register`] registers.
enum Registering<'a> {
    /// A new registration of the task, armed or not, under a fresh token.
    Create { armed: bool },
    /// The stored task, `seen`, written again in place: armed when it has triggers (`armed`), under its own `token`;
    /// or, where it has none (a hand edit), a fresh one.
    Update {
        seen: &'a Registered,
        armed: bool,
        token: Option<Token>,
    },
}

/// The record directory of `id` with permissions that name `accounts`. Nothing is read back.
fn run_records(id: &Id, runs: &Runs, accounts: &[Sid]) -> Result<()> {
    runs.ensure(accounts).map_err(|e| Error::Step {
        what: format!(
            "could not make the run records of `{id}` writable by {}",
            whose(accounts)
        ),
        hints: Vec::new(),
        source: Box::new(e),
    })
}

/// What `enable` and `disable` say of a task whose registration is for `registered`, which is not the account
/// the blob's user names now.
fn registered_for_another_account(id: &Id, registered: &str) -> std::io::Error {
    advised(
        std::io::ErrorKind::Other,
        format!("`{id}` is registered for `{registered}`, which is not the account its user names now"),
        format!(
            "Run {} to register the task for the account its `user:` names. If that account does not exist, change \
             `user:` first",
            force_install(id.as_str())
        ),
    )
}

/// What to do about an account change that failed after deleting the old task.
/// `enable_after`: the old task was armed and the new definition has a schedule, so say to `enable` it (an install
/// creates it disarmed).
fn recreate(id: &Id, enable_after: bool) -> Hint<'static> {
    if enable_after {
        Hint::new(format!(
            "Install again, then run `goetia daemon enable {id}`: the old task was armed"
        ))
    } else {
        Hint::new("Install again")
    }
}

/// "its account" or "its accounts", counting duplicates once.
fn whose(accounts: &[Sid]) -> &'static str {
    if distinct(accounts).len() == 1 {
        "its account"
    } else {
        "its accounts"
    }
}

/// [`refuse_held_records`] over the records of `id` under the machine's `%ProgramData%`, for an install of a service
/// at an id that no daemon has: a task of that id may have left records a run still holds.
///
/// A native service's install makes and judges no Goetia folders, so the folders are judged first, as a task's
/// create judges them but making nothing ([`Runs::judge_roots`]). Records under a `Goetia` or `runs` folder that is
/// not goetia's (a link, no directory, or not owned by a trusted account) are no left run's of goetia's and are
/// neither read nor deleted, and the install goes on: what a standard user puts at those paths does not block an
/// administrator's install. So do goetia's own folders judged unsafe ([`Error::FolderUnsafe`]), not as made
/// ([`Error::FolderNotAsMade`]) or with a `Goetia` that became a link meanwhile ([`Error::OwnFolderLink`]): records
/// under them cannot be trusted, and the service uses none of them. Any other failure of the judgement fails the
/// install.
pub(in crate::backend::scm) fn refuse_held_records_at(id: &Id) -> Result<()> {
    let folders = FolderCheck::new(CheckPermissions::Enable);
    refuse_held_records_in(&program_data()?, id, |path| folders.judge(path))
}

/// [`refuse_held_records_at`] under `program_data`, whose folders `judge` judges.
fn refuse_held_records_in(program_data: &Path, id: &Id, judge: impl Fn(&Path) -> Result<Judged>) -> Result<()> {
    let runs = Runs::of(program_data, id);
    match runs.judge_roots(judge) {
        Ok(FolderOutcome::Present) => refuse_held_records(id, &runs),
        Ok(FolderOutcome::Absent | FolderOutcome::Foreign)
        | Err(Error::FolderUnsafe { .. } | Error::FolderNotAsMade { .. } | Error::OwnFolderLink { .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Refuses an install of `id` over run records something holds ([`Error::RunRecordsHeld`]), e.g. a run left by
/// `uninstall --no-stop`. One non-waiting pass over [`Runs::held_pin`]; nothing is changed.
fn refuse_held_records(id: &Id, runs: &Runs) -> Result<()> {
    match runs.held_pin()? {
        Some(pin) => Err(Error::RunRecordsHeld {
            id: id.to_string(),
            pin,
        }),
        None => Ok(()),
    }
}

/// What a write of a task makes besides its registration, and what an up-to-date install makes again
/// ([`task_beside_with`]): the record directory naming `principal`, and the default log naming `principal` and
/// `kept_log`, the accounts a service that is being retyped to this task still runs as
/// ([`Scm::retype_to_task_with`]). Nothing is read back.
fn task_records(id: &Id, runs: &Runs, principal: &Sid, kept_log: &[Sid]) -> Result<()> {
    run_records(id, runs, std::slice::from_ref(principal))?;
    let accounts = [kept_log, std::slice::from_ref(principal)].concat();
    default_log::ensure(runs.program_data(), id, &Naming::alike(&accounts)).map(drop)
}

/// What [`task_records`] would refuse as things stand, found without changing anything: the record directory
/// that is a link ([`Runs::check_directory`]), and the default log that is a directory, a link or being deleted
/// ([`default_log::check`]). An account change calls it first, before anything is sent: the delete of the old task
/// would otherwise leave nothing at the id.
fn check_records(id: &Id, runs: &Runs) -> Result<()> {
    runs.check_directory()?;
    default_log::check(runs.program_data(), id)
}

/// The SID of the account the service `old` runs as, for its default log to name until the retype lands. A native
/// service has no default log, and a service whose account is gone has no one to name.
fn kept_service_account(old: &ScmSnapshot) -> Result<Option<Sid>> {
    if old.blob().is_ok_and(|blob| !generate::hosted(&blob.spec)) {
        return Ok(None);
    }
    registered_account_sid(old.config()?)
}

/// What an install that finds the task `installed`, which runs as `account`, up to date makes again if it is gone
/// ([`task_beside_with`]), under the machine's `%ProgramData%`: the folders above the record directory are always
/// judged, as a write does ([`runs_for_write`]).
pub(in crate::backend::scm) fn task_beside(installed: &TaskSnapshot, account: &DaemonAccount) -> Result<()> {
    task_beside_with(
        &program_data()?,
        &FolderCheck::new(CheckPermissions::Enable),
        installed.id(),
        account,
        |account| prepare(account, Right::Batch),
    )
}

/// What a write of task `id` makes besides its registration, made again: the folders above the record directory
/// under `program_data` (`folders` judges them: [`runs_in`]), what the machine must hold for `account` (`prepare`: see
/// [`prepare`]), the record directory with the marker a dead uninstall left cleared ([`Runs::ensure`]), and the default
/// log ([`task_records`]), which name `account` alone. The record directory is not made by `runs_in`, but the folders
/// above it may be; a refusal there comes before anything the account needs (the logon right, the event source, the
/// records, the log). Moving the task to another account is a write's job, which finds the task registered as another.
fn task_beside_with(
    program_data: &Path,
    folders: &FolderCheck,
    id: &Id,
    account: &DaemonAccount,
    prepare: impl FnOnce(&DaemonAccount) -> Result<()>,
) -> Result<()> {
    let runs = runs_in(program_data, id, folders)?;
    prepare(account)?;
    task_records(id, &runs, account.sid(), &[])
}

// Enable and disable ==================================================================================================

impl Scm {
    pub(in crate::backend::scm) fn task_enable(&self, snapshot: &TaskSnapshot) -> Result<EnableOutcome> {
        self.task_set_armed(snapshot, true)
    }

    pub(in crate::backend::scm) fn task_disable(&self, snapshot: &TaskSnapshot) -> Result<EnableOutcome> {
        self.task_set_armed(snapshot, false)
    }

    /// [`Self::task_set_armed_with`] over the machine's records and account lookup, with the manager's password,
    /// asked by the SID the account resolves to as [`TaskSnapshot::other_account`] resolves it.
    fn task_set_armed(&self, snapshot: &TaskSnapshot, armed: bool) -> Result<EnableOutcome> {
        let runs = Runs::of(&program_data()?, snapshot.id());
        self.task_set_armed_with(snapshot, armed, &runs, sid_of_account, |account, written| {
            self.password(snapshot.id(), DaemonKind::Task, account, || {
                sid_of_account(account, written)
            })
        })
    }

    /// Registers `snapshot`'s task again armed or not, and nothing else changed ([`armed_registration`]).
    /// `password` gets the real user's password for the user's name and how the blob's spec wrote it (`None` for a
    /// principal), before anything is sent; `lookup` finds an account's SID. Refused first under the removal's
    /// marker ([`UNFINISHED_CHANGE`]), before the password is asked for.
    ///
    /// [`EnableOutcome::Raced`], with nothing changed, when a person had to be waited for ([`Answer::Asked`]: the
    /// marker and the task are old by now), or as [`Self::register_over`] answers it.
    pub(super) fn task_set_armed_with(
        &self,
        snapshot: &TaskSnapshot,
        armed: bool,
        runs: &Runs,
        lookup: impl Fn(&str, Option<Written<'_>>) -> Result<Sid>,
        password: impl FnOnce(&str, Option<Written<'_>>) -> Result<Answer<String>>,
    ) -> Result<EnableOutcome> {
        let id = snapshot.id();
        let verb = if armed { "enable" } else { "disable" };
        refuse_under_marker(runs, verb, id)?;
        let Arming {
            xml,
            principal,
            user,
            written,
        } = armed_registration(snapshot, armed, verb, &lookup)?;
        let password = match &user {
            None => None,
            Some(name) => match password(name, written)? {
                Answer::Known(password) => Some(password),
                Answer::Asked => return Ok(EnableOutcome::Raced),
            },
        };
        let registered = self
            .register_over(
                &TaskPath::of(id),
                &xml,
                &principal,
                password.as_deref(),
                Some(snapshot.registered()),
            )
            .map_err(|e| match &user {
                Some(name) => self.forgetting_rejected(e, || lookup(name, written)),
                None => e,
            })?;
        Ok(match registered {
            Registration::Created => EnableOutcome::Done,
            Registration::Raced => EnableOutcome::Raced,
        })
    }
}

/// Refuses `verb` of task `id` while the removal's marker stands ([`UNFINISHED_CHANGE`]).
fn refuse_under_marker(runs: &Runs, verb: &str, id: &Id) -> Result<()> {
    let closed = runs
        .is_closed()
        .map_err(|e| Error::os(format!("check whether `{id}` is being installed or uninstalled"), e))?;
    if closed {
        return Err(Error::os(
            format!("{verb} `{id}`"),
            advised(
                std::io::ErrorKind::ResourceBusy,
                UNFINISHED_CHANGE,
                finish_change(id.as_str()),
            ),
        ));
    }
    Ok(())
}

/// What `enable` or `disable` registers of a task ([`armed_registration`]).
struct Arming<'s> {
    /// The stored XML, armed or not.
    xml: String,
    /// What it is registered as ([`StoredAccount::principal`]).
    principal: Principal,
    /// Who is asked for a password ([`StoredAccount::user`]).
    user: Option<String>,
    /// How the blob's spec wrote its user; `None` for a principal.
    written: Option<Written<'s>>,
}

/// What `verb` registers of `snapshot`'s task. `disable` removes the triggers. `enable`, when at least one stored
/// trigger is switched on, keeps the stored triggers as they are and sets the task's own flag; when there is none, it
/// compiles them from the blob (a blob that will not decode is the error). Either way the task's own flag is true.
///
/// Refused when the registration is for another account than the blob's user names now
/// ([`TaskSnapshot::checked_account`], by `lookup`): registering it in place would move the principal and keep the
/// old account's security descriptor, so its shim could not read the task. A lookup that cannot answer fails it.
fn armed_registration<'s>(
    snapshot: &'s TaskSnapshot,
    armed: bool,
    verb: &str,
    lookup: impl Fn(&str, Option<Written<'_>>) -> Result<Sid>,
) -> Result<Arming<'s>> {
    let (registered, id) = (snapshot.registered(), snapshot.id());
    let xml = if !armed {
        TaskXml::without_triggers(&registered.xml)?
    } else if TaskXml::has_triggers(&registered.xml) {
        TaskXml::with_own_flag(&registered.xml, true)?
    } else {
        let blob = snapshot.blob().map_err(Error::kept)?;
        TaskXml::with_triggers(&registered.xml, &blob.spec)?
    };
    let stored = stored_account(registered)?;
    let written = match &stored {
        StoredAccount::Blob(_) => {
            let (blob, other) = snapshot.checked_account(lookup)?;
            if let Some(shown) = other {
                return Err(Error::os(
                    format!("{verb} `{id}`"),
                    registered_for_another_account(id, &shown),
                ));
            }
            written_user(&blob.spec.common().user)
        }
        // Registered again under its own principal, as it stands: no other account to move it to.
        StoredAccount::Principal(_) => None,
    };
    Ok(Arming {
        xml,
        principal: stored.principal(registered)?,
        user: stored.user().map(str::to_owned),
        written,
    })
}

// Retype ==============================================================================================================

impl Scm {
    /// An install that changes a task into a service, which logs on as `logon`: the task is refused while it runs;
    /// what the machine must hold for the service is seen to; the task is removed; the service is created. A start
    /// the user makes between the check and the removal is the user's own action, and a crash between the removal
    /// and the creation leaves nothing at the id, which an install that runs again creates.
    /// A dead service of the id, which would refuse the creation, is gone by then: `write` waited for it, under the
    /// lock.
    ///
    /// The install lock is held from here to the end of the install, as the removal and the sweep after
    /// the creation need it: a service that runs the shim host holds it already, and a native one,
    /// whose install takes none, takes it here. That may wait for another command, so `old` may be old:
    /// [`WriteOutcome::Raced`], with the lock held for the next try.
    pub(in crate::backend::scm) fn retype_to_service(
        &self,
        spec: &DaemonSpec,
        definition: &ScmRegistration,
        old: &TaskSnapshot,
        scope: &mut Option<InstallLock>,
        logon: Logon,
    ) -> Result<WriteOutcome> {
        if scope.is_none() {
            *scope = Some(InstallLock::acquire()?);
            return Ok(WriteOutcome::Raced);
        }
        let runs = Runs::of(&program_data()?, old.id());
        let Logon { account, password } = logon;
        let wrote = self.retype_to_service_with(
            old,
            &runs,
            &mut System,
            || prepare(&account, Right::Service),
            || {
                apply_gated(definition, &account, password, true, false)?;
                make_default_log(spec, account.sid(), &[], Step::Narrow)?;
                Ok(WriteOutcome::Done)
            },
        )?;
        self.sweep_after_retype();
        Ok(wrote)
    }

    /// [`Self::retype_to_service`] over `processes` and the record directory `runs`, with `gate`, which
    /// sees to what the machine must hold for the service, and `create`, which creates it.
    /// The order is the contract: refuse a task that runs, then `gate`, then the removal, then `create`;
    /// a failure of any step leaves the task as the steps before it left it, and a refusal or a failed
    /// `gate` leaves it untouched.
    pub(super) fn retype_to_service_with<P: Processes>(
        &self,
        old: &TaskSnapshot,
        runs: &Runs,
        processes: &mut P,
        gate: impl FnOnce() -> Result<()>,
        create: impl FnOnce() -> Result<WriteOutcome>,
    ) -> Result<WriteOutcome> {
        self.refuse_running_task_with(old, |pid| processes.alive(pid))?;
        gate()?;
        self.task_remove_with(old, runs, RunInFlight::Stop, processes)?;
        create()
    }

    /// Refuses a retype of `old`, a task, while it runs: [`Error::RetypeRunning`]. `alive` judges the
    /// processes the listing names.
    fn refuse_running_task_with(
        &self,
        old: &TaskSnapshot,
        alive: impl FnMut(u32) -> std::io::Result<Liveness>,
    ) -> Result<()> {
        refuse_running(old.id(), DaemonKind::Task, self.task_state_with(old, alive)?)
    }

    /// The change of the service `old` into the task `definition`, which logs on as `logon`. See
    /// [`Self::retype_to_service`]; the steps are [`Self::retype_to_task_with`]'s. The task's install holds the lock
    /// already.
    pub(in crate::backend::scm) fn retype_to_task(
        &self,
        definition: &TaskXml,
        old: &ScmSnapshot,
        scope: &mut Option<InstallLock>,
        logon: &Logon,
    ) -> Result<WriteOutcome> {
        debug_assert!(scope.is_some(), "a task's install holds the install lock");
        let runs = runs_for_write(definition.id())?;
        let wrote = self.retype_to_task_with(
            definition,
            &runs,
            logon,
            |account| prepare(account, Right::Batch),
            || {
                refuse_running(
                    old.id(),
                    DaemonKind::Service,
                    self.service_live_status(old)?.common().state,
                )?;
                kept_service_account(old)
            },
            || self.service_retire(old),
        )?;
        self.sweep_after_retype();
        Ok(wrote)
    }

    /// [`Self::retype_to_task`] over the record directory `runs`, with `prepare` (what the machine must hold for
    /// the task's account), `inspect` (refuses a service that runs, [`Error::RetypeRunning`], and gives the SID of
    /// the account it runs as, if a default log names it) and `retire` (the service is removed).
    ///
    /// The default log names the service's account and the task's before the service is retired, and the task's
    /// alone once the task is registered: the service runs as its account until it is retired, so
    /// neither a failed retirement nor a failed or raced registration leaves the log unusable by what is
    /// registered, and the next install corrects what a failure left. `retire` returns once the service is
    /// stopped, a start in progress waited out first (the service is disabled, so none follows), so no shim of it
    /// can still be before opening its log when the log is narrowed. The order is the contract: the service is
    /// refused while it runs and its account is looked up (`inspect`), then `prepare` and the record directory, then
    /// the log for both accounts, then `retire`, then the registration, then the log for the task's account alone. A
    /// refusal, a failed lookup, a failed preparation or a failed log leaves the service as it was.
    pub(super) fn retype_to_task_with(
        &self,
        definition: &TaskXml,
        runs: &Runs,
        logon: &Logon,
        prepare: impl FnOnce(&DaemonAccount) -> Result<()>,
        inspect: impl FnOnce() -> Result<Option<Sid>>,
        retire: impl FnOnce() -> Result<()>,
    ) -> Result<WriteOutcome> {
        let id = definition.id();
        let service = accounts_kept_before_change(true, logon.account.sid(), inspect)?;
        refuse_held_records(id, runs)?;
        prepare(&logon.account)?;
        task_records(id, runs, logon.account.sid(), service.as_slice())?;
        retire()?;
        let wrote = self.task_register(id, definition, logon, Registering::Create { armed: false })?;
        // Any other end than a landed registration leaves the log named wide; the next install corrects it.
        if matches!(wrote, WriteOutcome::Done) && service.is_some() {
            let alone = std::slice::from_ref(logon.account.sid());
            default_log::ensure(runs.program_data(), id, &Naming::alike(alone))?;
        }
        Ok(wrote)
    }

    /// The sweep of what the removal left: the file a removed service's or task's host named, which
    /// the daemon now installed may or may not run. The removal sweeps nothing itself (it would delete
    /// the host the new daemon is about to name), so the install sweeps once the new daemon exists.
    /// Like an install's own sweep, it does not fail the install.
    fn sweep_after_retype(&self) {
        if let Some(shim) = &self.shim {
            self.sweep_before_install(&**shim);
        }
    }
}

#[cfg(test)]
#[path = "write_tests.rs"]
mod write_tests;
