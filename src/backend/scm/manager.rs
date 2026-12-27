//! The effectful SCM backend (`#[cfg(windows)]`).
//!
//! Handles both `Protocol::Plain` (under the host the manager's
//! [`ShimProvider`] supplies, which runs `shim::run`) and
//! `Protocol::Native`; `generate::registration` builds the `ImagePath`/blob
//! for both. `Protocol::Plain`'s own integration tests live in
//! `tests/shim_integration.rs`, not `tests/scm_integration.rs`, because they
//! need `CARGO_BIN_EXE_goetia-shim`.
//!
//! ## The five traps this module addresses
//!
//! **1. Ownership has only one proof for `protocol: native`.** `protocol: plain`'s
//! `ImagePath` (the service host's command, written atomically by `CreateServiceW`)
//! is a second proof of ownership independent of `Parameters`; `protocol: native`'s
//! `ImagePath` is just the daemon's own command, indistinguishable from any
//! other service that happens to run the same executable, so it cannot serve
//! that role. This means the crash window between `CreateServiceW` and the
//! `Parameters` write (see point 5) has no in-tool escape route for
//! `protocol: native` the way it does for `protocol: plain`: `read` classifies
//! such an orphan as foreign (no marker at all), and the next
//! `install` refuses with [`crate::decide::foreign_recovery`]'s named command — the
//! real Windows analogue of `sc.exe delete <id>` (or Services MMC), which is
//! in fact the exact remedy: nothing but deleting the orphan and re-running
//! `install` can recover it. `interrupted_install_is_recoverable` in
//! `tests/scm_integration.rs` pins this. `uninstall`, meanwhile, still does
//! not need a *decodable* blob — only the `Marker` field, so a corrupted
//! (but present) `Spec` value never wedges an id.
//!
//! **2. Stopping (and starting) must not poll.** `windows-service`'s
//! `stop()`/`start()` return as soon as SCM accepts the request, not once
//! the transition completes, and the crate wraps no wait primitive. See
//! `super::wait`, which uses `NotifyServiceStatusChangeW` — a real kernel
//! rendezvous, never a `Sleep`+`QueryServiceStatusEx` poll.
//!
//! **3. Uninstall must disable, stop what runs, then delete.**
//! `DeleteService` on a running service only *marks* it for deletion: the record survives until
//! every `SC_HANDLE` closes and the service stops, so the next `install` would be refused
//! ([`Error::MarkedForDeletion`]). Even the record of a stopped service can outlive its last handle by some
//! milliseconds; an `install` waits for it to go before it registers anything (`marked`). A restart policy adds a
//! race: SCM can start the service between any read of its state and a later call. `uninstall_locked` therefore
//! opens its wait actor first, sets the start type to `SERVICE_DISABLED` (a disabled service's recovery restart
//! fails with `ERROR_SERVICE_DISABLED` and `StartService` is refused, so a restart queued or made
//! after the disable starts nothing; a disable that lands once an attempt has begun does not stop
//! it, P23), stops whatever runs, including a start that had already begun, and only
//! then closes the actor and deletes through a fresh `DELETE` handle. The stop never relies on an earlier observation: it
//! is sent on a notification or on the status an arm returns and, when SCM rejects it, the state is
//! read again. A failure
//! before the delete leaves the service in place and disabled, and re-running `uninstall` is the
//! retry. A service that ran a shim file also has that file to clean up: `uninstall` holds the
//! install lock, holds the host's process before the stop, waits for it after the delete, and then
//! sweeps what nothing references (see `Scm::finish_uninstall`). `--no-stop` accepts the mark: a run in flight is
//! left, with its shim file, and SCM removes the record once it has stopped.
//!
//! **4. A real account needs `SeServiceLogonRight`.** `CreateServiceW`
//! succeeds without it; the first start then fails with error 1069
//! (`ERROR_SERVICE_LOGON_FAILED`) while `install` has already reported success. See
//! `identity::grant_logon_right`, called before the service is
//! created or changed, for every account [`generate::account_needs_password`]
//! says needs a password — every other account (`LocalSystem`, a built-in, or an
//! `NT SERVICE\<id>` virtual account) already holds the right, and
//! `LookupAccountNameW` (which `identity::require_user_account` goes through) does not even
//! resolve the first three by those spellings. The grant does no lookup: first
//! `identity::require_user_account` refuses such an account that is not a user (a group, a
//! domain), because the right would reach every account in it, and the grant takes the SID that
//! check found. The check comes before the password is read, and the grant after it.
//!
//! **5. Create with `SERVICE_DEMAND_START`, write `Parameters` immediately
//! after.** Not `SERVICE_DISABLED` (which would block an explicit `start`),
//! and no separate start-type flip — boot-enablement is outside every drift
//! comparison, so an install interrupted before the flip is not a
//! meaningful failure mode here (see point 1 for the window that *is*).
//! `enable`/`disable` flip between `SERVICE_AUTO_START` and
//! `SERVICE_DEMAND_START` after the fact, via `ChangeServiceConfigW` with
//! `SERVICE_NO_CHANGE` on every other field (see `set_start_type`).
//!
//! ## `env` on `protocol: native` (spec §8 must-verify #5)
//!
//! Per-service environment variables **are** supported for `protocol: native`,
//! via the documented (if obscure) `Services\<name>\Environment`
//! `REG_MULTI_SZ` value — a list of `NAME=value` lines SCM adds to the
//! environment of the service process at launch. It is part of
//! `ScmRegistration`'s `Display` text, so a hand-edit to `Environment` alone is a
//! conflict, and an up-to-date install writes nothing.
//! `managed_kind_environment_availability` in `tests/scm_integration.rs`
//! verifies the mechanism empirically, on the real (elevated) Windows CI
//! runner.
//!
//! ## Passwords
//!
//! Per the design spec's "Windows accounts" section, a real (non-built-in,
//! non-virtual) account needs a password, supplied via the
//! `GOETIA_SERVICE_PASSWORD` environment variable, or asked of the prompt the manager was given — never
//! `goetia.yaml`. See `Scm::logon`, the first step of every write, which never even reads that variable for
//! a built-in or virtual account (see `generate::account_needs_password`):
//! a value left over from installing a different daemon must not silently
//! reach `CreateServiceW`/`ChangeServiceConfigW` for one that needs none —
//! Windows rejects a password outright for those accounts.

mod cause;
pub(in crate::backend::scm) mod identity;
pub(in crate::backend::scm) mod marked;
pub(in crate::backend::scm) mod registry;
mod service_log;
pub(crate) mod task;
#[cfg(any(test, feature = "testing"))]
pub(crate) use identity::service_account_sid;
#[cfg(any(test, feature = "testing"))]
pub(crate) use identity::sid_for_account_name;
pub use identity::{PasswordPrompt, PasswordRequest};
#[cfg(any(test, feature = "testing"))]
pub(crate) use registry::{EVENT_SOURCE_KEY, EVENT_TYPES_SUPPORTED};

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use windows_service::service::{
    Service, ServiceAccess, ServiceActionType, ServiceConfig, ServiceErrorControl, ServiceFailureResetPeriod,
    ServiceInfo, ServiceStartType, ServiceState as WinState, ServiceType,
};
use windows_service::service_manager::{ServiceManager as WinServiceManager, ServiceManagerAccess};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_SERVICE_LOGON_FAILED, ERROR_SERVICE_MARKED_FOR_DELETE, LocalFree,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfigW, QueryServiceConfig2W, SERVICE_CONFIG_PRESHUTDOWN_INFO, SERVICE_NO_CHANGE,
    SERVICE_PRESHUTDOWN_INFO,
};
use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

#[cfg(test)]
pub(super) use self::cause::Daemon;
pub(super) use self::cause::Runs;
use self::identity::{Answer, DaemonAccount};
use self::marked::Record;
use self::registry::{RegistryReadOutcome, ServicesRoot};
use self::service_log::LogMark;
use self::task::{Com, Purpose, TaskApi, TaskRun, TaskSnapshot, combined, refuse_held_records_at, task_beside, which};
use super::exit_status::ERROR_SERVICE_DOES_NOT_EXIST;
use super::wait::{
    EndProcessOutcome, FailedStart, IncompleteStop, ProcessWaitFailure, QueriedState, SettleError, ShimKind,
    StopAndAwaitExitOutcome, StopSent, Waited, end_on_incomplete_stop, end_process,
};
use crate::backend::kill::{KillOutcome, kill_failed, kill_service};
use crate::backend::scm::default_log;
use crate::backend::scm::folder::{make_goetia_folders, program_data};
use crate::backend::scm::generate::{self, FailureActions as GenFailureActions, ScmRegistration, WindowsDefinition};
use crate::backend::scm::instance::TaskAccount;
use crate::backend::scm::kill::system::Held;
use crate::backend::scm::kill::{HeldProcess, HoldOutcome, hold_if_possible};
use crate::backend::scm::parameters::Parameters;
use crate::backend::scm::shim::acl::{CheckPermissions, FolderCheck, check_log, refuse_host_link};
use crate::backend::scm::shim::embedded::{ShimFile, folder_in, shim_file};
use crate::backend::scm::shim::lock::InstallLock;
use crate::backend::scm::shim::marker;
use crate::backend::scm::shim::provider::{ShimProvider, require_absolute};
use crate::backend::scm::shim::sweep::{
    LeftBehind, ProviderFolder, SweepFailure, left_behind, normalise, referenced_hosts, second_folder, sweep_folder,
};
use crate::backend::scm::sid::Sid;
use crate::backend::scm::wide::{units_until_nul, wide_null_cut};
use crate::backend::scm::win32::winapi_io;
use crate::backend::standby::within;
use crate::backend::{
    Backend, Decoded, EnableOutcome, Identity, InstalledDefinition, InstalledService, ReadOutcome, Scan, ScanEntry,
    Settle, Standing, Unnamed, WriteOutcome,
};
use crate::blob::Blob;
use crate::decide::{ExternalConfig, Outcome};
use crate::error::{
    AccountKey, Error, Hint, PromptAbsence, Reason, RecordHolder, Result, StartAccount, carried_composite, os_error_in,
    target_failed,
};
use crate::manager::budget::{self, Deadline};
use crate::manager::log_tail::with_log;
use crate::manager::{Budget, DaemonStatus, Installed, RunInFlight, State, Status, Step};
use crate::shim::HostCommand;
use crate::spec::{AccountId, DaemonKind, DaemonSpec, Id, Protocol, User};

// Scm =================================================================================================================

/// The Windows service manager. Every operation opens exactly the SCM/registry handles it needs and
/// closes them again.
pub struct Scm {
    /// `None` for [`Scm::new`]: no host to provide, and no files of the manager's own to sweep.
    shim: Option<Box<dyn ShimProvider>>,
    folders: FolderCheck,
    /// Task Scheduler: the real one, unless an in-crate test put a [`TaskApi`] in its place.
    tasks: Box<dyn TaskApi>,
    /// Who is asked for a password the variable does not give ([`identity::Remembered`]), or why nobody is.
    prompt: std::result::Result<identity::Remembered, PromptAbsence>,
}

impl Scm {
    /// A manager with no shim provider: `protocol: native` services work, a `protocol: plain` one cannot
    /// be installed or previewed ([`Error::NoShimProvider`]), and `status` and `list` judge what is
    /// installed without one.
    pub fn new() -> Self {
        Self {
            shim: None,
            folders: FolderCheck::new(CheckPermissions::Enable),
            tasks: Box::new(Com),
            prompt: Err(PromptAbsence::NoPrompt),
        }
    }

    /// A manager whose `protocol: plain` services run the host `provider` supplies. `check` says
    /// whether the folder of what `provider` returns is checked for permissions that would let
    /// another account replace it. It also decides which folders `provider`'s sweep may list and
    /// delete in: a sweep checks the folder with it too.
    pub fn with_shim(provider: impl ShimProvider + 'static, check: CheckPermissions) -> Self {
        Self {
            shim: Some(Box::new(provider)),
            folders: FolderCheck::new(check),
            tasks: Box::new(Com),
            prompt: Err(PromptAbsence::NoPrompt),
        }
    }

    /// This manager, asking `prompt` for a real account's password when `GOETIA_SERVICE_PASSWORD` is
    /// unset: to install a daemon that runs as one, and to `enable` and `disable` such a task, which
    /// register it again. An install asks while it holds no install lock, and only when a read of what is
    /// installed, made then, finds it will write, or fails in an install that will take that lock: an up-to-date
    /// install asks nothing. A change that races the install can make it write after all, and it then asks at the
    /// write, which may hold the install lock. Every goetia command that takes that lock (an install of a task or a
    /// `protocol: plain` service, a `protocol: native` service that replaces a task, an uninstall) waits while a
    /// prompt is open under it.
    /// Once a person has answered, a write reads what is installed again before it changes anything.
    /// A manager with no prompt refuses an install that will write, or an `enable` or `disable`, with
    /// [`Error::PasswordRequired`]. `prompt` is asked once per
    /// account, and again after Task Scheduler rejects the account's password ([`Error::TaskPasswordRejected`]) or SCM
    /// refuses a start of a service that runs as it ([`Error::ServiceLogonFailed`]); after a
    /// [`Error::PromptInterrupted`], never again. Where threads share the manager, a refusal that comes late can make it
    /// forget a newer answer, which is then asked for once more. The answers stay in memory for the manager's life,
    /// so a manager with a prompt is made for one command.
    pub fn with_password_prompt(self, prompt: impl PasswordPrompt + 'static) -> Self {
        Self {
            prompt: Ok(identity::Remembered::new(prompt)),
            ..self
        }
    }

    /// This manager, asking nobody for a password: a write that needs one the variable does not give is refused
    /// with [`Error::PasswordRequired`], which names `absence` as why nobody was asked.
    pub fn without_password_prompt(self, absence: PromptAbsence) -> Self {
        Self {
            prompt: Err(absence),
            ..self
        }
    }

    /// The password of real user `account`, whose SID `sid` gives, for daemon `id` of `kind`
    /// ([`identity::password`]).
    fn password(
        &self,
        id: &Id,
        kind: DaemonKind,
        account: &str,
        sid: impl FnOnce() -> Result<Sid>,
    ) -> Result<Answer<String>> {
        identity::password(self.prompt.as_ref().map_err(|absence| *absence), account, id, kind, sid)
    }

    /// What a write of `spec` as `desired` registers the daemon to log on with: the account, looked up once, and a real
    /// user's password. An account that needs a password and is no user is refused before one is asked for. It
    /// comes before anything else a write does, so that an [`Answer::Asked`] leaves nothing to undo.
    fn logon(&self, spec: &DaemonSpec, desired: &WindowsDefinition) -> Result<Answer<Logon>> {
        let account = daemon_account(desired, written_user(&spec.common().user))?;
        let password = match &account {
            // Never given one: `GOETIA_SERVICE_PASSWORD` may be left over from installing another daemon, and nothing
            // else would catch it (`ScmRegistration` has no password field) before Windows refused it.
            DaemonAccount::Service(_) => None,
            // Without one, install would report success and every start would fail with error 1069
            // (`ERROR_SERVICE_LOGON_FAILED`), so a missing one is an error.
            DaemonAccount::User(user) => {
                let sid = || Ok(user.sid().clone());
                match self.password(&spec.common().id, spec.kind(), &registered_name(desired), sid)? {
                    Answer::Known(password) => Some(password),
                    Answer::Asked => return Ok(Answer::Asked),
                }
            }
        };
        Ok(Answer::Known(Logon { account, password }))
    }

    /// `e`, a write's error. A [`Error::TaskPasswordRejected`] forgets the answer of the account `sid` gives
    /// ([`Self::forget_refused`]).
    fn forgetting_rejected(&self, e: Error, sid: impl FnOnce() -> Result<Sid>) -> Error {
        if matches!(e, Error::TaskPasswordRejected { .. }) {
            self.forget_refused(|| sid().map(Some));
        }
        e
    }

    /// After an account refused to log on with a password: the prompt forgets its answer for the account `sid` gives,
    /// so that the account's next ask asks again ([`identity::Remembered::forget`]). `sid` is called for only when
    /// there is a prompt; when it names no account (it fails, or the account no longer exists), the one that refused
    /// cannot be told, and every answer is forgotten.
    fn forget_refused(&self, sid: impl FnOnce() -> Result<Option<Sid>>) {
        if let Ok(prompt) = &self.prompt {
            match sid().ok().flatten() {
                Some(sid) => prompt.forget(&sid),
                None => prompt.forget_every(),
            }
        }
    }

    /// After SCM refused to log on the account of service `id`: forgets the prompt's answer for it
    /// ([`Self::forget_refused`]), and gives the account if the lookup found none. A lookup of the account that has not
    /// answered within [`Budget::DEFAULT`] has failed. The start's own deadline is not its limit: that may be spent,
    /// and a lookup never made would forget the answers of every other account.
    fn logon_refused(&self, id: &Id) -> Option<AccountKey> {
        let id = id.clone();
        self.logon_refused_over(Budget::DEFAULT.start(), move || configured_account_sid(&id))
    }

    /// [`Self::logon_refused`] over the `lookup` of the account.
    fn logon_refused_over(
        &self,
        deadline: Deadline,
        lookup: impl FnOnce() -> Result<Sid> + Send + 'static,
    ) -> Option<AccountKey> {
        let account = within(deadline, "the account was looked up", move || Ok(lookup()))
            .unwrap_or_else(|e| Err(Error::RawOs { os: e }));
        let missing = match &account {
            Err(Error::AccountLookup { what, .. }) => what.missing().cloned(),
            _ => None,
        };
        self.forget_refused(|| identity::known_account(account));
        missing
    }

    /// Asks the prompt for the password of the account a hosted install of `spec` as `desired` registers, before the
    /// install lock, when [`identity::ask_ahead`] says to, so that no install waits while a person types; the writes ask
    /// again and get the same answer. An install that writes and has no way to get the password fails here.
    fn ask_ahead(
        &self,
        spec: &DaemonSpec,
        desired: &WindowsDefinition,
        writes: impl FnOnce() -> Result<bool>,
    ) -> Result<()> {
        identity::ask_ahead(
            self.prompt.as_ref().map_err(|absence| *absence),
            &registered_name(desired),
            &spec.common().id,
            spec.kind(),
            || daemon_account(desired, written_user(&spec.common().user)),
            writes,
        )
    }

    /// This manager over `tasks` in place of the real Task Scheduler, for in-crate tests, as
    /// [`with_shim`](Self::with_shim) puts a provider in place of the stock host.
    #[cfg(test)]
    pub(crate) fn with_tasks(self, tasks: Box<dyn TaskApi>) -> Self {
        Self { tasks, ..self }
    }

    /// The provider, or [`Error::NoShimProvider`] for a manager built without one.
    fn provider(&self) -> Result<&dyn ShimProvider> {
        self.shim.as_deref().ok_or(Error::NoShimProvider)
    }
}

impl Default for Scm {
    fn default() -> Self {
        Self::new()
    }
}

/// What `read` saw of a service goetia marked.
pub(crate) struct ScmSnapshot {
    id: Id,
    blob: Decoded,
    /// Its `Parameters` values, which hold the only proof of ownership `protocol: native` has.
    parameters: Parameters,
    /// The one object every query of this snapshot asks, so that a service deleted and recreated
    /// meanwhile cannot answer part of them: the one `read` opened to classify it, or, for one
    /// `scan` classified from the registry alone, the one [`Self::service`] opens on first use.
    service: OnceLock<Service>,
    /// Whether the read found the service dead ([`Record::Dead`]), with no task at the id. Set by [`which`].
    dead: bool,
    /// The service's configuration, queried by whichever of `installed`, `regenerate` and
    /// `live_status` asks first and kept: a verb that needs it twice (`judge` reads what is
    /// installed, then regenerates against it) cannot fail on the second read.
    config: OnceLock<ServiceConfig>,
}

/// What `read_marker` hands on of a service: its `Parameters` and the object `read` opened.
type Opened = (Parameters, Option<Service>);

impl ScmSnapshot {
    fn new(id: Id, blob: Decoded, (parameters, opened): Opened) -> Self {
        let service = OnceLock::new();
        if let Some(opened) = opened {
            // A fresh cell takes the first value.
            let _ = service.set(opened);
        }
        Self {
            id,
            blob,
            parameters,
            service,
            dead: false,
            config: OnceLock::new(),
        }
    }
}

impl InstalledService for ScmSnapshot {
    fn id(&self) -> &Id {
        &self.id
    }

    fn blob(&self) -> std::result::Result<&Blob, &Arc<Error>> {
        self.blob.as_ref()
    }
}

impl ScmSnapshot {
    /// The snapshot's service: the one `read` opened, or one opened by name on first use. A service
    /// gone by then is [`Error::NotInstalled`].
    fn service(&self) -> Result<&Service> {
        if let Some(service) = self.service.get() {
            return Ok(service);
        }
        let id = &self.id;
        let service = open_scm(ServiceManagerAccess::CONNECT)?
            .open_service(id.as_str(), ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG)
            .map_err(|e| {
                if is_not_found(&e) {
                    Error::NotInstalled {
                        id: id.as_str().to_string(),
                    }
                } else {
                    to_error(&format!("open `{id}` to query it"), e)
                }
            })?;
        Ok(self.service.get_or_init(|| service))
    }

    /// The service's configuration, queried on the first call and kept.
    fn config(&self) -> Result<&ServiceConfig> {
        if let Some(config) = self.config.get() {
            return Ok(config);
        }
        let id = &self.id;
        let config = self
            .service()?
            .query_config()
            .map_err(|e| to_error(&format!("query configuration for `{id}`"), e))?;
        Ok(self.config.get_or_init(|| config))
    }

    /// The id, with the service `read` opened closed: a verb that deletes the service, or waits on
    /// it through a handle of its own, must not leave this one open.
    fn into_id(self) -> Id {
        self.id
    }
}

/// What `read` saw at a marked id, in whichever of the two stores holds it: an id is one namespace
/// across the SCM and Task Scheduler, and an id goetia marked in both reads as the service, unless that is dead (see
/// [`task::which`]).
// As `ReadOutcome::Marked`, a whole snapshot per variant, one per daemon per verb; same call.
#[allow(clippy::large_enum_variant)]
pub(crate) enum WindowsSnapshot {
    Service(ScmSnapshot),
    Task(TaskSnapshot),
}

/// The lock makes nothing an install would take back.
impl Settle for Option<InstallLock> {
    fn settle(&mut self, _standing: impl FnOnce() -> Standing) {}
}

impl InstalledService for WindowsSnapshot {
    fn id(&self) -> &Id {
        match self {
            WindowsSnapshot::Service(snapshot) => snapshot.id(),
            WindowsSnapshot::Task(snapshot) => snapshot.id(),
        }
    }

    fn blob(&self) -> std::result::Result<&Blob, &Arc<Error>> {
        match self {
            WindowsSnapshot::Service(snapshot) => snapshot.blob(),
            WindowsSnapshot::Task(snapshot) => snapshot.blob(),
        }
    }
}

/// What one pass over the `Services` key says of the host's services. Read directly from the registry rather than
/// `windows-service`'s enumeration API: `SC_MANAGER_ENUMERATE_SERVICE`/`EnumServicesStatusExW` need no more privilege
/// than reading this key does, and one pass here avoids an `OpenService` round trip per candidate on a host with
/// hundreds of unrelated services.
#[derive(Default)]
pub(in crate::backend::scm) struct ServiceListing {
    /// Every service whose `Parameters` were read, by name.
    entries: Vec<(String, ScanEntry<ScmSnapshot>)>,
    /// The ids SCM has marked for deletion. The registry does not say whether such a service still runs, and so whether
    /// it gives way to a task ([`which`]).
    marked: Vec<Id>,
    /// The services that could not be read.
    unreadable: Vec<Unreadable>,
    /// What the pass did not reach.
    incomplete: Option<Installed>,
}

impl ServiceListing {
    fn read() -> Self {
        let mut listing = Self::default();
        listing.incomplete = registry::scan_services(|name, services| listing.add(name, services));
        listing
    }

    /// Adds the service `name`, read below `services`. A service that is marked for deletion is not read further: only
    /// an id is looked at for the mark, since a name that is none has no task and no verb.
    ///
    /// A read that fails for one unrelated service (e.g. a driver whose `Parameters` key carries a restrictive ACL) must
    /// not take `list` down for every other daemon. It leaves us unable to tell whether `name` carries goetia's marker at
    /// all, so it is neither omitted nor claimed.
    fn add(&mut self, name: String, services: &ServicesRoot<'_>) {
        if let Ok(id) = Id::try_from(name.as_str()) {
            match registry::read_marked_in(services, &name) {
                Ok(RegistryReadOutcome::Read(true)) => return self.marked.push(id),
                Ok(RegistryReadOutcome::Read(false)) => {}
                // Gone since the pass listed it: not there to list.
                Ok(RegistryReadOutcome::ServiceGone) => return,
                Err(e) => return self.unreadable.push(unreadable_parts(name, e)),
            }
        }
        match registry::read_parameters_in(services, &name) {
            // As above. A `Parameters` key not found, marked deleted or gone mid-read reaches this only if the service
            // key is gone too.
            Ok(RegistryReadOutcome::ServiceGone) => {}
            Ok(RegistryReadOutcome::Read(params)) => {
                let entry = ScanEntry::of(&name, read_marker(params, None), ScmSnapshot::new);
                self.entries.push((name, entry));
            }
            Err(e) => self.unreadable.push(unreadable_parts(name, e)),
        }
    }
}

/// The service half of every verb: what the Windows backend does for an id the SCM holds.
impl Scm {
    /// The install lock of a daemon that runs under the shim host, taken as [`hosted_scope`] orders it, with the
    /// password asked by `ask`. Refuses a manager with no provider ([`Error::NoShimProvider`]) before the lock. The
    /// refusals [`hosted_scope`] runs, for every install, up to date or not, are a `logs:` of `spec` in goetia's logs
    /// folder ([`default_log::refuse_logs_in_folder`]) and one others can change the path of or whose folder is
    /// missing ([`check_log`], which `daemon` serves with the account the daemon runs as, and `account` names as the
    /// definition spells it; `daemon` is called only for a `logs:`, and is a lookup that changes nothing). Its
    /// `provide` step sweeps the files nothing references (by the provider, in a folder that exists and passes the
    /// folder check: see [`sweep_folder`]), then has the host provided and checks it: the provider must return
    /// `rendered`, the host the definition registers (the flow's render, from the provider's `preview`: a sibling shim
    /// upgraded while the install waited on the lock would otherwise register a file that was never placed), an
    /// absolute path that passes the folder check (which walks it and its ancestors), to a file carrying this
    /// library's marker. Both verdicts, on `logs:` and on the host, are of the moment they are made: a write that asks
    /// for a password under the lock does not repeat them, since only an account they trust could change what they
    /// judged, as it could after the install.
    ///
    /// A sweep that cannot read what is referenced or cannot delete a file does not fail the
    /// install: the file is not what the install needs, and the next sweep finds it. The install flow has rendered the
    /// definition already, so every refusal `render_for_install` can make (the previewed host's path, an account,
    /// `restart: always`) has come before the lock is taken or the provider writes. `protocol: native` has no host, so
    /// nothing is held or checked: its preconditions are `apply`'s, before any write.
    fn begin_hosted_install(
        &self,
        spec: &DaemonSpec,
        account: &str,
        daemon: impl Fn() -> Result<DaemonAccount>,
        ask: impl FnOnce() -> Result<()>,
        rendered: HostCommand,
    ) -> Result<InstallLock> {
        let shim = self.provider()?;
        let program_data = program_data()?;
        let common = spec.common();
        hosted_scope(
            InstallLock::acquire,
            || make_folders(&program_data),
            || {
                default_log::refuse_logs_in_folder(&program_data, &common.id, common.logs.as_deref())?;
                match common.logs.as_deref() {
                    Some(logs) => check_log(&common.id, logs, daemon()?.sid(), account),
                    None => Ok(()),
                }
            },
            ask,
            || {
                self.sweep_before_install(shim);
                let provided = confirm_provided(rendered, shim.provide(&self.folders)?)?;
                require_absolute(&provided.exe)?;
                refuse_host_link(&provided.exe)?;
                self.folders.check(&provided.exe)?;
                marker::verify(&provided.exe)
            },
        )
    }

    fn service_render(&self, spec: &DaemonSpec) -> Result<ScmRegistration> {
        let identity = identity::resolve(&spec.common().user)?;
        service_registration(spec, || {
            generate::registration(spec, &identity, &|| self.provider()?.preview())
        })
    }

    /// Keeps the host command a `protocol: plain` service is installed with, so that a host another
    /// provider (a moved folder, another goetia version, a standalone host) put there is the same
    /// spec, and no provider is consulted. `protocol: native` has no host, so its snapshot's config is
    /// never read.
    fn service_regenerate(&self, spec: &DaemonSpec, snapshot: &ScmSnapshot) -> Result<ScmRegistration> {
        let identity = identity::resolve(&spec.common().user)?;
        service_registration(spec, || {
            generate::registration(spec, &identity, &|| {
                let config = snapshot.config().map_err(|e| Error::InstalledUnreadable {
                    id: snapshot.id().as_str().to_string(),
                    source: Box::new(e),
                })?;
                let (exe, args) = split_command_line(&config.executable_path.to_string_lossy());
                Ok(HostCommand { exe, args })
            })
        })
    }

    /// The host is previewed once, for the check and the registration alike.
    fn service_render_for_install(&self, spec: &DaemonSpec) -> Result<ScmRegistration> {
        let identity = identity::resolve(&spec.common().user)?;
        service_registration(spec, || {
            generate::install_registration(spec, &identity, &|| self.provider()?.preview())
        })
    }

    /// SCM has no drop-in mechanism: everything goetia writes lives under the service's own key.
    fn service_installed(&self, snapshot: &ScmSnapshot) -> Result<InstalledDefinition<ScmRegistration>> {
        let id = snapshot.id();
        let config = snapshot.config()?;
        let mut definition = read_live_registration(
            config,
            snapshot.service()?,
            id.as_str(),
            &snapshot.parameters,
            reads_preshutdown(snapshot),
        )?;
        // A blob that does not decode has no account to compare.
        if let Ok(blob) = snapshot.blob() {
            definition.account = shown_account(
                id,
                definition.account,
                &blob.spec.common().user,
                identity::resolve,
                |name, written| identity::service_account_sid(Some(name), written),
            )?;
        }
        Ok(InstalledDefinition {
            definition,
            external: ExternalConfig::Absent,
            warning: None,
        })
    }

    fn service_write(
        &self,
        spec: &DaemonSpec,
        definition: &ScmRegistration,
        snapshot: Option<&ScmSnapshot>,
        logon: Logon,
    ) -> Result<WriteOutcome> {
        apply(spec, definition, snapshot, logon)?;
        Ok(WriteOutcome::Done)
    }

    fn service_live_status(&self, snapshot: &ScmSnapshot) -> Result<Status> {
        let id = snapshot.id();
        let enabled = snapshot.config()?.start_type == ServiceStartType::AutoStart;
        let (state, pid) = query_live(snapshot.service()?, id.as_str())?;
        Ok(Status::Service(DaemonStatus { state, pid, enabled }))
    }

    /// Under [`RunInFlight::Stop`], a service that runs a shim, or that may (see [`plan_uninstall`]), takes the
    /// install lock first and keeps it to the end, so that no install places or sweeps a file between the stop and the
    /// sweep. If the service's host is a shim file by name, its process is held after the service is
    /// disabled, before the stop or the wait for one under way (see [`uninstall_locked`]), and once
    /// the service is stopped and deleted the uninstall waits for that process and sweeps the folders
    /// the files can be in: see [`Scm::finish_uninstall`]. Anything else is [`uninstall_locked`] alone.
    ///
    /// Under [`RunInFlight::Leave`] the lock is not taken before the delete: another `uninstall` may hold it while it
    /// waits for the very run that called this one. A service that had stopped takes it for the sweep alone. One whose
    /// run is left takes none and sweeps nothing: that run uses the file.
    fn service_uninstall(&self, snapshot: ScmSnapshot, in_flight: RunInFlight) -> Result<()> {
        // An install of the id that this waits for stands if it changed the daemon's kind, as if it had run after.
        let plan = plan_uninstall(snapshot.blob(), in_flight, InstallLock::acquire, || {
            snapshot
                .config()
                .map(|config| config.executable_path.to_string_lossy().into_owned())
        })?;
        let hold = plan.hold();
        let UninstallPlan { lock, answer, host } = plan;
        // `uninstall_locked` opens its own handles, and its delete needs this one closed: an open
        // handle leaves the service only marked for deletion.
        let id = snapshot.into_id();
        let uninstalled = self.service_remove(&id, &answer, hold, in_flight)?;
        self.after_uninstall(&id, uninstalled, host, lock)
    }

    /// The service stopped and deleted, with its process held (`hold`) for the caller to wait for, or, where `in_flight`
    /// leaves its run, only deleted.
    fn service_remove(
        &self,
        id: &Id,
        answer: &ShimAnswer,
        hold: bool,
        in_flight: RunInFlight,
    ) -> Result<Uninstalled<Held>> {
        let scm = open_scm_for(id, "uninstall")
            .map_err(|e| uninstall_failed(id, in_flight, &UninstallFailure::Untouched, e))?;
        uninstall_locked(&scm, id, answer, hold, in_flight)
    }

    /// What an install that changes a service into a task removes first: the service, stopped and
    /// deleted, under the install lock the install already holds, with nothing swept and no process
    /// waited for (the install sweeps once the task exists: the new host may be the old one). The
    /// snapshot's own handle stays open until the install ends, so the record goes with it then.
    fn service_retire(&self, snapshot: &ScmSnapshot) -> Result<()> {
        // The lock is held by the caller: nothing is taken here.
        let plan = plan_uninstall(
            snapshot.blob(),
            RunInFlight::Stop,
            || Ok(()),
            || {
                snapshot
                    .config()
                    .map(|config| config.executable_path.to_string_lossy().into_owned())
            },
        )?;
        self.service_remove(snapshot.id(), &plan.answer, false, RunInFlight::Stop)
            .map(drop)
    }

    /// Under the lock, the sweep an `install` makes before it provides, which is how an `uninstall`
    /// that stopped short of its own sweep is retried: by running it again. A manager with no
    /// provider has nothing of its own to sweep, and takes no lock and reads nothing.
    fn service_uninstall_absent(&self) -> Result<()> {
        let Some(shim) = &self.shim else {
            return Ok(());
        };
        let _lock = InstallLock::acquire()?;
        shim.sweep(&referenced_hosts(&*self.tasks)?, &self.folders)
            .map_err(|failure| *failure.error)
    }

    fn service_enable(&self, snapshot: ScmSnapshot) -> Result<()> {
        let id = snapshot.id();
        let (_scm, service) = open_existing(id, "enable", ServiceAccess::CHANGE_CONFIG)?;
        set_start_type(&service, ServiceStartType::AutoStart).map_err(|e| Error::os(format!("enable `{id}`"), e))
    }

    fn service_disable(&self, snapshot: ScmSnapshot) -> Result<()> {
        let id = snapshot.id();
        let (_scm, service) = open_existing(id, "disable", ServiceAccess::CHANGE_CONFIG)?;
        set_start_type(&service, ServiceStartType::OnDemand).map_err(|e| Error::os(format!("disable `{id}`"), e))
    }

    fn service_start(&self, snapshot: ScmSnapshot, budget: Budget) -> Result<()> {
        // First, so the wait is counted from the verb's entry. What it bounds is the wait:
        // `start_via_notify` issues the start whatever is left of it.
        let deadline = budget.start();
        // A start that does not wait learns of no failure.
        let mark = budget
            .waits()
            .then(|| LogMark::of_service(snapshot.id().as_str(), snapshot.blob().ok(), program_data(), deadline));
        let answer = runs_a_shim(&snapshot);
        let runs = Runs::of(&snapshot);
        let id = snapshot.into_id();
        let mut actor = super::wait::SystemScmActor::open(id.as_str())
            .map_err(|e| Error::os(format!("open `{id}` to start it"), e))?;
        start_on(&mut actor, &id, budget, deadline, &answer).map_err(|failed| {
            // The log first: a look that takes long costs nobody the lines of it.
            let (failed, deadline) = match mark {
                Some(mark) => (with_log(failed, || mark.since(deadline)), deadline),
                // Of a start that does not wait. `Deadline::for_report` bounds the look alone.
                None => (failed, Budget::Unbounded.start()),
            };
            runs.diagnosed(failed, &answer, deadline, || self.logon_refused(&id))
        })
    }

    /// `super::wait::request_start_after_stop`: every
    /// `ERROR_SERVICE_ALREADY_RUNNING` is a refusal here, since a `type:
    /// simple` service reads `RUNNING` until its shim has taken the stop.
    fn service_request_start_after_stop(&self, snapshot: ScmSnapshot) -> Result<()> {
        let answer = runs_a_shim(&snapshot);
        let runs = Runs::of(&snapshot);
        let id = snapshot.into_id();
        let mut actor = super::wait::SystemScmActor::open(id.as_str())
            .map_err(|e| Error::os(format!("open `{id}` to start it"), e))?;
        start_after_stop_on(&mut actor, &id).map_err(|failed| {
            // `Deadline::for_report` bounds the look alone: the start does not wait.
            let deadline = Budget::Unbounded.start();
            runs.diagnosed(failed, &answer, deadline, || self.logon_refused(&id))
        })
    }

    /// With a wait, holds the service's process before the STOP, and once SCM reports the service
    /// stopped ends that process through its handle (the documentation of `SetServiceStatus` allows
    /// it after `SERVICE_STOPPED`) and waits, within the budget, for it to exit, so the file it
    /// runs is free when `stop` returns. A service whose shim recorded an incomplete stop (the daemon's
    /// tree may still be running) is a failed stop, once the process is ended; `uninstall` fails the
    /// same way, and leaves the service stopped, disabled and not deleted (see [`uninstall_stop_on`]).
    ///
    /// A process that cannot be held is not waited for. A `stop` that succeeds has no channel to
    /// say so; one that fails leads its error with it (see [`unwaited`]).
    ///
    /// The gap: if the held process crashes and Windows' recovery restarts the service before the
    /// STOP is sent, the STOP reaches the new process, which goetia does not hold. `stop` can then
    /// return while that process is still exiting, and an `uninstall` right after may leave the shim
    /// file for the next sweep.
    fn service_stop(&self, snapshot: ScmSnapshot, budget: Budget) -> Result<()> {
        // First, so the wait is counted from the verb's entry; `stop_via_notify` issues the stop
        // whatever is left of it.
        let deadline = budget.start();
        let answer = runs_a_shim(&snapshot);
        let id = snapshot.into_id();
        let mut actor = super::wait::SystemScmActor::open(id.as_str())
            .map_err(|e| Error::os(format!("open `{id}` to stop it"), e))?;
        stop_on(
            &mut actor,
            &id,
            budget,
            deadline,
            &answer,
            |deadline| hold_process(&id, "stop", deadline, &format!("`{id}` was NOT stopped")),
            |held, deadline| end_held(&id, held, deadline),
        )
    }

    /// See [`crate::backend::kill`] for how the process is chosen safely and what the kill returns on.
    /// Exit code `1` (`TerminateProcess`): SCM sees an unexpected exit and applies the recovery
    /// actions, as for a crash. For `protocol: plain` the process is `goetia-shim`, whose Job Object
    /// takes the daemon's tree with it.
    fn service_kill(&self, snapshot: ScmSnapshot) -> Result<()> {
        let id = snapshot.into_id();
        let (_scm, service) = open_existing(&id, "kill", ServiceAccess::QUERY_STATUS)?;
        let mut target = super::kill::SystemKillTarget::new(service, id.as_str().to_string());
        match kill_service(&mut target, id.as_str()).map_err(|e| kill_failed(id.as_str(), e))? {
            KillOutcome::Ended => Ok(()),
            KillOutcome::NotRunning => Err(Error::NotRunning {
                id: id.as_str().to_string(),
            }),
        }
    }
}

/// What the read of `spec`'s id is for: only a service's install sets aside a Task Scheduler that
/// cannot be read, since a machine whose Task Scheduler is unusable still installs a new service.
fn purpose_of(spec: &DaemonSpec) -> Purpose {
    match spec {
        DaemonSpec::Service(_) => Purpose::ServiceInstall,
        DaemonSpec::Task(_) => Purpose::Verb,
    }
}

impl Backend for Scm {
    type Definition = WindowsDefinition;
    type Snapshot = WindowsSnapshot;
    /// The install lock, which `protocol: plain` holds until its install ends: what places, repairs
    /// and deletes shim files, for this process and every other, takes it.
    type InstallScope = Option<InstallLock>;
    type Reservation = ();
    type Run = TaskRun;

    fn begin_install(
        &self,
        spec: &DaemonSpec,
        desired: &WindowsDefinition,
        writes: impl FnOnce() -> Result<bool>,
        _reservation: &mut (),
    ) -> Result<Option<InstallLock>> {
        // Ahead of the password and the lock, so that the wait holds up nothing; `write` looks again.
        let writes = marked::gate(&spec.common().id, writes)?;
        let host = match desired {
            // Takes no lock, so its write asks.
            WindowsDefinition::Service(_) if !generate::hosted(spec) => return Ok(None),
            WindowsDefinition::Service(desired) => HostCommand {
                exe: desired.executable.clone(),
                args: desired.arguments.clone(),
            },
            WindowsDefinition::Task(desired) => desired.host(),
        };
        let registered = registered_name(desired);
        let account = || daemon_account(desired, written_user(&spec.common().user));
        let ask = || self.ask_ahead(spec, desired, || writes.answer());
        self.begin_hosted_install(spec, &registered, account, ask, host)
            .map(Some)
    }

    /// SCM sends its requests through the OS, with no thread or file of ours to run out.
    fn reserve(&self, _steps: &[Step], _budget: Budget) -> Result<()> {
        Ok(())
    }

    fn render(&self, spec: &DaemonSpec) -> Result<WindowsDefinition> {
        match spec {
            DaemonSpec::Service(_) => self.service_render(spec).map(WindowsDefinition::Service),
            DaemonSpec::Task(_) => self.task_render(spec),
        }
    }

    fn regenerate(&self, spec: &DaemonSpec, snapshot: &WindowsSnapshot) -> Result<WindowsDefinition> {
        match snapshot {
            WindowsSnapshot::Service(snapshot) => {
                self.service_regenerate(spec, snapshot).map(WindowsDefinition::Service)
            }
            WindowsSnapshot::Task(snapshot) => self.task_regenerate(spec, snapshot),
        }
    }

    fn render_for_install(&self, spec: &DaemonSpec) -> Result<WindowsDefinition> {
        match spec {
            DaemonSpec::Service(_) => self.service_render_for_install(spec).map(WindowsDefinition::Service),
            DaemonSpec::Task(_) => self.task_render_for_install(spec),
        }
    }

    fn read(&self, id: &Id) -> Result<ReadOutcome<WindowsSnapshot>> {
        which(
            marked::look(id.as_str())?,
            |service, _| classify_service(id, service),
            || self.task_read(id),
            Purpose::Verb,
        )
    }

    /// A service's install reads what is at its id with Task Scheduler's failure to be read set
    /// aside: a machine whose Task Scheduler is unusable still installs a new service. For either kind, a service
    /// that is marked for deletion and stopped is not there.
    fn read_for_install(&self, spec: &DaemonSpec) -> Result<ReadOutcome<WindowsSnapshot>> {
        let id = &spec.common().id;
        let record = match marked::look(id.as_str())? {
            Record::Dead(_) => Record::Absent,
            record => record,
        };
        which(
            record,
            |service, marked| classify_service_for_install(id, service, marked),
            || self.task_read(id),
            purpose_of(spec),
        )
    }

    fn installed(&self, snapshot: &WindowsSnapshot) -> Result<InstalledDefinition<WindowsDefinition>> {
        match snapshot {
            WindowsSnapshot::Service(snapshot) => {
                self.service_installed(snapshot).map(|installed| InstalledDefinition {
                    definition: WindowsDefinition::Service(installed.definition),
                    external: installed.external,
                    warning: installed.warning,
                })
            }
            WindowsSnapshot::Task(snapshot) => self.task_installed(snapshot),
        }
    }

    fn write(
        &self,
        spec: &DaemonSpec,
        definition: &WindowsDefinition,
        _outcome: &Outcome,
        snapshot: Option<&WindowsSnapshot>,
        scope: &mut Option<InstallLock>,
        _reservation: &mut (),
    ) -> Result<WriteOutcome> {
        // Again: a service can be deleted while the install waits for the lock or a password. Not for a task, whose own
        // install deletes the service it replaces.
        if matches!(definition, WindowsDefinition::Service(_)) && !matches!(snapshot, Some(WindowsSnapshot::Service(_)))
        {
            // Asked: it waited, or the service went meanwhile, so `snapshot` may be old.
            if matches!(marked::gate(&spec.common().id, || Ok(true))?, marked::Writes::Asked(_)) {
                return Ok(WriteOutcome::Raced);
            }
        }
        // Before the write: a person may take a while to answer, and `snapshot` was read before.
        let Answer::Known(logon) = self.logon(spec, definition)? else {
            return Ok(WriteOutcome::Raced);
        };
        match (definition, snapshot) {
            (WindowsDefinition::Service(definition), None) => {
                // Before anything is registered: a task of the id that was uninstalled with `--no-stop` may still
                // have a run that holds its records.
                refuse_held_records_at(&spec.common().id)?;
                self.service_write(spec, definition, None, logon)
            }
            (WindowsDefinition::Service(definition), Some(WindowsSnapshot::Service(snapshot))) => {
                self.service_write(spec, definition, Some(snapshot), logon)
            }
            (WindowsDefinition::Service(definition), Some(WindowsSnapshot::Task(old))) => {
                self.retype_to_service(spec, definition, old, scope, logon)
            }
            (WindowsDefinition::Task(definition), None) => self.task_write(definition, None, &logon),
            (WindowsDefinition::Task(definition), Some(WindowsSnapshot::Task(snapshot))) => {
                self.task_write(definition, Some(snapshot), &logon)
            }
            (WindowsDefinition::Task(definition), Some(WindowsSnapshot::Service(old))) => {
                self.retype_to_task(definition, old, scope, &logon)
            }
        }
    }

    /// What the machine must hold for the account the definition registers ([`prepare`]; no password, for the daemon
    /// is not registered again), and what a write makes: a service's default log, if it runs the shim host, and what
    /// [`task_beside`] makes of a task's.
    fn ensure_beside(
        &self,
        spec: &DaemonSpec,
        definition: &WindowsDefinition,
        snapshot: &WindowsSnapshot,
        _scope: &mut Option<InstallLock>,
        _reservation: &mut (),
    ) -> Result<()> {
        let account = || daemon_account(definition, written_user(&spec.common().user));
        match (definition, snapshot) {
            (WindowsDefinition::Service(_), WindowsSnapshot::Service(_)) => {
                let account = account()?;
                prepare(&account, identity::Right::Service)?;
                make_default_log(spec, account.sid(), &[], default_log::Step::Narrow).map(drop)
            }
            (WindowsDefinition::Task(_), WindowsSnapshot::Task(installed)) => task_beside(installed, &account()?),
            (WindowsDefinition::Service(_), WindowsSnapshot::Task(_))
            | (WindowsDefinition::Task(_), WindowsSnapshot::Service(_)) => Ok(()),
        }
    }

    /// The install scope makes nothing besides the definition: the lock is released, and the folders an
    /// elevated install makes are shared by every daemon and are never taken back.
    fn standing(&self, _spec: &DaemonSpec, _definition: &WindowsDefinition) -> Standing {
        Standing::Yes
    }

    fn live_status(&self, snapshot: &WindowsSnapshot) -> Result<Status> {
        match snapshot {
            WindowsSnapshot::Service(snapshot) => self.service_live_status(snapshot),
            WindowsSnapshot::Task(snapshot) => self.task_live_status(snapshot),
        }
    }

    /// A task's run state is its listing and the liveness of what it lists, and nothing else, so that
    /// a part of its status that can fail cannot refuse a run.
    fn task_state(&self, snapshot: &WindowsSnapshot) -> Result<State> {
        match snapshot {
            WindowsSnapshot::Service(snapshot) => Ok(self.service_live_status(snapshot)?.common().state),
            WindowsSnapshot::Task(snapshot) => self.task_run_state(snapshot),
        }
    }

    fn scan(&self) -> Scan<WindowsSnapshot> {
        combined(ServiceListing::read(), self.tasks.names(), |id| self.read(id))
    }

    fn uninstall(&self, snapshot: WindowsSnapshot, in_flight: RunInFlight, _reservation: &mut ()) -> Result<()> {
        match snapshot {
            WindowsSnapshot::Service(snapshot) => {
                let (id, dead) = (snapshot.id().clone(), snapshot.dead);
                let service = self.service_uninstall(snapshot, in_flight);
                if !dead {
                    return service;
                }
                // A failure is told once the records' part returns, so that part must not wait: a wait has no limit.
                let records_held = if service.is_ok() { in_flight } else { RunInFlight::Leave };
                // Only now, as `service_uninstall` may hold the install lock, and this can wait for a run. And
                // whether or not that failed: a failure can last for as long as another program has the service open.
                let records = self.task_uninstall_absent(&id, in_flight, records_held, || match service {
                    // A second sweep of a `protocol: plain` service's folder. A `protocol: native` one sweeps nothing
                    // itself, and the task may have left its shim file.
                    Ok(()) => self.service_uninstall_absent(),
                    // A sweep that failed would fail again and be told twice. One not reached is the next `uninstall`'s.
                    Err(_) => Ok(()),
                });
                Error::both_all(service.err().into_iter().chain(records.err())).map_or(Ok(()), Err)
            }
            WindowsSnapshot::Task(snapshot) => self.task_uninstall(snapshot, in_flight),
        }
    }

    /// The id is in neither store. ([`Self::uninstall`] does the same for one at which it finds only a dead service,
    /// [`Record::Dead`], which was deleted before.) What is left of it is a task's run records, which a task's
    /// uninstall that could not remove them leaves (and a `--no-stop` one leaves while its run lives), and
    /// what a service's uninstall leaves to sweep. Under `Leave` the records a run still holds are left and
    /// nothing is waited for; everything else is as it is under `Stop`.
    fn uninstall_absent(&self, id: &Id, in_flight: RunInFlight) -> Result<()> {
        self.task_uninstall_absent(id, in_flight, in_flight, || self.service_uninstall_absent())
    }

    fn enable(&self, snapshot: WindowsSnapshot, _reservation: &mut ()) -> Result<EnableOutcome> {
        match snapshot {
            WindowsSnapshot::Service(snapshot) => self.service_enable(snapshot).map(|()| EnableOutcome::Done),
            WindowsSnapshot::Task(snapshot) => self.task_enable(&snapshot),
        }
    }

    fn disable(&self, snapshot: WindowsSnapshot) -> Result<EnableOutcome> {
        match snapshot {
            WindowsSnapshot::Service(snapshot) => self.service_disable(snapshot).map(|()| EnableOutcome::Done),
            WindowsSnapshot::Task(snapshot) => self.task_disable(&snapshot),
        }
    }

    fn start(&self, snapshot: WindowsSnapshot, budget: Budget, _reservation: &mut ()) -> Result<()> {
        match snapshot {
            WindowsSnapshot::Service(snapshot) => self.service_start(snapshot, budget),
            WindowsSnapshot::Task(snapshot) => self.task_start(snapshot.id()),
        }
    }

    /// A task's start does not depend on what its stop left listed: an ended run that is still listed
    /// does not stop Task Scheduler from accepting it (L2). A run still alive refuses it
    /// ([`Error::StillRunning`]), since Task Scheduler would accept the start and begin nothing.
    fn request_start_after_stop(&self, snapshot: WindowsSnapshot, _reservation: &mut ()) -> Result<()> {
        match snapshot {
            WindowsSnapshot::Service(snapshot) => self.service_request_start_after_stop(snapshot),
            WindowsSnapshot::Task(snapshot) => self.task_request_start_after_stop(snapshot.id()),
        }
    }

    fn stop(&self, snapshot: WindowsSnapshot, budget: Budget, _reservation: &mut ()) -> Result<()> {
        match snapshot {
            WindowsSnapshot::Service(snapshot) => self.service_stop(snapshot, budget),
            WindowsSnapshot::Task(snapshot) => self.task_stop(snapshot.id(), budget),
        }
    }

    fn kill(&self, snapshot: WindowsSnapshot, _reservation: &mut ()) -> Result<()> {
        match snapshot {
            WindowsSnapshot::Service(snapshot) => self.service_kill(snapshot),
            WindowsSnapshot::Task(snapshot) => self.task_kill(snapshot.id()),
        }
    }

    /// Starts the task and holds the run it began (see [`Scm::task_begin_run_with`]). A service is not
    /// a task: `run` has refused it before it gets here.
    fn begin_run(&self, snapshot: WindowsSnapshot, _reservation: &mut ()) -> Result<TaskRun> {
        match snapshot {
            WindowsSnapshot::Service(snapshot) => Err(Error::NotATask {
                id: snapshot.id().to_string(),
            }),
            WindowsSnapshot::Task(snapshot) => self.task_begin_run(snapshot),
        }
    }
}

/// The service registration `build` makes for the service `spec`: [`Scm::task_render`] and
/// [`Scm::task_render_for_install`] build a task's definition.
fn service_registration(
    spec: &DaemonSpec,
    build: impl FnOnce() -> Result<generate::WindowsDefinition>,
) -> Result<ScmRegistration> {
    debug_assert!(
        matches!(spec, DaemonSpec::Service(_)),
        "a task is not a service's registration"
    );
    match build()? {
        generate::WindowsDefinition::Service(registration) => Ok(registration),
        generate::WindowsDefinition::Task(_) => unreachable!("a service spec is built as a service"),
    }
}

/// The steps of a hosted install up to its scope, in the order that keeps the install lock free while a person types
/// a password: under the lock `acquire` takes, goetia's folders are made (`folders`) and the lock is let go; `refuse`
/// judges the spec against those folders; `ask` asks ahead for the password; the lock is taken again for the rest
/// of the install, the folders are made again (one removed or replaced since is made or refused), `refuse` judges
/// again (what it judges may have changed while a person typed), and `provide` readies the host. Returns that lock.
/// Folders are made under the lock: of two installs making them at once, one would refuse the other's.
fn hosted_scope<L>(
    acquire: impl Fn() -> Result<L>,
    folders: impl Fn() -> Result<()>,
    refuse: impl Fn() -> Result<()>,
    ask: impl FnOnce() -> Result<()>,
    provide: impl FnOnce() -> Result<()>,
) -> Result<L> {
    {
        let _lock = acquire()?;
        folders()?;
    }
    refuse()?;
    ask()?;
    let lock = acquire()?;
    folders()?;
    refuse()?;
    provide()?;
    Ok(lock)
}

/// Makes goetia's folders under `program_data` for a hosted install, which holds the install lock. Made here, by an
/// elevated process, for the shim to write in: it runs as the daemon's account and makes no folder. Always judged,
/// whatever the manager's folder check is: no caller guarantees them.
fn make_folders(program_data: &Path) -> Result<()> {
    let judge = FolderCheck::new(CheckPermissions::Enable);
    make_goetia_folders(program_data, |path| judge.judge(path))
}

/// `provided`, the host `provide` returned, when it is `rendered`, the host the registration names;
/// otherwise [`Error::ShimHostMismatch`], which does not say why (a changed host and a provider
/// whose `preview` and `provide` disagree look alike from here).
fn confirm_provided(rendered: HostCommand, provided: HostCommand) -> Result<HostCommand> {
    if provided == rendered {
        return Ok(provided);
    }
    Err(Error::ShimHostMismatch {
        rendered: Box::new(rendered),
        provided: Box::new(provided),
    })
}

/// The service `id`, opened to be classified, or `None` when SCM has none. Upstream of the marker, so a service that
/// will not open leaves `id` undetermined: neither absent nor goetia's.
fn open_to_classify(id: &str) -> Result<Option<Service>> {
    let scm = open_scm_to_classify(id)?;
    match scm.open_service(id, ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG) {
        Ok(service) => Ok(Some(service)),
        Err(e) if is_not_found(&e) => Ok(None),
        Err(e) => Err(service_undetermined(id, &format!("open service `{id}`"), e)),
    }
}

/// Whose the open `service` at `id` is, by its `Parameters`.
fn classify_service(id: &Id, service: Service) -> Result<ReadOutcome<ScmSnapshot>> {
    let parameters = held_service(id.as_str(), registry::read_parameters(id.as_str())?)?;
    Ok(read_marker(parameters, Some(service)).named(id, ScmSnapshot::new))
}

/// [`classify_service`] for an install, of a service that is not dead ([`Record::Dead`]). One of goetia's that is
/// `marked` for deletion and has not stopped is [`Error::MarkedForDeletion`]; a stranger's, or another daemon's, is
/// returned as read.
fn classify_service_for_install(id: &Id, service: Service, marked: bool) -> Result<ReadOutcome<ScmSnapshot>> {
    let read = classify_service(id, service)?;
    match &read {
        ReadOutcome::Marked(snapshot) if marked && snapshot.other_daemon().is_none() => Err(Error::MarkedForDeletion {
            id: id.to_string(),
            kept_by: RecordHolder::Service,
        }),
        _ => Ok(read),
    }
}

/// A registry read of a service SCM has open: SCM says the service exists, so a registry that finds
/// its key gone disagrees with SCM, and the read failed. The service is neither absent nor foreign.
fn held_service<T>(id: &str, read: RegistryReadOutcome<T>) -> Result<T> {
    match read {
        RegistryReadOutcome::Read(value) => Ok(value),
        RegistryReadOutcome::ServiceGone => Err(registry::missing_service_key(id)),
    }
}

/// What the `Parameters` of a service goetia could open say about its ownership. No marker is
/// foreign, with the stock remedy: nothing but deleting the orphan recovers it, since `protocol: native`
/// has no second proof of ownership.
fn read_marker(parameters: Parameters, service: Option<Service>) -> ReadOutcome<Unnamed<Opened>> {
    let blob = match generate::extract(&parameters.fields, &parameters.strays) {
        Ok(None) => return ReadOutcome::Foreign { recovery: None },
        Ok(Some(blob)) => Ok(blob),
        Err(e) => Err(Arc::new(e)),
    };
    ReadOutcome::Marked(Unnamed {
        blob,
        body: (parameters, service),
    })
}

// shim support ========================================================================================================

/// Read and decode the metadata blob for `id` directly from
/// `Services\<id>\Parameters`. The shim calls this: it knows only its service
/// name, not a `DaemonSpec` to hand to `render`, and must not pull in
/// `ServiceManager`'s effectful install path just to read one value.
///
/// A service that is gone is [`Error::NotInstalled`]. `Ok(None)` means no goetia `Marker` (none, or
/// another service's own), kept apart from `Err` so callers can tell it from an undecodable spec.
pub(crate) fn read_spec_blob(id: &str) -> Result<Option<Blob>> {
    match registry::read_parameters(id)? {
        RegistryReadOutcome::ServiceGone => Err(Error::NotInstalled { id: id.to_string() }),
        RegistryReadOutcome::Read(params) => generate::extract(&params.fields, &params.strays),
    }
}

/// The wait of `start` once SCM is open: a request alone without a budget to wait with, otherwise
/// [`start_via_notify`](super::wait::start_via_notify) in the vocabulary `answer` ([`runs_a_shim`])
/// gives it. A start SCM refuses because the account cannot log on is [`Error::ServiceLogonFailed`]. A service that
/// stopped before it ran, or whose start SCM tried and failed, is [`Error::NotStarted`] over what SCM says
/// ([`FailedStart`]). The caller looks for the cause of either ([`Runs::diagnosed`]).
pub(super) fn start_on<A: super::wait::ScmActor>(
    actor: &mut A,
    id: &Id,
    budget: Budget,
    deadline: Deadline,
    answer: &ShimAnswer,
) -> Result<()> {
    if !budget.waits() {
        // Request-only: `StartServiceW` and return, arming no wait at
        // all. `Ok(())` then means the request was accepted and nothing
        // more, per the trait doc comment.
        return super::wait::request_start(actor, id).map_err(|e| start_refused(id, e));
    }
    let unreadable = answer.blob_error.clone();
    let waited = super::wait::start_via_notify(actor, id, deadline, answer.kind).map_err(|e| {
        let failed = match carried_composite::<FailedStart>(&e) {
            Some(_) => Error::NotStarted {
                id: id.to_string(),
                account: StartAccount::Manager(Box::new(Error::RawOs { os: e })),
            },
            None => start_refused(id, e),
        };
        failed_start(id, failed, answer.kind, unreadable.clone())
    })?;
    match waited {
        Waited::Confirmed => Ok(()),
        Waited::Expired => Err(failed_start(
            id,
            budget::timed_out(id.as_str(), "running", budget),
            answer.kind,
            unreadable,
        )),
    }
}

/// `restart --timeout 0`'s start once SCM is open
/// ([`request_start_after_stop`](super::wait::request_start_after_stop)), refused as [`start_on`]'s is.
pub(super) fn start_after_stop_on<A: super::wait::ScmActor>(actor: &mut A, id: &Id) -> Result<()> {
    super::wait::request_start_after_stop(actor).map_err(|e| start_refused(id, e))
}

/// `e`, a failed start of `id`, as goetia's error.
fn start_refused(id: &Id, e: std::io::Error) -> Error {
    match e.raw_os_error() {
        Some(code) if code == ERROR_SERVICE_LOGON_FAILED as i32 => Error::ServiceLogonFailed {
            service: id.to_string(),
            source: Box::new(e),
        },
        _ => Error::os(format!("start `{id}`"), e),
    }
}

/// The stop of `stop` once SCM is open: the STOP alone without a budget to wait with, otherwise the
/// STOP and the wait for the service and the process behind it, in the vocabulary `answer`
/// ([`runs_a_shim`]) gives it. `hold` takes hold of the service's process, `end` ends it (see
/// [`end_held`]).
pub(super) fn stop_on<A: super::wait::ScmActor, P: HeldProcess>(
    actor: &mut A,
    id: &Id,
    budget: Budget,
    deadline: Deadline,
    answer: &ShimAnswer,
    hold: impl FnOnce(Deadline) -> Result<HoldOutcome<P>>,
    end: impl FnOnce(P, Deadline) -> std::result::Result<EndProcessOutcome<P>, ProcessWaitFailure>,
) -> Result<()> {
    if !budget.waits() {
        return super::wait::request_stop(actor, id).map_err(|e| Error::os(format!("stop `{id}`"), e));
    }
    // Before the STOP: SCM reports `STOPPED` before the process exits, and no pid after it. An
    // expired hold is sent the STOP all the same, and is not a stop: see `stop_and_await_exit`.
    let mut held = hold(deadline)?;
    let stopped = super::wait::stop_and_await_exit(actor, id, deadline, &mut held, answer.judges_stop_record(), end)
        .map_err(|e| Error::os(format!("stop `{id}`"), e))
        .and_then(|outcome| match outcome {
            StopAndAwaitExitOutcome::Stopped => Ok(()),
            // The STOP was sent and its effect is not confirmed, as when SCM does not answer in time.
            StopAndAwaitExitOutcome::ServiceExpired => Err(budget::timed_out(id.as_str(), "stopped", budget)),
            StopAndAwaitExitOutcome::Unconfirmed { pid } => Err(unconfirmed_stop(id, pid, budget)),
            StopAndAwaitExitOutcome::ProcessExpired {
                process,
                terminate_failed,
            } => Err(budget::process_timed_out(
                id.as_str(),
                process.pid(),
                budget,
                terminate_failed,
            )),
            StopAndAwaitExitOutcome::ProcessWaitFailed(failure) => {
                Err(process_wait_failed(id, format!("stop `{id}`"), failure))
            }
        });
    // A process that cannot be held is not waited for (see `stop_and_await_exit`), and a `stop`
    // that succeeds has no channel to say so: the reason leads the error of one that fails.
    stopped.map_err(|error| match held {
        HoldOutcome::Refused(reason) => unwaited(id, reason, error),
        _ => error,
    })
}

/// `failed`, a `start` that did not succeed (a failed wait or a timeout). When the blob was unreadable
/// the start was judged without it, as `kind` says, and the error says why: neither is what a service
/// whose blob reads would have been told.
fn failed_start(id: &Id, failed: Error, kind: ShimKind, unreadable: Option<Arc<Error>>) -> Error {
    match unreadable {
        None => failed,
        Some(blob) => Error::StartJudgedWithoutBlob {
            id: id.to_string(),
            judged_as: match kind {
                ShimKind::Shim => Protocol::Plain,
                ShimKind::NotShim | ShimKind::Unknown => Protocol::Native,
            },
            blob,
            source: Box::new(failed),
        },
    }
}

/// Read back everything `ScmRegistration`'s `Display` text needs from the service actually
/// installed at `name`, for the `on_disk` side of `decide`'s comparison —
/// SCM's "artifact" for diffing, since there is no file (see the
/// crate-level design notes on this).
fn read_live_registration(
    cfg: &ServiceConfig,
    service: &Service,
    name: &str,
    live_params: &Parameters,
    reads_preshutdown: bool,
) -> Result<ScmRegistration> {
    let cmdline = cfg.executable_path.to_string_lossy().into_owned();
    let (executable, arguments) = split_command_line(&cmdline);
    let account = registered_account(cfg);
    let failure_actions = read_failure_actions(service, name)?;
    let preshutdown = if reads_preshutdown {
        Some(read_preshutdown(service, name)?)
    } else {
        None
    };
    let environment = held_service(name, registry::read_environment(name)?)?;

    Ok(ScmRegistration {
        name: name.to_string(),
        display_name: cfg.display_name.to_string_lossy().into_owned(),
        executable,
        arguments,
        account,
        failure_actions,
        preshutdown,
        environment,
        parameters: live_params.fields.clone(),
        stray_parameters: live_params.strays.clone(),
    })
}

/// The account the installed definition of service `id` shows for `live`, the one SCM names. SCM stores `HOST\name` as
/// `.\name`, so another text need not be another account: `live` and `user`, the blob's, are compared by SID
/// ([`compared`](identity::compared), by `lookup`) when their texts differ in more than ASCII case, which Windows
/// ignores in a name. `resolve` gives the name of the blob's account ([`identity::resolve`]).
/// - The same account shows as the blob spells it.
/// - Another account shows by SCM's name, and one that no longer exists by that name marked so.
/// - An account whose lookup failed otherwise is an error: whether it is the blob's is not known.
///
/// A blob's `user.id` that names no account has no spelling, so `live` stays; regenerating the definition reports it.
fn shown_account(
    id: &Id,
    live: Option<String>,
    user: &User,
    resolve: impl FnOnce(&User) -> Result<Identity>,
    lookup: impl Fn(&str, Option<identity::Written<'_>>) -> Result<Sid>,
) -> Result<Option<String>> {
    let unchecked = |e| Error::Step {
        what: format!("could not check the account the service `{id}` is registered for"),
        hints: Vec::new(),
        source: Box::new(e),
    };
    let Some(identity) = identity::known_account(resolve(user)).map_err(unchecked)? else {
        return Ok(live);
    };
    let spelled = generate::spelled_account(user, &identity);
    let (registered, named) = (account_text(&live), account_text(&spelled));
    if registered.eq_ignore_ascii_case(named) {
        return Ok(spelled);
    }
    let found = identity::compared(registered, named, written_user(user), lookup).map_err(unchecked)?;
    Ok(match found {
        identity::AccountMatch::Same => spelled,
        identity::AccountMatch::Other(_) => live,
        identity::AccountMatch::Missing => Some(identity::unmapped(registered)),
    })
}

/// The name of a definition's account ([`ScmRegistration::account`]).
fn account_text(account: &Option<String>) -> &str {
    account.as_deref().unwrap_or("LocalSystem")
}

/// The account `cfg` says a service runs as, by the name SCM stores, a built-in's canonicalised: `None` is LocalSystem.
fn registered_account(cfg: &ServiceConfig) -> Option<String> {
    cfg.account_name
        .as_ref()
        .map(|a| a.to_string_lossy().into_owned())
        // A live LocalSystem account is written back as a spelling of it, not `None` (ChangeServiceConfigW reads
        // NULL as "unchanged"), canonicalised through `generate::registration`'s table so it never reads as a
        // phantom diff.
        .and_then(|a| generate::canonical_account(&a))
}

/// The SID of the account the service `cfg` describes is registered as. `None` when no account has that
/// name (a deleted account): nothing runs as it, so there is no one to name. Any other failure is an error.
fn registered_account_sid(cfg: &ServiceConfig) -> Result<Option<Sid>> {
    identity::known_account(identity::service_account_sid(registered_account(cfg).as_deref(), None))
}

/// The SID of the account service `id` is configured for now. An account that does not exist is an error that says so.
fn configured_account_sid(id: &Id) -> Result<Sid> {
    let (_scm, service) = open_existing(id, "read the account of", ServiceAccess::QUERY_CONFIG)?;
    let cfg = service
        .query_config()
        .map_err(|e| to_error(&format!("query configuration for `{id}`"), e))?;
    identity::service_account_sid(registered_account(&cfg).as_deref(), None)
}

fn read_failure_actions(service: &Service, name: &str) -> Result<Option<GenFailureActions>> {
    let on_non_crash_failures = service
        .get_failure_actions_on_non_crash_failures()
        .map_err(|e| to_error(&format!("query failure-actions flag for `{name}`"), e))?;
    let raw = service
        .get_failure_actions()
        .map_err(|e| to_error(&format!("query failure actions for `{name}`"), e))?;

    let restart_delay = raw.actions.iter().flatten().find_map(|a| match a.action_type {
        ServiceActionType::Restart => Some(a.delay),
        _ => None,
    });

    Ok(restart_delay.map(|delay| GenFailureActions {
        delay,
        reset_period: match raw.reset_period {
            ServiceFailureResetPeriod::After(d) => d,
            // `GenFailureActions::reset_period` has no "never resets"
            // variant (Goetia itself never writes one — see
            // `generate::FAILURE_RESET_PERIOD`), so a hand-edited `Never`
            // reset period is represented as a value nothing Goetia writes
            // would ever produce, which is exactly what a diff against it
            // needs: visibly different, never accidentally "up to date".
            ServiceFailureResetPeriod::Never => std::time::Duration::from_secs(u32::MAX as u64),
        },
        on_non_crash_failures,
    }))
}

/// The time Windows waits for `service` to stop at a system shutdown (`SERVICE_CONFIG_PRESHUTDOWN_INFO`), which a
/// service that never set one reads as [`generate::DEFAULT_PRESHUTDOWN`]. `windows-service` has a setter and no getter.
fn read_preshutdown(service: &Service, name: &str) -> Result<Duration> {
    let mut info = SERVICE_PRESHUTDOWN_INFO {
        dwPreshutdownTimeout: 0,
    };
    let mut needed = 0;
    // SAFETY: `service` is a live handle with `SERVICE_QUERY_CONFIG`; the buffer is a `SERVICE_PRESHUTDOWN_INFO`,
    // which is what this info level fills, and its size is passed; `needed` is a valid out-parameter.
    let read = unsafe {
        QueryServiceConfig2W(
            service.raw_handle(),
            SERVICE_CONFIG_PRESHUTDOWN_INFO,
            (&raw mut info).cast::<u8>(),
            size_of::<SERVICE_PRESHUTDOWN_INFO>() as u32,
            &mut needed,
        )
    };
    if read == 0 {
        return Err(Error::os(
            format!("query the pre-shutdown time of `{name}`"),
            std::io::Error::last_os_error(),
        ));
    }
    Ok(Duration::from_millis(u64::from(info.dwPreshutdownTimeout)))
}

/// `windows-service`'s `ServiceConfig::executable_path` is the raw
/// `lpBinaryPathName` string, unparsed — SCM stores `executable`+`arguments`
/// pre-joined into one command line (see `generate.rs`'s own doc comment on
/// why `ScmRegistration` keeps them separate). Splits it with the real
/// `CommandLineToArgvW`, the same authority `generate_tests.rs`'s
/// `windows_style_split` is checked against.
pub(in crate::backend::scm) fn split_command_line(cmdline: &str) -> (PathBuf, Vec<String>) {
    // A NUL ends the string for SCM and `CommandLineToArgvW` alike: what is split is what SCM runs.
    let wide = wide_null_cut(cmdline);
    // `CommandLineToArgvW` answers an empty string with the current executable, so an empty prefix is not passed to it.
    if wide[..wide.len() - 1]
        .iter()
        .all(|&unit| unit == u16::from(b' ') || unit == u16::from(b'\t'))
    {
        return (PathBuf::new(), Vec::new());
    }
    let mut argc: i32 = 0;
    // SAFETY: `wide` is a valid null-terminated UTF-16 string that outlives
    // this call; `argc` is a valid, aligned `i32` out-param.
    let argv = unsafe { CommandLineToArgvW(wide.as_ptr(), &mut argc) };
    if argv.is_null() {
        // Only reachable for a malformed command line SCM itself would never
        // have accepted — degrade to "no arguments" rather than panic in
        // discovery, which callers (`list`/`status`) need to keep working
        // for every other installed service.
        return (PathBuf::new(), Vec::new());
    }

    let mut result = Vec::with_capacity(argc.max(0) as usize);
    for idx in 0..argc as isize {
        // SAFETY: `argv` points to `argc` valid pointers to null-terminated
        // UTF-16 strings, per the documented `CommandLineToArgvW` contract.
        let ptr = unsafe { *argv.offset(idx) };
        // SAFETY: `ptr` is a valid null-terminated UTF-16 string.
        result.push(String::from_utf16_lossy(unsafe { units_until_nul(ptr) }));
    }
    // SAFETY: `argv` was allocated by `CommandLineToArgvW` and is freed
    // exactly once, after every element has already been copied out above.
    unsafe {
        LocalFree(argv as *mut core::ffi::c_void);
    }

    let mut it = result.into_iter();
    let executable = it.next().map(PathBuf::from).unwrap_or_default();
    (executable, it.collect())
}

// apply (write path) ==================================================================================================

/// The spec field the account comes from and its value as the user wrote it, for an error about the
/// account: `user.name` and the name, or `user.id` and the SID string. `None` for `user: root`, which
/// has no account, and for a numeric UID, which resolves to none.
fn written_user(user: &User) -> Option<identity::Written<'_>> {
    match user {
        User::Name(name) => Some(identity::Written::Name(name)),
        User::Id(AccountId::Sid(sid)) => Some(identity::Written::Sid(sid)),
        User::Root | User::Id(AccountId::Uid(_)) => None,
    }
}

/// Write `reg`, to log on as `logon`: the preconditions first ([`prepare`]), then the
/// service itself (create or update), then `Parameters`, `Environment` and the failure actions. A precondition
/// that fails fails the install before any service write, leaving no new service and an existing one unchanged, so
/// the next `install` retries as a create or an update, as systemd and launchd do. The daemon's default log
/// ([`make_default_log`]) is not a precondition: an update makes it for the new account before the configuration
/// changes, so that no start finds a shim that cannot open it, and a create makes it once the service exists,
/// before any start. An update that changes the account names the registered account and the new one before the
/// configuration changes, and the new one alone once it has landed, unless a start is in progress or this install
/// made the log under a live run ([`default_log::naming`]), so that a change that fails leaves the account the
/// service still runs as its log, and the next install corrects what a failure left. The names come from what
/// install knows (the snapshot's account, the new account), never from the file. A failure of the log after a
/// create leaves the new service, and the next `install` finds it up to date and makes the log
/// ([`Backend::ensure_beside`]). `Parameters` follows a create immediately, minimizing the window in which a crash
/// leaves a service with no marker; the order and the failure states are in [`writes_after_service`]. An update
/// restates the start type the service has, rather than resetting it; see `service_info`.
fn apply(spec: &DaemonSpec, reg: &ScmRegistration, installed: Option<&ScmSnapshot>, logon: Logon) -> Result<()> {
    let Logon { account, password } = logon;
    prepare(&account, identity::Right::Service)?;
    let mut before = None;
    let mut after = default_log::Step::Narrow;
    if let Some(installed) = installed {
        let config = installed.config()?;
        before = accounts_kept_before_change(generate::hosted(spec), account.sid(), || registered_account_sid(config))?;
        let step = if before.is_some() {
            default_log::Step::Widen
        } else {
            default_log::Step::Narrow
        };
        let change = make_default_log(spec, account.sid(), before.as_slice(), step)?;
        after = change.map_or(default_log::Step::Narrow, |change| change.step_after());
    }
    apply_gated(
        reg,
        &account,
        password,
        installed.is_none(),
        preshutdown_was_set(installed),
    )?;
    make_default_log(spec, account.sid(), before.as_slice(), after).map(drop)
}

/// Whether the pre-shutdown time of the installed service is read: only where goetia sets one, since a native
/// service's is its own and is no drift. A blob that does not decode is read, so that what the service has shows.
fn reads_preshutdown(snapshot: &ScmSnapshot) -> bool {
    snapshot
        .blob()
        .map_or(true, |blob| generate::sets_preshutdown(&blob.spec))
}

/// Whether the service an install replaces was one whose pre-shutdown time goetia set, so that a plain service
/// that becomes native has the value taken back ([`generate::preshutdown_to_write`]). A blob that does not decode
/// does not say so, and its value is left alone.
fn preshutdown_was_set(installed: Option<&ScmSnapshot>) -> bool {
    installed
        .and_then(|installed| installed.blob().ok())
        .is_some_and(|blob| generate::sets_preshutdown(&blob.spec))
}

/// The SID of the registered account of a service, which its default log names beside the `new` one until a change of
/// account lands: `registered` looks it up, only for a hosted service (`hosted`), whose log names it. `None` when the
/// two are one account, or nobody has the registered one.
fn accounts_kept_before_change(
    hosted: bool,
    new: &Sid,
    registered: impl FnOnce() -> Result<Option<Sid>>,
) -> Result<Option<Sid>> {
    if !hosted {
        return Ok(None);
    }
    Ok(registered()?.filter(|registered| registered != new))
}

/// What a daemon is registered to log on with ([`Scm::logon`]).
pub(in crate::backend::scm) struct Logon {
    /// The account it runs as, which its records and its default log name.
    account: DaemonAccount,
    /// A real user's password. `None` for any other account.
    password: Option<String>,
}

/// What the machine must hold before a daemon that runs as `account` is written, which a change of kind sees to before
/// it removes the old daemon: a real user's logon right, `right` (without it a service's start fails with error
/// 1069, and a task's first start starts nothing and raises nothing), and the `Goetia` event source, which the shim logs
/// to and only an elevated process can register.
fn prepare(account: &DaemonAccount, right: identity::Right) -> Result<()> {
    if let DaemonAccount::User(user) = account {
        identity::grant_logon_right(user, right)?;
    }
    registry::register_event_source()
}

/// The name `desired` spells its daemon's account by.
fn registered_name(desired: &WindowsDefinition) -> String {
    match desired {
        WindowsDefinition::Service(desired) => account_text(&desired.account).to_owned(),
        WindowsDefinition::Task(desired) => match desired.account() {
            TaskAccount::Service(name) | TaskAccount::User(name) => name,
        },
    }
}

/// The account `desired` registers its daemon to run as, found by lookup alone; `written` is how the spec names it.
fn daemon_account(desired: &WindowsDefinition, written: Option<identity::Written>) -> Result<DaemonAccount> {
    match desired {
        WindowsDefinition::Service(desired) => service_account(desired, written),
        WindowsDefinition::Task(desired) => task::task_account(&desired.account(), written),
    }
}

/// The account the service `reg` runs as, found by lookup alone (no service needed): what [`prepare`] grants rights
/// to and the check of its own `logs:` trusts.
///
/// A user is told apart by [`generate::account_needs_password`], not by whether `reg.account` is `Some`: a
/// built-in (`NT AUTHORITY\LocalService`) or virtual (`NT SERVICE\<id>`) account is `Some` and needs none, and
/// `LookupAccountNameW`, which [`identity::require_user_account`] goes through, does not resolve LocalSystem,
/// LocalService or NetworkService by those spellings.
fn service_account(reg: &ScmRegistration, written: Option<identity::Written>) -> Result<DaemonAccount> {
    match reg.account.as_deref() {
        Some(account) if generate::account_needs_password(Some(account)) => {
            identity::require_user_account(account, written).map(DaemonAccount::User)
        }
        account => identity::service_account_sid(account, written).map(DaemonAccount::Service),
    }
}

/// The default log of the service `spec` registers, for `account`, the one it logs on as, made or set to name it: the shim
/// opens it and never makes it ([`default_log`]). Only a service that runs the shim host has one. `kept` is the
/// account it names beside it, the one this install changes the service from, at `step` ([`default_log::naming`]),
/// by how far the service's run is ([`default_log::Run`]), which SCM is asked once: a shim holds its log from
/// before its first status report, and reopens by path one that was deleted. Call it once the service exists and
/// before it starts, or for the account an update is about to give a service that exists. The change it returns
/// says what the install's next step does with the file ([`default_log::LogChange::step_after`]); `None` for a
/// service with no default log.
fn make_default_log(
    spec: &DaemonSpec,
    account: &Sid,
    kept: &[Sid],
    step: default_log::Step,
) -> Result<Option<default_log::LogChange>> {
    if !generate::hosted(spec) {
        return Ok(None);
    }
    let id = &spec.common().id;
    let program_data = program_data()?;
    default_log::make(&program_data, id, step, service_run(id)?, kept, account).map(Some)
}

/// How far the run of the service `id` is, from the state SCM reports for it.
fn service_run(id: &Id) -> Result<default_log::Run> {
    let (_scm, service) = open_existing(id, "query", ServiceAccess::QUERY_STATUS)?;
    service
        .query_status()
        .map(|status| default_log::Run::of(status.current_state))
        .map_err(|e| to_error(&format!("query status for `{id}`"), e))
}

/// The service itself, written once [`prepare`] has seen to what it needs: `account` and `password` are what
/// it logs on with. `was_set` says that the service it replaces was a plain one, whose pre-shutdown time goetia set
/// ([`generate::preshutdown_to_write`]).
fn apply_gated(
    reg: &ScmRegistration,
    account: &DaemonAccount,
    password: Option<String>,
    create: bool,
    was_set: bool,
) -> Result<()> {
    let account = account.service_name(reg.account.as_deref());
    let service = if create {
        let scm = open_scm(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
        let info = service_info(reg, account, password, None);
        scm.create_service(&info, ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_CONFIG)
            .map_err(|e| to_error(&format!("create service `{}`", reg.name), e))?
    } else {
        let scm = open_scm(ServiceManagerAccess::CONNECT)?;
        let service = scm
            .open_service(&reg.name, ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_CONFIG)
            .map_err(|e| to_error(&format!("open service `{}` to update it", reg.name), e))?;
        let current_start_type = service
            .query_config()
            .map_err(|e| to_error(&format!("query configuration for `{}` to update it", reg.name), e))?
            .start_type;
        let info = service_info(reg, account, password, Some(current_start_type));
        service
            .change_config(&info)
            .map_err(|e| to_error(&format!("update service `{}`", reg.name), e))?;
        service
    };
    for write in writes_after_service(generate::preshutdown_to_write(reg.preshutdown, was_set), create) {
        match write {
            Write::Preshutdown(preshutdown) => service
                .set_preshutdown_timeout(preshutdown)
                .map_err(|e| to_error(&format!("set the pre-shutdown time of `{}`", reg.name), e))?,
            Write::Parameters => registry::write_parameters(&reg.name, &reg.parameters)?,
            Write::Environment => registry::write_environment(&reg.name, &reg.environment)?,
            Write::FailureActions => apply_failure_actions(&reg.name, reg.failure_actions.as_ref())?,
        }
    }
    Ok(())
}

/// One write [`apply_gated`] makes once the service exists.
#[derive(Debug, PartialEq, Eq)]
enum Write {
    Preshutdown(Duration),
    Parameters,
    Environment,
    FailureActions,
}

/// The writes that follow the service's own create (`create`) or update, in order; the first that fails ends the
/// install, and nothing already written is undone. `Parameters` is the marker that says a service is goetia's, so a
/// failure leaves:
/// - on a create, `Parameters` first. If it is a later write that fails: a goetia service with its marker and the new
///   blob, lacking that write and those after it. Unless what it lacks is what a new service already has (for example
///   a plain service with `stop-action: kill`, no environment and no restart policy), in which case the next `install`
///   reads it as up to date, that `install` finds it equal to neither the wanted registration nor the one the blob
///   regenerates and answers `Conflict`, cleared by `--force`. If `Parameters` itself fails: the service as far as the
///   write got, which with no `Marker` is foreign (only deleting it recovers it, [`read_marker`]) and with the
///   `Marker` is goetia's: its blob decodes once `Spec` is written (`Schema` and `Version` are not read), and is
///   missing when the failure came before it. Without `Parameters` first, a failed
///   later write would leave a service that reads as foreign;
/// - on an update, the pre-shutdown time first: the old blob stays. If `change_config` changed nothing the
///   registration shows (only the `stop-action` changed), the next `install` finds the service equal to what the old
///   blob regenerates and updates again ([`generate::preshutdown_to_write`]); otherwise it answers `Conflict`, as after
///   any write that fails once `change_config` has changed the service.
fn writes_after_service(preshutdown: Option<Duration>, create: bool) -> Vec<Write> {
    let mut writes = Vec::with_capacity(4);
    let preshutdown = preshutdown.map(Write::Preshutdown);
    if create {
        writes.push(Write::Parameters);
        writes.extend(preshutdown);
    } else {
        writes.extend(preshutdown);
        writes.push(Write::Parameters);
    }
    writes.extend([Write::Environment, Write::FailureActions]);
    writes
}

/// `ServiceInfo` for `reg` run as `account`, for either `create_service` or `change_config`. `account` is the name SCM
/// is given ([`DaemonAccount::service_name`]), `None` for `LocalSystem`.
///
/// **`for_update` matters for `account`.** `windows-service`'s
/// `RawServiceInfo` passes `account_name: None` through as a null
/// `lpServiceStartName` for both APIs — but `CreateServiceW(NULL)` means
/// "run as `LocalSystem`" while `ChangeServiceConfigW(NULL)` means "leave
/// the account unchanged". `account: None` means "we want
/// `LocalSystem`" either way (see `generate::registration`'s own mapping),
/// so on the update path a desired `LocalSystem` must be spelled out as the
/// literal string, or a service whose spec changes from a real account back
/// to `user: root` would silently keep running as the old account.
///
/// **`current_start_type` matters for `start_type`.** `windows-service`'s
/// `change_config` always sends `dwStartType` as a real value, never
/// `SERVICE_NO_CHANGE` — so a create always uses `SERVICE_DEMAND_START`
/// (never `SERVICE_DISABLED`, which would block an explicit `start`, nor `SERVICE_AUTO_START`), but an update
/// must restate whatever is *already there* (`current_start_type`), or a
/// routine spec-driven `install` would silently reset a `SERVICE_AUTO_START`
/// `enable` had set. `enable`/`disable` themselves go through
/// `set_start_type`'s raw `SERVICE_NO_CHANGE` call instead of this function.
fn service_info(
    reg: &ScmRegistration,
    account: Option<&str>,
    password: Option<String>,
    current_start_type: Option<ServiceStartType>,
) -> ServiceInfo {
    let for_update = current_start_type.is_some();
    let account_name = match account {
        Some(a) => Some(OsString::from(a)),
        None if for_update => Some(OsString::from("LocalSystem")),
        None => None,
    };
    ServiceInfo {
        name: OsString::from(&reg.name),
        display_name: OsString::from(&reg.display_name),
        service_type: ServiceType::OWN_PROCESS,
        start_type: current_start_type.unwrap_or(ServiceStartType::OnDemand),
        error_control: ServiceErrorControl::Normal,
        executable_path: reg.executable.clone(),
        launch_arguments: reg.arguments.iter().map(OsString::from).collect(),
        dependencies: vec![],
        account_name,
        account_password: password.map(OsString::from),
    }
}

/// `windows-service`'s two failure-actions setters, applied together so a
/// spec change from `restart: on-failure`/`always` back to `restart: never`
/// actually clears whatever a previous install configured, rather than
/// leaving it in place.
/// Writes failure actions via `sc.exe failure`/`sc.exe failureflag`, not the
/// `ChangeServiceConfig2W(SERVICE_CONFIG_FAILURE_ACTIONS[_FLAG])` WinAPI
/// `windows-service`'s `Service::update_failure_actions`/
/// `set_failure_actions_on_non_crash_failures` wrap.
///
/// **Why not the WinAPI call.** `ChangeServiceConfig2W(SERVICE_CONFIG_FAILURE_ACTIONS)`
/// returned `ERROR_ACCESS_DENIED` from this process on GitHub Actions'
/// Windows runner even with `SeShutdownPrivilege` explicitly enabled via
/// `AdjustTokenPrivileges` beforehand — confirmed empirically.
/// `sc.exe` — a *separate* process, with its own freshly-derived token —
/// does not: `tests/marker_inertness/scm.rs`'s `scm_parameters_values_survive`
/// probe already calls `sc.exe failure` successfully on this same CI.
/// Shelling out here is the same choice the systemd/launchd backends make
/// for operations only their platform's own CLI tool reliably performs
/// (`systemctl daemon-reload`, `launchctl bootstrap`).
///
/// Read-only queries (`read_failure_actions`) are unaffected — only a
/// *write* can configure `SC_ACTION_REBOOT`, which is the operation the
/// privilege actually exists to gate, and stay on the WinAPI via
/// `windows-service`.
fn apply_failure_actions(name: &str, fa: Option<&GenFailureActions>) -> Result<()> {
    match fa {
        None => {
            run_sc(&["failureflag", name, "0"])?;
            run_sc(&["failure", name, "reset=", "0", "actions=", ""])?;
        }
        Some(fa) => {
            let reset = fa.reset_period.as_secs().to_string();
            let action = format!("restart/{}", fa.delay.as_millis());
            run_sc(&["failure", name, "reset=", &reset, "actions=", &action])?;
            // `SERVICE_CONFIG_FAILURE_ACTIONS_FLAG` — see
            // `GenFailureActions::on_non_crash_failures`'s doc comment for
            // why this must be set, not merely the actions themselves.
            run_sc(&["failureflag", name, if fa.on_non_crash_failures { "1" } else { "0" }])?;
        }
    }
    Ok(())
}

fn run_sc(args: &[&str]) -> Result<()> {
    let output = std::process::Command::new("sc.exe")
        .args(args)
        .output()
        .map_err(|e| Error::spawn(format!("sc.exe {}", args.join(" ")), e))?;
    if output.status.success() {
        Ok(())
    } else {
        // `sc.exe` reports its errors on stdout.
        Err(Error::command(
            format!("sc.exe {}", args.join(" ")),
            output.status,
            &[output.stdout, output.stderr].concat(),
        ))
    }
}

// uninstall ===========================================================================================================

/// Disable the service, stop whatever runs (not under [`RunInFlight::Leave`], below), then delete it: `DeleteService` on
/// a running service only marks it, and the next `install` is refused until it stops ([`Error::MarkedForDeletion`]).
///
/// A disabled service is never started again: `StartService` fails with 1058, and a recovery restart
/// fails with event 7032 / `%%1058` and no `START_PENDING`. Measured: a restart queued before the
/// disable, or after it, does not start (P21). A disable that lands before SCM's attempt prevents
/// it. One that lands while the attempt is in flight does not stop it: the attempt runs to
/// `RUNNING`, even for a disable 0.12-0.22 ms after the failure (1 of 8), and the status read right
/// after the disable returns shows `START_PENDING` or `RUNNING` (P23: the status told all 168
/// samples apart), which the settle loop waits out and stops. Once the start type is
/// `SERVICE_DISABLED`, the wait in [`super::wait::settle_and_stop`] sends STOP to a settled service. If
/// a start had already begun, the wait lets it finish and then stops it. The service is not marked
/// for deletion until then, so notifications work on it. With the wait actor closed and no other
/// handle open, SCM removes the record shortly after the delete, not necessarily before this returns,
/// so a call right after can still open it; an `install` of the id waits for it to go before it
/// registers anything ([`marked::gate`]). `Budget::Unbounded` throughout:
/// `uninstall` has no `--timeout`, and bounding the stop would turn a slow-stopping service into a
/// failed uninstall where today it succeeds.
///
/// The start type is not put back. A stop or a delete that fails leaves the service disabled. An
/// interrupted `uninstall` (Ctrl-C, a killed goetia) leaves it unchanged, disabled, or deleted,
/// depending on where it stopped. Re-running `uninstall` is the retry in every case. Putting it back could not be kept as a promise: it is not reached when the process
/// dies, and it would overwrite an `enable` or a second `uninstall` that ran in the meantime.
/// Recording the old type on the machine would be new standing state. The error names the previous
/// start type, when it could be read, and the command that sets it again.
///
/// A service that was already marked for deletion refuses the disable with
/// `ERROR_SERVICE_MARKED_FOR_DELETE` (1072). Then the delete is skipped and a stopped service is
/// success; the record goes with the last handle. A 1072 from the delete itself means the same, and
/// is success too. Measured: SCM answers both with 1072 for a marked service, running or stopped.
/// A service that is gone
/// (`ERROR_SERVICE_DOES_NOT_EXIST`, 1060) at any of the opens, the disable or the delete is success:
/// the record is removed, which is what `uninstall` is for. A second `uninstall` racing the first
/// can meet 1060 at the first open.
///
/// Under [`RunInFlight::Leave`] the service is deleted as it is once it is disabled ([`uninstall_run_on`]): no STOP, no
/// hold, no wait. If it has not stopped, SCM keeps the record, marked for deletion, until it does, and the disable
/// keeps a crash from restarting it (measured). One that was marked before is left as it was found.
///
/// With `hold`, the service's process is held once it is disabled: just before each STOP, once the
/// state has settled, or at once for a service already `STOP_PENDING`, with no STOP of ours. It is
/// handed back in [`Uninstalled::Deleted`] for the caller to wait for: SCM records `STOPPED`
/// before the process exits, and reports no pid after it. It may be running an older file than the
/// one registered (an `Update` it has not restarted into), which no read of the registry shows. A
/// process that cannot be held is none (see [`hold_if_possible`]). The service handle each hold
/// uses is closed before it returns, or the service could not be deleted.
fn uninstall_locked(
    scm: &WinServiceManager,
    id: &Id,
    answer: &ShimAnswer,
    hold: bool,
    in_flight: RunInFlight,
) -> Result<Uninstalled<Held>> {
    // Opened first and kept through the stop: no state change slips between the disable and the wait.
    let mut actor = match super::wait::SystemScmActor::open(id.as_str()) {
        Ok(actor) => actor,
        Err(e) if is_not_found_io(&e) => return Ok(Uninstalled::Left),
        Err(e) => {
            let refused = open_refused(
                "uninstall",
                &format!("service `{id}`"),
                &format!("open `{id}` before uninstall"),
                e,
            );
            return Err(uninstall_failed(id, in_flight, &UninstallFailure::Untouched, refused));
        }
    };

    let Some(found) = disable_before_delete(scm, id, in_flight)? else {
        return Ok(Uninstalled::Left);
    };

    // Taken here and not before the disable: a start in flight at the disable, or a recovery
    // restart, replaces the process, and a disabled service cannot be started again.
    let hold = hold.then_some(|| {
        let not_done = format!("`{id}`'s process could not be held to wait for its exit");
        hold_process(id, "uninstall", Budget::Unbounded.start(), &not_done)
    });
    let marked_now = || {
        registry::read_marked(id.as_str()).map(|read| match read {
            RegistryReadOutcome::Read(marked) => marked,
            // `actor` has the service open, so what is gone is the key of a deleted one.
            RegistryReadOutcome::ServiceGone => true,
        })
    };
    let uninstalled = uninstall_run_on(&mut actor, id, found, in_flight, |actor| {
        uninstall_stop_on(actor, id, answer, found, marked_now, hold, |held| {
            end_held(id, held, Budget::Unbounded.start())
        })
    })?;
    // Closed before the delete: an open handle would keep the record after it.
    drop(actor);
    let Undeleted::Disabled { previous } = found else {
        return Ok(uninstalled);
    };
    let not_deleted = uninstalled.not_deleted(previous);

    let service = match scm.open_service(id.as_str(), ServiceAccess::DELETE) {
        Ok(service) => service,
        Err(e) if is_not_found(&e) => return Ok(uninstalled),
        Err(e) => {
            let refused = open_refused(
                "uninstall",
                &format!("service `{id}`"),
                &format!("open `{id}` to delete it"),
                winapi_io(e),
            );
            return Err(uninstall_failed(id, in_flight, &not_deleted, refused));
        }
    };
    match service.delete() {
        Ok(()) => Ok(uninstalled),
        Err(e) if is_not_found(&e) || is_marked_for_delete(&e) => Ok(uninstalled),
        Err(e) => Err(uninstall_failed(
            id,
            in_flight,
            &not_deleted,
            to_error(&format!("delete service `{id}`"), e),
        )),
    }
}

/// The stop of an uninstall, over the actor it disabled the service through: the STOP, or the wait for
/// one under way, on notifications, with no bound (see [`uninstall_locked`]). A service not known not to
/// run a shim has its record judged, as `stop` judges it. `hold` takes hold of the service's process
/// before each STOP and once for a service already `STOP_PENDING`, and `None` holds nothing. A
/// `Some(hold)` must be unbounded: it never returns [`HoldOutcome::Expired`]. `end` ends a held process
/// whose stop was incomplete, as `stop` ends it.
///
/// A failure tells what the disable `found`, and whether the service is marked for deletion now (`marked_now`): the
/// program being stopped can delete its own service meanwhile (`uninstall --no-stop`). A mark that cannot be read is
/// taken for none.
///
/// The process held when the service is stopped, for the caller to wait for once it is deleted.
pub(super) fn uninstall_stop_on<A: super::wait::ScmActor, P>(
    actor: &mut A,
    id: &Id,
    answer: &ShimAnswer,
    found: Undeleted,
    marked_now: impl FnOnce() -> Result<bool>,
    mut hold: Option<impl FnMut() -> Result<HoldOutcome<P>>>,
    end: impl FnOnce(P) -> std::result::Result<EndProcessOutcome<P>, ProcessWaitFailure>,
) -> Result<HoldOutcome<P>> {
    // Taken again for each STOP the loop sends. A later hold that finds none, or is refused, keeps the earlier
    // process, which may not have exited yet.
    let mut process = HoldOutcome::NoProcess;
    let settled = super::wait::settle_and_stop(actor, Budget::Unbounded.start(), answer.judges_stop_record(), |_| {
        let Some(hold) = hold.as_mut() else {
            return Ok(());
        };
        match hold()? {
            HoldOutcome::Expired { .. } => unreachable!("an unbounded deadline never expires"),
            HoldOutcome::NoProcess => {}
            HoldOutcome::Refused(_) if matches!(process, HoldOutcome::Held(_)) => {}
            taken => process = taken,
        }
        Ok(())
    });
    let service = move || match found {
        Undeleted::Disabled { .. } if marked_now().unwrap_or(false) => Undeleted::MarkedSince,
        found => found,
    };
    // A failed hold is goetia's own doing, not the service's.
    let settled = match settled {
        Ok(waited) => Ok(waited),
        Err(SettleError::Other(e)) => Err(e),
        Err(SettleError::Hold { error, stop }) => {
            let state = UninstallFailure::HoldFailed {
                service: service(),
                stop,
            };
            return Err(uninstall_failed(id, RunInFlight::Stop, &state, error));
        }
    };
    // Ends the held shim process before the failure is reported.
    let settled = end_on_incomplete_stop(settled, &mut process, end);
    let settled = settled.map(|waited| match waited {
        Waited::Confirmed => {}
        Waited::Expired => unreachable!("an unbounded deadline never expires"),
    });
    match settled {
        Ok(()) => Ok(process),
        Err(e) => {
            // A stop the shim could not complete is a stopped service, which a re-run reads the same.
            let state = match carried_composite::<IncompleteStop>(&e) {
                Some(_) => UninstallFailure::DaemonMayRun(service()),
                None => UninstallFailure::Stop(service()),
            };
            Err(uninstall_failed(
                id,
                RunInFlight::Stop,
                &state,
                Error::os(format!("stop `{id}`"), e),
            ))
        }
    }
}

/// What an uninstall does with the run of the service `actor` watches, once the service is disabled, so that a
/// `STOPPED` stays one.
///
/// Under [`RunInFlight::Stop`] it is `stop`, whose result is the process held. Under [`RunInFlight::Leave`] nothing is
/// registered, sent or waited for: the state is read once, and in any state but `STOPPED` the run is left, whatever its
/// process is doing. A `STOPPED` one is not judged by its record: what an incomplete stop left running is left too.
///
/// A failure tells what the disable `found`.
pub(super) fn uninstall_run_on<A: super::wait::ScmActor, P>(
    actor: &mut A,
    id: &Id,
    found: Undeleted,
    in_flight: RunInFlight,
    stop: impl FnOnce(&mut A) -> Result<HoldOutcome<P>>,
) -> Result<Uninstalled<P>> {
    match in_flight {
        RunInFlight::Stop => stop(actor).map(|process| Uninstalled::Deleted { process }),
        RunInFlight::Leave => match actor.query_status() {
            Ok(status) if status.state == QueriedState::Stopped => Ok(Uninstalled::Deleted {
                process: HoldOutcome::NoProcess,
            }),
            Ok(_) => Ok(Uninstalled::Left),
            Err(e) => Err(uninstall_failed(
                id,
                in_flight,
                &UninstallFailure::RunLeft(found),
                Error::os(format!("query status for `{id}`"), e),
            )),
        },
    }
}

/// How far a successful [`uninstall_locked`] got.
#[derive(Debug)]
pub(super) enum Uninstalled<P> {
    /// The service had stopped and is deleted, or is about to be when a handle closes. Under [`RunInFlight::Stop`]
    /// nothing it ran still runs once the process SCM reported has exited. [`RunInFlight::Leave`] does not judge its
    /// record, so what an incomplete stop left may still run. `process` is what holding the process came to: never an
    /// expiry, since the hold has no bound.
    Deleted { process: HoldOutcome<P> },
    /// There is nothing to wait for or sweep: the service was already gone (1060), or its run was left
    /// ([`RunInFlight::Leave`]) and still uses its shim file, which the next sweep after the run removes.
    Left,
}

impl<P> Uninstalled<P> {
    /// The failure to delete the service this uninstall disabled and got this far with. `previous` is its start type
    /// before.
    pub(super) fn not_deleted(&self, previous: Option<ServiceStartType>) -> UninstallFailure {
        match self {
            Uninstalled::Deleted { .. } => UninstallFailure::Delete { previous },
            Uninstalled::Left => UninstallFailure::RunLeft(Undeleted::Disabled { previous }),
        }
    }
}

// A shim host ---------------------------------------------------------------------------------------------------------

/// What an uninstall settles before it opens SCM.
pub(super) struct UninstallPlan<'a, L> {
    pub(super) lock: SweepLock<'a, L>,
    pub(super) answer: ShimAnswer,
    /// What [`registered_shim`] read, for a service judged to run a shim.
    pub(super) host: Result<Option<PathBuf>>,
}

/// The install lock of an uninstall, which its sweep runs under.
pub(super) enum SweepLock<'a, L> {
    /// Held since before the stop, so that no install places or sweeps a file between the stop and the sweep.
    Held(L),
    /// Not held yet, for an uninstall that must not wait for it before the delete. This takes it.
    AtSweep(Box<dyn FnOnce() -> Result<L> + 'a>),
    /// Not taken: the service runs no shim, so nothing is swept.
    Unneeded,
}

impl<L> SweepLock<'_, L> {
    /// The lock for the sweep that follows, taken now unless it is held. `None` where none is needed.
    fn take(self) -> Result<Option<L>> {
        match self {
            SweepLock::Held(lock) => Ok(Some(lock)),
            SweepLock::AtSweep(acquire) => acquire().map(Some),
            SweepLock::Unneeded => Ok(None),
        }
    }
}

impl<L> UninstallPlan<'_, L> {
    /// Whether the service's process is held: only that of a host that is a shim file by name, the one
    /// file an uninstall sweeps. A host that could not be read is not "no shim", and holds nothing.
    pub(super) fn hold(&self) -> bool {
        matches!(self.host, Ok(Some(_)))
    }
}

/// Whether the service of `blob` may run a shim, so that its uninstall sweeps under the install lock: for a blob that is
/// `protocol: plain` and for one that will not decode, whatever the service's image says.
fn may_run_a_shim(blob: std::result::Result<&Blob, &Arc<Error>>) -> bool {
    blob.map_or(true, |blob| generate::hosted(&blob.spec))
}

/// Under [`RunInFlight::Stop`], `acquire` the lock if the blob says the service may run a shim, and only then read the
/// service's `image` for [`shim_answer`] and for the host: an install in progress is about to change what that
/// read finds, and it is cached for the rest of the uninstall.
///
/// Under [`RunInFlight::Leave`] no lock is taken here (see [`Scm::service_uninstall`]), so the host may be the one an
/// install in progress replaces. It only says whether there is a file to sweep and in which folder: what is swept is
/// decided under the lock.
pub(super) fn plan_uninstall<'a, L>(
    blob: std::result::Result<&Blob, &Arc<Error>>,
    in_flight: RunInFlight,
    acquire: impl FnOnce() -> Result<L> + 'a,
    image: impl Fn() -> Result<String>,
) -> Result<UninstallPlan<'a, L>> {
    let lock = match in_flight {
        _ if !may_run_a_shim(blob) => SweepLock::Unneeded,
        RunInFlight::Stop => SweepLock::Held(acquire()?),
        RunInFlight::Leave => SweepLock::AtSweep(Box::new(acquire)),
    };
    let answer = shim_answer(blob, || image().ok());
    debug_assert!(
        !matches!(lock, SweepLock::Unneeded) || !answer.judges_stop_record(),
        "a service judged to run a shim is swept under the lock"
    );
    let host = if answer.judges_stop_record() {
        registered_shim(image())
    } else {
        Ok(None)
    };
    Ok(UninstallPlan { lock, answer, host })
}

/// The host a service is registered with, from the `image` read of its configuration, when its file
/// name is that of a shim file placed by a provider (`goetia-shim-<hex>.exe`): the one case whose file
/// an uninstall may sweep. `None` for another host, and for a service that is gone, which refuses the
/// read as a matter of course (`uninstall_locked` still finishes it). Any other failure to
/// read the configuration is an error: the host is not known, which is not "no shim".
fn registered_shim(image: Result<String>) -> Result<Option<PathBuf>> {
    match image {
        Ok(image) => Ok(shim_host(&image)),
        Err(e) if is_gone(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// [`ShimKind`], with the error of the blob if it would not decode, so that no caller drops it.
pub(super) struct ShimAnswer {
    kind: ShimKind,
    blob_error: Option<Arc<Error>>,
}

impl ShimAnswer {
    /// Whether `stop` and `uninstall` judge the service's incomplete-stop record: for a shim and for
    /// an unknown answer, since a refusal to call a stop complete costs a re-run, and a tree left
    /// running costs a second copy beside it.
    fn judges_stop_record(&self) -> bool {
        self.kind != ShimKind::NotShim
    }
}

/// [`shim_answer`] over a snapshot's blob, reading the registered image only when the blob will not
/// decode. One answer for `start` and `stop`; an uninstall's is [`plan_uninstall`]'s.
fn runs_a_shim(snapshot: &ScmSnapshot) -> ShimAnswer {
    shim_answer(snapshot.blob(), || {
        snapshot
            .config()
            .ok()
            .map(|config| config.executable_path.to_string_lossy().into_owned())
    })
}

/// The blob's `protocol: plain` when it decodes: a `StandaloneShim` host is a shim whatever its file is
/// called. Otherwise the registered `image`'s file name: a shim host's name makes it a shim. Any other exe can be a `StandaloneShim`
/// host, so it leaves the answer [`Unknown`](ShimKind::Unknown), as an image that could not be read (`None`) does.
pub(super) fn shim_answer(
    blob: std::result::Result<&Blob, &Arc<Error>>,
    image: impl FnOnce() -> Option<String>,
) -> ShimAnswer {
    match blob {
        Ok(blob) => ShimAnswer {
            kind: if generate::hosted(&blob.spec) {
                ShimKind::Shim
            } else {
                ShimKind::NotShim
            },
            blob_error: None,
        },
        Err(error) => ShimAnswer {
            kind: match image() {
                Some(image) if shim_host(&image).is_some() => ShimKind::Shim,
                Some(_) | None => ShimKind::Unknown,
            },
            blob_error: Some(Arc::clone(error)),
        },
    }
}

/// The host the command line `image` starts, when its file name is that of a shim file placed by a
/// provider.
fn shim_host(image: &str) -> Option<PathBuf> {
    let (exe, _) = split_command_line(image);
    shim_exe(exe)
}

/// `exe` itself, when its file name is that of a shim file placed by a provider.
fn shim_exe(exe: PathBuf) -> Option<PathBuf> {
    let is_shim = exe.file_name()?.to_str().and_then(shim_file) == Some(ShimFile::Current);
    is_shim.then_some(exe)
}

/// Whether `error`, from reading a service's configuration, says the service is gone. SCM answers the read for a
/// service marked for deletion as for any other (measured).
fn is_gone(error: &Error) -> bool {
    matches!(error, Error::NotInstalled { .. }) || error.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32)
}

/// The process SCM reports for `id`, held before the service is stopped: SCM records `STOPPED`
/// before the process exits, and reports no pid after it. For an uninstall it may be running an
/// older file than the one registered (an `Update` it has not restarted into), which no read of the
/// registry shows. [`HoldOutcome::NoProcess`] when SCM reports none, and [`HoldOutcome::Refused`],
/// with why, when the process cannot be held (see [`hold_if_possible`]): the caller goes on, and
/// what that process runs stays referenced by its image until it exits. A failure to read SCM is an
/// error, led by `not_done`, what the caller did not do. The wait for SCM to let go of a pid whose
/// process is gone ends at `deadline`, and is [`HoldOutcome::Expired`]: a `stop` sends its STOP all
/// the same. A service gone since it was read has none. The service handle the hold used is closed
/// before this returns, or the service could not be deleted. `operation` is the verb the hold is
/// for, which [`open_existing`] names in a denial.
fn hold_process(id: &Id, operation: &str, deadline: Deadline, not_done: &str) -> Result<HoldOutcome<Held>> {
    let not_done = |e: Error| Error::Step {
        what: not_done.to_string(),
        hints: Vec::new(),
        source: Box::new(e),
    };
    let (_scm, service) = match open_existing(id, operation, ServiceAccess::QUERY_STATUS) {
        Ok(opened) => opened,
        Err(Error::NotInstalled { .. }) => return Ok(HoldOutcome::NoProcess),
        Err(e) => return Err(not_done(e)),
    };
    let mut target = super::kill::SystemKillTarget::new(service, id.as_str().to_string());
    hold_if_possible(&mut target, deadline).map_err(|e| not_done(hold_failed(id, e)))
}

/// The failure `e` to hold `id`'s process, as `hold_process` reports it: a [`Step`](Error::Step) around
/// the goetia error that `e` carries, with its class, or else an OS failure of the hold.
fn hold_failed(id: &Id, e: std::io::Error) -> Error {
    target_failed(format!("hold `{id}`'s process to wait for its exit"), e)
}

/// The end of a process held before `id`'s STOP, once SCM has confirmed `STOPPED`: [`end_process`]
/// over the real process. A wait with no end says on stderr why it is blocked.
///
/// The process is ended with exit code 1, which can reach it before the shim's own exit and replace
/// the code the shim ends itself with; SCM's record is unaffected.
fn end_held(
    id: &Id,
    held: Held,
    deadline: Deadline,
) -> std::result::Result<EndProcessOutcome<Held>, ProcessWaitFailure> {
    end_process(held, deadline, Held::terminate, |held, deadline, terminate_failed| {
        held.wait_for_exit(deadline, || {
            if deadline.at().is_none() {
                held.notice(id.as_str(), terminate_failed);
            }
        })
    })
}

/// The error of a wait for `id`'s process to exit that failed: `what` failed with the wait's own error,
/// its OS code intact. When goetia's attempt to end the process had failed too, the error leads with
/// that ([`Error::ProcessExitUnconfirmed`]).
fn process_wait_failed(id: &Id, what: String, failure: ProcessWaitFailure) -> Error {
    let ProcessWaitFailure {
        wait_failed,
        terminate_failed,
    } = failure;
    let error = Error::os(what, wait_failed);
    let Some(terminate_failed) = terminate_failed else {
        return error;
    };
    Error::ProcessExitUnconfirmed {
        id: id.to_string(),
        terminate_failed,
        source: Box::new(error),
    }
}

/// `error`, the failure of a `stop` whose process SCM vouched for and goetia could not hold, for
/// `reason`: led by what that left undone, with the class of `error`.
fn unwaited(id: &Id, reason: std::io::Error, error: Error) -> Error {
    Error::ProcessNotHeld {
        id: id.to_string(),
        hold_failed: reason,
        source: Box::new(error),
    }
}

/// The error of a `stop` whose hold expired and whose STOP was sent with nothing held: the
/// [`WaitTimeout`](Error::WaitTimeout) of a stop SCM did not confirm, led by what makes it so.
fn unconfirmed_stop(id: &Id, pid: u32, budget: Budget) -> Error {
    Error::Step {
        what: format!(
            "SCM still named process {pid}, which was gone, when the time ran out, so goetia cannot confirm that the \
             process of `{id}` exited"
        ),
        hints: Vec::new(),
        source: Box::new(budget::timed_out(id.as_str(), "stopped", budget)),
    }
}

impl Scm {
    /// The sweep an install makes before it provides its host: `shim`'s files that no service, task or
    /// process references. A reference read that fails, or a sweep that cannot delete a file, is not
    /// the install's failure: the file is not what the install needs, and the next sweep finds it.
    fn sweep_before_install(&self, shim: &dyn ShimProvider) {
        if let Ok(referenced) = referenced_hosts(&*self.tasks) {
            let _ = shim.sweep(&referenced, &self.folders);
        }
    }

    /// The folder of the provider, as an uninstall tells it: [`ProviderFolder::None`] without a
    /// provider or for one that sweeps no folder, its normalised `folder()`, and
    /// [`ProviderFolder::Unknown`] when that fails, which is not the absence of a provider: the
    /// failure comes with it, for the uninstall to report.
    fn provider_folder(&self) -> (ProviderFolder, Option<Error>) {
        let Some(shim) = &self.shim else {
            return (ProviderFolder::None, None);
        };
        match shim.folder() {
            Ok(Some(folder)) => (ProviderFolder::At(normalise(&folder)), None),
            Ok(None) => (ProviderFolder::None, None),
            Err(e) => (
                ProviderFolder::Unknown,
                Some(Error::Step {
                    what: "the folder of this program's shim provider could not be determined".to_string(),
                    hints: Vec::new(),
                    source: Box::new(e),
                }),
            ),
        }
    }

    /// What follows an `uninstall_locked` that succeeded: [`Self::finish_uninstall`] for a service it
    /// deleted whose host is a shim file or could not be read. A host that is not a shim file has
    /// nothing to wait for or sweep, and no cleanup to report, and neither has a service it left. `lock` is
    /// [`Self::finish_uninstall`]'s.
    fn after_uninstall<L>(
        &self,
        id: &Id,
        uninstalled: Uninstalled<Held>,
        host: Result<Option<PathBuf>>,
        lock: SweepLock<'_, L>,
    ) -> Result<()> {
        match (uninstalled, host.transpose()) {
            (Uninstalled::Deleted { process }, Some(host)) => self.finish_uninstall(id, host, process, lock),
            _ => Ok(()),
        }
    }

    /// What an uninstall does once `id` is stopped and deleted, for a service that runs a shim: ends
    /// the process that was held, as the documentation of `SetServiceStatus`
    /// allows once `SERVICE_STOPPED` is reported, and waits, with no bound, for it to exit (SCM
    /// recorded `STOPPED` before it exits, and a `stop` that waited has left none to hold), and for
    /// no other: a process it did not hold cannot be tied to the service it is uninstalling, and
    /// waiting for another service's stuck process would hold the install lock. With no process held
    /// ([`HoldOutcome::NoProcess`], e.g. the service was stopped before the uninstall could take hold of it),
    /// nothing is ended or waited for; a shim file a still-exiting shim runs is in use to the sweep below. Then sweeps the
    /// provider's folder and, when `host` was in the default folder and that is another, that one
    /// too (see [`second_folder`]): the service may have been installed by another goetia version or
    /// provider. A host in any other folder is not swept, since that folder is not goetia's.
    ///
    /// `host` is what [`registered_shim`] read: a shim file by name, the only file a provider places
    /// that is swept, and the only host whose process is held. A host that could not be read is not
    /// "no shim": nothing is held or swept, and the failure says why.
    ///
    /// A default folder that cannot be located skips the second folder, as it cannot be told from the
    /// host's, and is reported with whatever else fails: the wait and the provider's sweep go on.
    /// A provider's sweep that fails on the same lookup reports it too: twice in all.
    ///
    /// A provider whose `folder()` failed has no folder to name, and nothing is promised retried. The
    /// stock providers fail their sweep on the same cause, which is then reported once; for another
    /// provider it is told beside a failure of the cleanup, see [`finished_cleanup`].
    ///
    /// `lock` is taken right before the read of what references the files, unless it is held already. One that cannot be
    /// taken is a failure of the cleanup.
    ///
    /// A failure here leaves the service deleted, and says so, naming each file that remains and
    /// what removes it: see [`left_behind`]. A file kept because a service names it or a process
    /// runs it is in use, and is skipped without an error: the next sweep removes it once it is free.
    fn finish_uninstall<L>(
        &self,
        id: &Id,
        host: Result<PathBuf>,
        process: HoldOutcome<Held>,
        lock: SweepLock<'_, L>,
    ) -> Result<()> {
        let (host, unread) = match host {
            Ok(host) => (Some(normalise(&host)), None),
            Err(e) => (None, Some(e)),
        };
        let (provider, unknown) = self.provider_folder();
        // A second folder is the host's folder only when it is the default, and that is what its
        // sweep removes it by. The provider asks where the default folder is too, so a lookup that
        // fails can be reported twice. When it cannot be located the host's folder may be it, so it
        // is named, not swept, and nothing else is skipped.
        let mut failures: Vec<SweepFailure> = Vec::new();
        if let Some(unread) = unread {
            failures.push(
                Error::Step {
                    what: format!("`{id}`'s host could not be read, so no shim file of it was swept"),
                    hints: Vec::new(),
                    source: Box::new(unread),
                }
                .into(),
            );
        }
        let host_folder = host.as_deref().and_then(Path::parent);
        let (second, unswept) = match host_folder
            .map(|folder| second_folder(folder, provider.path(), || Ok(normalise(&folder_in(None)?))))
            .transpose()
        {
            Ok(second) => (second.flatten(), second.flatten()),
            Err(e) => {
                failures.push(e.into());
                (None, host_folder)
            }
        };
        let finish = |failures: Vec<SweepFailure>, provider_failed: bool| {
            finished_cleanup(id, &provider, unswept, unknown, provider_failed, failures)
        };
        match process {
            // `uninstall_locked` returned only after SCM recorded `STOPPED`, so the process may be
            // ended, through the handle held since before the stop, and waited for as `stop` waits
            // for it (see [`end_held`]), with no bound: the shim exits by itself after it reports
            // `STOPPED`, and the terminate is a backstop.
            HoldOutcome::Held(held) => match end_held(id, held, Budget::Unbounded.start()) {
                Ok(EndProcessOutcome::Exited) => {}
                Ok(EndProcessOutcome::Lingers { .. }) => unreachable!("an unbounded deadline never expires"),
                Err(failure) => {
                    failures
                        .push(process_wait_failed(id, format!("wait for `{id}`'s process to exit"), failure).into());
                    return finish(failures, false);
                }
            },
            HoldOutcome::NoProcess => {}
            // Not waited for, and said so: the file it runs stays until it exits, and the sweep below
            // keeps it by its image.
            HoldOutcome::Refused(reason) => {
                failures.push(Error::os(format!("hold `{id}`'s process to wait for its exit"), reason).into())
            }
            HoldOutcome::Expired { .. } => unreachable!("an unbounded deadline never expires"),
        }
        // Nothing is swept for a host that could not be read.
        if host.is_none() {
            return finish(failures, false);
        }
        let _lock = match lock.take() {
            Ok(lock) => lock,
            Err(e) => {
                failures.push(e.into());
                return finish(failures, false);
            }
        };
        // After the wait: what has exited no longer references its file.
        let referenced = match referenced_hosts(&*self.tasks) {
            Ok(referenced) => referenced,
            Err(e) => {
                failures.push(e.into());
                return finish(failures, false);
            }
        };
        let mut provider_failed = false;
        if let Some(shim) = &self.shim {
            let swept = shim.sweep(&referenced, &self.folders).err();
            provider_failed = swept.is_some();
            failures.extend(swept);
        }
        if let Some(folder) = second {
            // It is the default folder, by `second_folder`'s choice.
            failures.extend(sweep_folder(folder, &referenced, &self.folders, || Ok(folder.to_path_buf())).err());
        }
        finish(failures, provider_failed)
    }
}

/// The result of the cleanup of an uninstall that deleted `id`: `Ok` when every sweep succeeded, and
/// otherwise the failures, led by what remains (see [`left_behind`]). `unknown` is why the
/// provider's folder could not be named: it is no failure of its own, and is told as context of one
/// that is. Not when `provider_failed`, the provider's own sweep having failed: the stock providers
/// fail it on that same cause, which is then already among `failures`.
fn finished_cleanup(
    id: &Id,
    provider: &ProviderFolder,
    unswept: Option<&Path>,
    unknown: Option<Error>,
    provider_failed: bool,
    failures: Vec<SweepFailure>,
) -> Result<()> {
    SweepFailure::all(failures).map_or(Ok(()), |failure| {
        let files: Vec<PathBuf> = failure.not_deleted.iter().map(|file| normalise(file)).collect();
        let cause = match unknown.filter(|_| !provider_failed) {
            Some(unknown) => Box::new(Error::Both {
                first: failure.error,
                then: Box::new(unknown),
            }),
            None => failure.error,
        };
        let LeftBehind { text, hint } = left_behind(id, provider, unswept, &files);
        Err(Error::Step {
            what: text,
            hints: hint.into_iter().collect(),
            source: cause,
        })
    })
}

/// How a service stands that an uninstall has not deleted.
#[derive(Clone, Copy, Debug)]
pub(super) enum Undeleted {
    /// The uninstall disabled it. `previous` is its start type before, or `None` when reading it failed, which does not
    /// stop the uninstall.
    Disabled { previous: Option<ServiceStartType> },
    /// It was marked for deletion before (1072), so the uninstall neither disabled nor deleted it.
    MarkedBefore,
    /// The uninstall disabled it, and another program deleted it since: a start type cannot be set again.
    MarkedSince,
}

/// Read `id`'s start type, then set it to `SERVICE_DISABLED`. A service already marked for
/// deletion (1072) is [`Undeleted::MarkedBefore`] and one that is gone (1060) is `None`;
/// neither is an error. A start type that cannot be read is not an error either: only the message
/// that names it needs it, so it is left out.
fn disable_before_delete(scm: &WinServiceManager, id: &Id, in_flight: RunInFlight) -> Result<Option<Undeleted>> {
    let service = match scm.open_service(id.as_str(), ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_CONFIG) {
        Ok(service) => service,
        Err(e) if is_not_found(&e) => return Ok(None),
        Err(e) => {
            let refused = open_refused(
                "uninstall",
                &format!("service `{id}`"),
                &format!("open `{id}` to disable it"),
                winapi_io(e),
            );
            return Err(uninstall_failed(id, in_flight, &UninstallFailure::Untouched, refused));
        }
    };
    let previous = match service.query_config() {
        Ok(cfg) => Some(cfg.start_type),
        Err(e) if is_marked_for_delete(&e) => return Ok(Some(Undeleted::MarkedBefore)),
        Err(_) => None,
    };
    match set_start_type(&service, ServiceStartType::Disabled) {
        Ok(()) => Ok(Some(Undeleted::Disabled { previous })),
        Err(e) if is_marked_io(&e) => Ok(Some(Undeleted::MarkedBefore)),
        Err(e) if is_not_found_io(&e) => Ok(None),
        // `ChangeServiceConfigW` is not documented to leave the configuration as it was when it
        // fails, so this claims only that the delete did not happen.
        Err(e) => Err(uninstall_failed(
            id,
            in_flight,
            &UninstallFailure::DisableFailed,
            Error::os(format!("disable `{id}` before uninstall"), e),
        )),
    }
}

/// How a failed `uninstall` left the service, which decides what [`uninstall_failed`] may say.
pub(super) enum UninstallFailure {
    /// It failed before it changed anything: the service is as it was.
    Untouched,
    /// The disable that precedes the delete failed. Whether it changed the start type is unknown.
    DisableFailed,
    /// The stop itself failed. Its wait may already have sent a STOP before it failed.
    Stop(Undeleted),
    /// The delete failed. The service is stopped and disabled; `previous` is its start type before.
    Delete { previous: Option<ServiceStartType> },
    /// A run was left in flight ([`uninstall_run_on`]) and the delete failed, or the state that says whether there is one
    /// could not be read. No STOP was sent.
    RunLeft(Undeleted),
    /// goetia's own hold of the service's process failed (see [`uninstall_stop_on`]); the stop did not
    /// fail.
    HoldFailed { service: Undeleted, stop: StopSent },
    /// The service is stopped, and SCM recorded the code the shim uses for failing to end the daemon's
    /// process tree.
    DaemonMayRun(Undeleted),
}

/// The `uninstall` command for `id` under `in_flight`. A retry keeps the flag: without it, it would stop the run it was
/// asked to keep, or wait for the run that is its own caller.
fn uninstall_command(id: &Id, in_flight: RunInFlight) -> String {
    match in_flight {
        RunInFlight::Stop => format!("goetia daemon uninstall {id}"),
        RunInFlight::Leave => format!("goetia daemon uninstall --no-stop {id}"),
    }
}

/// An `uninstall` that failed with `cause`, led by what it left behind, with the retry or the remedy that applies to
/// that state as hints. None claims a state it is not in.
fn uninstall_failed(id: &Id, in_flight: RunInFlight, state: &UninstallFailure, cause: Error) -> Error {
    let again = || Hint::new(format!("Run `{}` again", uninstall_command(id, in_flight)));
    let kill = format!("If the service does not accept STOP, run `goetia daemon kill {id}`");
    let disabled = |previous| {
        let (was, restore) = previous_start_type(id, previous);
        let text = format!("`{id}` was not deleted and is now disabled, so `goetia daemon start {id}` fails{was}");
        (text, restore)
    };
    // How `service` was left, and the hint that undoes the disable, if something can. One that is marked is removed by
    // itself, once `goes`.
    let left = |service: &Undeleted, goes: &str| match service {
        Undeleted::Disabled { previous } => disabled(*previous),
        Undeleted::MarkedBefore => (
            format!(
                "`{id}` was already marked for deletion, so `uninstall` did not disable or delete it. It is removed \
                 once {goes}"
            ),
            None,
        ),
        Undeleted::MarkedSince => (
            format!(
                "`{id}` is now disabled, and was marked for deletion while `uninstall` ran. It is removed once {goes}"
            ),
            None,
        ),
    };
    let stops = "it stops and its last handle closes";
    let (what, hints) = match state {
        UninstallFailure::Untouched => (
            format!("`{id}` was not deleted and nothing about it was changed"),
            vec![again()],
        ),
        UninstallFailure::DisableFailed => (
            format!("`{id}` was not deleted, and its start type may have changed"),
            vec![again()],
        ),
        UninstallFailure::Stop(Undeleted::Disabled { previous }) => {
            let (text, restore) = disabled(*previous);
            let mut hints = vec![again(), Hint::new(format!("{kill} first"))];
            hints.extend(restore);
            (text, hints)
        }
        UninstallFailure::Delete { previous } => {
            let (was, restore) = previous_start_type(id, *previous);
            let mut hints = vec![again()];
            hints.extend(restore);
            (
                format!("`{id}` is stopped and disabled, but was not deleted{was}"),
                hints,
            )
        }
        UninstallFailure::Stop(service @ (Undeleted::MarkedBefore | Undeleted::MarkedSince)) => {
            (left(service, stops).0, vec![kill.into()])
        }
        UninstallFailure::RunLeft(service) => {
            let (text, restore) = left(service, stops);
            let mut hints = vec![again()];
            hints.extend(restore);
            (text, hints)
        }
        UninstallFailure::HoldFailed { service, stop } => {
            let (text, restore) = left(service, stops);
            let sent = match stop {
                StopSent::None => "No STOP was sent",
                StopSent::Maybe => "A STOP was sent and refused, and may have been delivered. None was sent after it",
                StopSent::UnderWay => "The service was already stopping, so no STOP was sent",
            };
            // `sc.exe stop` of a service already stopping is refused (1061), so it is told to wait.
            let mut hints = vec![Hint::new(match stop {
                StopSent::None | StopSent::Maybe => {
                    format!(
                        "{}. If it fails the same way, run `sc.exe stop {id}` first",
                        again().text()
                    )
                }
                StopSent::UnderWay => {
                    format!("Wait until the service has stopped, then run `goetia daemon uninstall {id}` again")
                }
            })];
            hints.extend(restore);
            (
                format!("{text}. {sent}. The service's process could not be held to wait for its exit"),
                hints,
            )
        }
        UninstallFailure::DaemonMayRun(service @ (Undeleted::MarkedBefore | Undeleted::MarkedSince)) => {
            (left(service, "its last handle closes").0, Vec::new())
        }
        UninstallFailure::DaemonMayRun(Undeleted::Disabled { previous }) => {
            let (text, restore) = disabled(*previous);
            let mut hints = vec![Hint::new(format!(
                "To remove the service and leave whatever still runs, run `{}`",
                uninstall_command(id, RunInFlight::Leave)
            ))];
            hints.extend(restore);
            (
                format!(
                    "{text}. `uninstall` without `--no-stop` fails the same way while SCM holds the record of this stop"
                ),
                hints,
            )
        }
    };
    Error::Step {
        what,
        hints,
        source: Box::new(cause),
    }
}

/// The start type `uninstall` found, as a sentence to follow another, and the hint that sets it again; empty when the
/// type could not be read. A `Disabled` found is not the original: an earlier `uninstall` probably set it, and nothing
/// records what it replaced.
fn previous_start_type(id: &Id, previous: Option<ServiceStartType>) -> (String, Option<Hint<'static>>) {
    let (name, command) = match previous {
        None => return (String::new(), None),
        Some(ServiceStartType::Disabled) => {
            return (
                ". Its original start type is unknown, because an earlier `uninstall` probably disabled it".to_string(),
                Some(Hint::new(format!(
                    "To keep the service, run `goetia daemon enable {id}` or `goetia daemon disable {id}` to set a start \
                     type"
                ))),
            );
        }
        Some(ServiceStartType::AutoStart) => ("automatic", format!("goetia daemon enable {id}")),
        Some(ServiceStartType::OnDemand) => ("manual", format!("goetia daemon disable {id}")),
        Some(ServiceStartType::SystemStart) => ("system", format!("sc.exe config {id} start= system")),
        Some(ServiceStartType::BootStart) => ("boot", format!("sc.exe config {id} start= boot")),
    };
    (
        format!(". Its start type was {name}"),
        Some(Hint::new(format!(
            "To keep the service, run `{command}` to set its start type again"
        ))),
    )
}

// shared helpers ======================================================================================================

pub(in crate::backend::scm) fn open_scm(access: ServiceManagerAccess) -> Result<WinServiceManager> {
    WinServiceManager::local_computer(None::<&str>, access).map_err(|e| to_error("open the Service Control Manager", e))
}

/// [`open_scm`] for the caller that is about to *classify* `id`, [`Backend::read`]. A manager that
/// would not open leaves that id exactly as unclassified as a service object that would not open
/// does, so it takes the same class: an `Os` error here would reach `status_error`'s catch-all as
/// `Kind::Unusable`, which claims ownership. Callers that open after ownership is settled use
/// [`open_scm_for`] or [`open_scm`].
///
/// Deliberately untested, and stated rather than contrived: `SC_MANAGER_CONNECT` is granted to every
/// token on a working host, and the only way to withhold it is to rewrite the SCM database's own
/// security descriptor — which stops `services.msc`, the test harness's own `ServiceGuard` cleanup
/// and every other service operation on the runner, and is not restorable by a `Drop` that may not
/// run. What is covered instead is the mapping this line performs, in full: the same
/// [`service_undetermined`] over the same [`to_error`] cause, at
/// `manager_tests.rs::the_scm_undetermined_recovery_names_both_causes_and_not_uninstall` for both
/// causes, and end to end against a real denial at
/// `tests/scm_integration/managed.rs::status_of_a_service_whose_object_denies_querying_is_undetermined`,
/// which reaches it through `read`'s service-object open instead.
fn open_scm_to_classify(id: &str) -> Result<WinServiceManager> {
    WinServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| service_undetermined(id, "open the Service Control Manager", e))
}

/// The `ImagePath` of the service `name`, read through `scm` (`SERVICE_QUERY_CONFIG`) rather than its
/// registry key, which may deny reads that SCM does not. `None` when the service is gone, which
/// starts nothing. SCM does not say that a service is marked for deletion, so one that has stopped is still read.
pub(in crate::backend::scm) fn read_image_through_scm(scm: &WinServiceManager, name: &str) -> Result<Option<String>> {
    let service = match scm.open_service(name, ServiceAccess::QUERY_CONFIG) {
        Ok(service) => service,
        Err(e) if is_not_found(&e) => return Ok(None),
        Err(e) => return Err(to_error(&format!("open service `{name}` to read its image path"), e)),
    };
    match service.query_config() {
        Ok(config) => Ok(Some(config.executable_path.to_string_lossy().into_owned())),
        Err(e) => Err(to_error(&format!("query configuration for `{name}`"), e)),
    }
}

fn is_not_found(e: &windows_service::Error) -> bool {
    matches!(e, windows_service::Error::Winapi(io) if is_not_found_io(io))
}

fn is_not_found_io(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32)
}

/// Whether `e` is `ERROR_SERVICE_MARKED_FOR_DELETE` (1072).
fn is_marked_for_delete(e: &windows_service::Error) -> bool {
    matches!(e, windows_service::Error::Winapi(io) if is_marked_io(io))
}

fn is_marked_io(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(ERROR_SERVICE_MARKED_FOR_DELETE as i32)
}

/// Whether `e` is `ERROR_ACCESS_DENIED` — the one thing the error code decides: which of
/// [`undetermined`]'s two `recovery` texts applies, and whether [`open_refused`] names a denial.
fn is_access_denied(e: &windows_service::Error) -> bool {
    matches!(
        e,
        windows_service::Error::Winapi(io) if io.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
    )
}

/// The OS error is the source, where [`Error::raw_os_error`] finds it (see [`winapi_io`]).
fn to_error(context: &str, e: windows_service::Error) -> Error {
    Error::os(context, winapi_io(e))
}

// undetermined ========================================================================================================

/// This backend's single [`Error::Undetermined`] constructor — the SCM twin of
/// `backend::systemd::manager::discover::undetermined` and
/// `backend::launchd::manager::undetermined`, worded to match them, differing
/// only where the platform names its own privilege boundary.
///
/// No read that reaches it is a file, and they are not even the same
/// kind of object: the service's registry keys ([`registry::read_parameters`],
/// [`registry::read_marked`]), an SCM service object (`read`'s own open of it), or a
/// task ([`Scm::task_read`]). Only the caller knows which, so `reason`
/// arrives already built, as the `Error::Os` [`to_error`], `registry`'s `registry_error` or Task Scheduler's own
/// call makes, and this decides the class and the remedy.
///
/// [`Error::Undetermined`] over that `Os`, never the `Os` alone: `Os` reaches
/// `cli::report::status_error`'s catch-all as `Kind::Unusable` (see [`Error::Undetermined`]).
/// `HKLM\SYSTEM\CurrentControlSet\Services` holds
/// every vendor's service, so on this platform that claim is routinely about a
/// stranger's, and it publishes `uninstall` as the remedy for one.
///
/// Every failure but "no such service"/"no such key" lands here, not
/// `ERROR_ACCESS_DENIED` alone: a hive that will not read leaves goetia exactly
/// as ignorant of the id as a denial does, so a class chosen by error code
/// would restore the false ownership claim for the narrower input while the fix
/// looked complete. What `access_denied` does choose is `recovery` — elevation
/// is advice only a permission boundary earns, and offering it for a failing
/// disk sends the reader somewhere useless.
fn undetermined(id: &str, reason: Error, access_denied: bool) -> Error {
    let recovery = if access_denied {
        "Run the command as Administrator"
    } else {
        "Resolve that failure and run the command again"
    };
    Error::Undetermined {
        id: id.to_string(),
        reason: Box::new(reason),
        recovery: recovery.into(),
    }
}

/// As above, for reads that establish nothing (before ownership is known).
fn service_undetermined(id: &str, context: &str, e: windows_service::Error) -> Error {
    let access_denied = is_access_denied(&e);
    undetermined(id, to_error(context, e), access_denied)
}

/// A failed open made after `read` established that the id is installed and goetia's, so the verb
/// `operation` failed and nothing is in doubt: an `Os` error (exit `1`), never [`undetermined`],
/// which says goetia cannot tell whether anything is installed. A denial's message names the verb
/// and the `target` it was denied.
///
/// `context` is the open, as [`to_error`] takes it, and `e` its failure: a process's, for a task's run
/// that a caller who is not an Administrator may not open (see `task::read`).
fn open_refused(operation: &str, target: &str, context: &str, e: std::io::Error) -> Error {
    let access_denied = os_error_in(&e) == Some(ERROR_ACCESS_DENIED as i32);
    let failed = Error::os(context, e);
    if !access_denied {
        return failed;
    }
    Error::Step {
        what: format!("`{operation}` was denied access to {target}"),
        hints: Vec::new(),
        source: Box::new(failed),
    }
}

/// [`open_scm`] for the verbs that act on an id `read` has already established as goetia's.
/// [`open_refused`] words its failure; [`open_scm_to_classify`] is for `read` alone.
fn open_scm_for(id: &Id, operation: &str) -> Result<WinServiceManager> {
    WinServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).map_err(|e| {
        open_refused(
            operation,
            "the service manager",
            &format!("open the Service Control Manager to {operation} `{id}`"),
            winapi_io(e),
        )
    })
}

/// Open `id` with the `access` the verb `operation` needs beyond what `read` asked for, for a caller
/// that holds the snapshot `read` made: the id is installed and goetia's. "No such service" is
/// [`Error::NotInstalled`], not a raw Win32 message; every other failure is [`open_refused`].
fn open_existing(id: &Id, operation: &str, access: ServiceAccess) -> Result<(WinServiceManager, Service)> {
    let scm = open_scm_for(id, operation)?;
    let service = scm.open_service(id.as_str(), access).map_err(|e| {
        if is_not_found(&e) {
            Error::NotInstalled {
                id: id.as_str().to_string(),
            }
        } else {
            open_refused(
                operation,
                &format!("service `{id}`"),
                &format!("open service `{id}` to {operation} it"),
                winapi_io(e),
            )
        }
    })?;
    Ok((scm, service))
}

fn map_state(s: WinState) -> State {
    match s {
        WinState::Running => State::Running,
        // SCM has no state distinct from `Stopped` for "stopped because it
        // failed" — `dwWin32ExitCode`/`dwServiceSpecificExitCode` carry that,
        // not `dwCurrentState`. Recovery actions may already have restarted
        // it by the time this is read, in any case.
        WinState::Stopped => State::Stopped,
        // One of three places a `State::Starting` would be produced if
        // goetia grows one (routed post-0.1.0) — the other two are
        // `state::classify` in `src/backend/launchd/state.rs` and
        // `status_from_unit` in `src/backend/systemd/manager/systemctl.rs`.
        // This match is exhaustive over `WinState`, so adding that variant
        // to `State` will not silently leave this arm behind.
        WinState::StartPending
        | WinState::StopPending
        | WinState::ContinuePending
        | WinState::PausePending
        | WinState::Paused => State::Unknown,
    }
}

fn query_live(service: &Service, name: &str) -> Result<(State, Option<u32>)> {
    let status = service
        .query_status()
        .map_err(|e| to_error(&format!("query status for `{name}`"), e))?;
    Ok((map_state(status.current_state), status.process_id))
}

/// Flip `dwStartType` alone, via a raw `ChangeServiceConfigW` with
/// `SERVICE_NO_CHANGE` on every other field — `windows-service`'s
/// `change_config` has no partial-update mode and would otherwise require
/// restating (and risk drifting) every other field `enable`/`disable` has
/// no business touching.
fn set_start_type(service: &Service, start_type: ServiceStartType) -> std::io::Result<()> {
    // SAFETY: every parameter but `hservice` and `dwstarttype` is
    // `SERVICE_NO_CHANGE` or null, so this call changes only the start type.
    let ok = unsafe {
        ChangeServiceConfigW(
            service.raw_handle(),
            SERVICE_NO_CHANGE,
            start_type.to_raw(),
            SERVICE_NO_CHANGE,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[path = "manager_tests.rs"]
mod manager_tests;
#[cfg(all(test, feature = "cli"))]
pub(crate) use manager_tests::unchecked_account;

/// The `list` entry standing for every service goetia could not classify, and
/// `None` when there were none — an ordinary listing must carry nothing under
/// the third key rather than exit `4` forever.
///
/// **One entry, not one per service.** Most services on a Windows box carry an
/// ACL that denies a non-elevated read of their `Parameters`, so an entry each
/// would bury `goetia daemon list` under hundreds of them, about services that
/// were never goetia's. Nor is there a sound pre-filter: a `protocol: native`
/// service's `ImagePath` is the user's own binary, so the marker under
/// `Parameters` is the only thing that tells goetia's apart — and it is the
/// unread thing. Aggregating belongs in the backend because only the backend
/// knows the denominator.
///
/// **A single name is still carried.** Dropping the name is what one entry
/// standing for hundreds costs; it costs nothing when the entry stands for one,
/// and [`Installed::Undetermined`] states the invariant directly — *an entry for
/// exactly one known id always names it*. The difference is not cosmetic. A
/// null name forbids every negative conclusion about **every** id on the host,
/// so one Defender-protected `Parameters` key would make
/// `goetia daemon show <anything-not-installed>` answer "could not be
/// determined" (exit `4`) instead of "not installed" (exit `1`), permanently,
/// for ids that have nothing to do with it. Naming the one service it stands
/// for confines that to the one id it is actually true of. Its cause travels with it, and so does
/// the remedy that cause earned, for the same reason and at the same cost — see
/// [`named_unreadable_notice`].
fn unreadable_aggregate(unreadable: Vec<Unreadable>) -> Option<Installed> {
    let mut unreadable = unreadable.into_iter();
    let (first, count) = (unreadable.next()?, 1 + unreadable.count());
    // Exactly one, so the entry can be about it rather than about the host — and so must its text.
    // The name and the reason are one report: an entry that names its service and then says a
    // daemon may be missing from the list contradicts itself in a single rendered line.
    Some(match count {
        1 => Installed::Undetermined {
            name: Some(first.name),
            reason: named_unreadable_notice(first.detail, first.recovery),
        },
        _ => Installed::Undetermined {
            name: None,
            reason: unreadable_notice(count),
        },
    })
}

/// One id `list` reached and could not read, kept whole because
/// [`unreadable_aggregate`] cannot recover any of it afterwards: a count knows
/// neither the name, nor the cause, nor which remedy that cause earned.
struct Unreadable {
    name: String,
    /// The read's own error for what failed: the object, the operation and the OS error.
    detail: Error,
    /// The remedy [`undetermined`] chose from that failure's errno, or `None`
    /// for one that arrived without a conditioned remedy to carry.
    recovery: Option<Hint<'static>>,
}

/// Split the failure of a read that was to say what is at `name` ([`registry::read_marked`],
/// [`registry::read_parameters`] or [`Backend::read`]) into the parts an entry standing for that one read can carry,
/// dropping only the variant's `id` — which `cli::support` renders itself, from the name, before this text.
///
/// The remedy travels for the reason the cause does: at a count of one this entry and
/// `status <same-id>` report the same single failed read, so answering it twice, differently, would
/// put two answers on one condition. Each of those reads builds every failure it has through
/// [`undetermined`], so the first arm is the whole story; the second is for a `Result` type
/// that does not say so, and has no conditioned remedy to offer rather than a default one.
fn unreadable_parts(name: String, e: Error) -> Unreadable {
    match e.into_undetermined() {
        Ok((reason, recovery)) => Unreadable {
            name,
            detail: *reason,
            recovery: Some(recovery),
        },
        Err(e) => {
            debug_assert!(false, "the read of an id fails only as Undetermined, got {e:?}");
            Unreadable {
                name,
                detail: e,
                recovery: None,
            }
        }
    }
}

/// The text an entry that *names* its one id carries, rendered by `cli::support` after that
/// name: ``[WARNING] Cannot tell whether `MsSecFlt` is installed: <this>``.
///
/// `detail` is the failed read's own rendering of what failed, carried through rather
/// than replaced by a static sentence: it names the object, the operation and the Win32 error, which is
/// the only part of this that can distinguish a denied read from a corrupt hive. A count of more
/// than one has a reason to drop it ([`unreadable_notice`] — hundreds of causes, one entry); a count
/// of one has none.
///
/// Nothing here is missing from the list, and saying so is the whole difference the name makes —
/// what is unknown is whether what goetia just named, a service or a task, is one of its own.
///
/// `recovery` is [`undetermined`]'s own choice, carried rather than re-worded: that function
/// conditions the remedy on whether the failure was a denial precisely because "elevation is advice
/// only a permission boundary earns", and an entry standing for one read has the same errno in hand
/// that `status` does. Elevation offered unconditionally would be useless advice over a corrupt hive.
/// [`unreadable_notice`]'s hedge is reasoning about a *count* — hundreds of causes, one entry — and
/// does not reach a count of one.
fn named_unreadable_notice(detail: Error, recovery: Option<Hint<'static>>) -> Reason {
    let reason = Reason::around("", detail, ", so whether it is one of goetia's is unknown");
    match recovery {
        Some(recovery) => reason.with_hint(recovery),
        None => reason,
    }
}

/// The text [`unreadable_aggregate`]'s *unnamed* entry carries: how many
/// services could not be inspected, that ownership is therefore *unknown*,
/// and the remedy. An entry standing for exactly one names it and carries
/// [`named_unreadable_notice`] instead, so nothing here has to hold for a
/// count of one.
///
/// It deliberately does **not** say *why* the read failed. `list` counts
/// every non-`NotFound` failure here, and access denial is only the common
/// one — a corrupt hive or an `ERROR_IO_DEVICE` lands in the same count.
/// Naming denial as the cause would assert something this never
/// established and hand over a remedy that cannot work for the others,
/// which is exactly what the per-id path avoids by carrying two separate
/// recoveries. Elevation is offered as the usual remedy, not as the
/// diagnosis.
fn unreadable_notice(count: usize) -> Reason {
    debug_assert!(count > 1, "one service is named, not counted: see unreadable_aggregate");
    Reason::said(format!(
        "{count} services could not be inspected: their registry `Parameters` could not be read. Whether they are \
         goetia's is unknown, so a goetia daemon may be missing from this list"
    ))
    .with_hint("If the command did not run as Administrator, run it as Administrator")
}
