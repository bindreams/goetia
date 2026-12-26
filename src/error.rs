//! Crate-wide error type.

use std::borrow::Cow;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod composite;
#[cfg(windows)]
mod debug_privilege;
mod escape;
mod finding;
mod reason;
mod report;
mod within;

pub(crate) use composite::{Composite, advised, carried_composite, carry};
#[cfg(windows)]
pub(crate) use debug_privilege::debug_privilege_also_failed;
#[cfg(feature = "cli")]
pub(crate) use escape::EscapedStream;
pub(crate) use escape::escape;
#[cfg(feature = "cli")]
pub(crate) use escape::escape_keeping_layout;
#[cfg(any(feature = "cli", windows))]
pub(crate) use escape::is_escaped;
#[cfg(windows)]
pub(crate) use finding::written;
pub use finding::{AccountFault, AccountKey, Finding, RefusalCode};
pub use reason::Reason;
#[cfg(any(unix, windows))]
pub(crate) use report::find;
#[cfg_attr(not(windows), allow(unused_imports))]
pub(crate) use report::log_line;
#[cfg(windows)]
pub(crate) use report::os_error_in;
pub(crate) use report::{Chain, Line, Pieces, Sink, Voice};
pub(crate) use within::{kill_unconfirmed, open_kill_failed, target_failed, unread_after_open_refused, within};

use report::Report;

use crate::decide::{Recovery, note_after};
use crate::manager::{Exit, LogTail};

/// What a variant's `#[source]` holds when the cause is another library's error.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A foreign source shared rather than owned, so the `Blob` and `Invalid` errors that hold one stay
/// cheap to share inside the `Arc<Error>` a snapshot keeps.
pub type SharedError = Arc<dyn std::error::Error + Send + Sync>;

/// Every goetia error. A variant is named for the layer that raised it, and its `Display` is its
/// own message, with the errors that message sets inside it (a [`Both`](Error::Both)'s two halves, the
/// failed read in a sentence), never its source's text: print the whole chain with [`Error::report`].
/// An error is rendered by its `Display` or returned by its `source()`, never both, as the standard
/// library asks of an error that wraps another.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An OS call (filesystem, registry, Win32, a syscall) failed. `what` is the action
    /// (`"read"`, `"enable `x`"`), and `path` is what it acted on, where there is one.
    #[error("failed to {what}{}", path_suffix(path))]
    Os {
        what: String,
        path: Option<PathBuf>,
        #[source]
        source: BoxError,
    },

    /// An OS failure that says nothing of its own: the words of the error around it say what failed, as
    /// those of [`ManagerUnreadAfterOpenRefused`](Error::ManagerUnreadAfterOpenRefused) do. `os` is
    /// rendered as any error is, and is not the [`source`](std::error::Error::source).
    #[error("{}", Written(self))]
    RawOs { os: std::io::Error },

    /// A tool goetia runs (`systemctl`, `launchctl`, `plutil`, `sc.exe`) ran and exited
    /// unsuccessfully. `stderr` is its own diagnostic, trimmed: [`report`](Error::report) writes it,
    /// and this variant's `Display` does not, so it holds no layout.
    #[error("`{command}` failed ({status})")]
    Command {
        command: String,
        status: std::process::ExitStatus,
        stderr: String,
    },

    /// A tool goetia runs could not be run, or its run was lost.
    #[error("failed to run `{command}`")]
    Spawn {
        command: String,
        #[source]
        source: BoxError,
    },

    /// A goetia operation failed because a step under it did. `what` is words only: it holds no error.
    /// Words that set an error inside them are a variant of their own, whose shape `Error::pieces`
    /// states, so that the printer and the search reach the error.
    #[error("{what}")]
    Step {
        what: String,
        hints: Vec<Hint<'static>>,
        #[source]
        source: Box<Error>,
    },

    /// A backend that regenerates a spec from what is installed (SCM's service host) could not read
    /// it, which says nothing about the spec: the read's failure is under it, and
    /// `Backend::regenerate` is where one is made.
    #[error("could not read `{id}`'s installed host")]
    InstalledUnreadable {
        id: String,
        #[source]
        source: Box<Error>,
    },

    /// An error a snapshot kept (its blob's failure), handed out again as it was: its text, source,
    /// hints and indeterminacy are the kept error's. Neither [`cause`](Error::cause) nor
    /// [`map_cause`](Error::map_cause) goes into it.
    #[error(transparent)]
    Kept(Arc<Error>),

    /// Several steps failed, each after the ones before it: `first` is what failed earlier, `then`
    /// the failure after it. Any number nest to the left (`Both { Both { a, b }, c }`), built by
    /// `Error::both_all`. `Display` and `report()` print them in order, `first; then: then`, and neither
    /// is the `source()`, which is `None`: both are rendered, so neither is returned.
    #[error("{}", Written(self))]
    Both { first: Box<Error>, then: Box<Error> },

    /// What goetia read at `id` changed before it acted on it, so it did nothing further.
    #[error(
        "`{id}` changed after goetia read it{}, so goetia did nothing further",
        read_at(path)
    )]
    ConcurrentChange { id: String, path: Option<PathBuf> },

    /// goetia's quarantined original of `id` could not go back, because another file holds the
    /// unit path.
    #[error(
        "the original unit file of `{id}` is at {quarantine} and cannot go back: another file is at {occupied}",
        quarantine = quarantine.display(),
        occupied = occupied.display()
    )]
    QuarantineStranded {
        id: String,
        quarantine: PathBuf,
        occupied: PathBuf,
    },

    /// A daemon's definition exists in two places at once, which no goetia operation produces.
    #[error("`{id}` has a plist in both {} and {}", paths[0].display(), paths[1].display())]
    AmbiguousInstall { id: String, paths: [PathBuf; 2] },

    /// The manager tried a start, and the service did not start, before the deadline: `account` says how that is
    /// known. Determinate, unlike [`WaitTimeout`](Error::WaitTimeout).
    #[error("{}", Written(self))]
    NotStarted { id: String, account: StartAccount },

    /// `refusal`, a manager's refusal to start a program, for which goetia then found the reason, `finding`. The message is
    /// the finding and `code`, the refusal's, and not its text, which [`report`](Error::report) leaves out too.
    /// Determinate, as the refusal is.
    #[error("{}", Written(self))]
    Diagnosed {
        finding: Finding,
        code: RefusalCode,
        refusal: Box<Error>,
    },

    /// `failed`, a start that did not start, with `log`: what the daemon's logs gained during it. The message
    /// and the class are those of `failed`; the CLI prints `log` under it ([`log_tail`](Error::log_tail)).
    #[error("{}", Written(self))]
    WithLogTail { log: LogTail, failed: Box<Error> },

    /// What the manager reported during a start, before the deadline, establishes neither that the program ran nor that
    /// it did not, for the reason in `doubt`. On launchd the start may have sent no request, where it waited for a
    /// launch that launchd held already. Indeterminate, unlike [`NotStarted`](Error::NotStarted).
    #[error("{}", Written(self))]
    StartUnconfirmed { id: String, doubt: StartDoubt },

    /// A launchd task's `stop` read its job with no process, and in a state that does not say it is idle
    /// (a state goetia does not know, no `state` line), or could not read it whole: that no process
    /// remains is not established, so the stop is not reported as done. A SIGTERM an earlier pass sent
    /// stands. A task's start requested right after an unwaited stop (`restart --timeout 0`) reads its job
    /// first, and a read that failed is this too: no start is sent. On systemd, a call that removed a unit's file
    /// (an `uninstall`, or an `install` that removed a stand-in, where it is a warning) whose stop of the unit's
    /// waiting restart succeeded and whose read after it still shows the restart waiting.
    /// Indeterminate, like [`StartUnconfirmed`](Error::StartUnconfirmed). `shown` is what the manager showed,
    /// as the rest of the sentence.
    #[error("`{id}` may not have stopped: {shown}")]
    StopUnconfirmed {
        id: String,
        shown: String,
        hints: Vec<Hint<'static>>,
    },

    /// A `kill` of the service's process `pid` came to no established end: a wait failed, and `progress` is
    /// how far the kill had got. For [`Signalled`](KillProgress::Signalled) the wait for the process's exit
    /// failed; otherwise the manager could not be read, still shows the pid, or cannot be waited on. The
    /// kill did not fail, and `source` does not say what it came to, whatever it is on its own:
    /// this is indeterminate (exit `4`) by its own arm, and no wrapper, so [`cause`](Error::cause) stops
    /// here. A Windows task with several live runs kills each, and their errors fold into a
    /// [`Both`](Error::Both), which is indeterminate only when no run's kill failed outright.
    #[error("{}", kill_unconfirmed_message(*pid, *progress))]
    KillUnconfirmed {
        pid: u32,
        progress: KillProgress,
        #[source]
        source: Box<Error>,
    },

    /// launchd cannot update a loaded job, so the changed definition was not installed. `kind` is the
    /// kind of the loaded job: a service is refused while it is loaded at all, a task only while it
    /// has a run in flight.
    #[error("{}", loaded_job(id, *kind))]
    LoadedJob { id: String, kind: crate::spec::DaemonKind },

    /// `install`'s put-back of a plist found `found` at `path` instead of the plist `install` wrote,
    /// so it left the path alone. launchd only; it is the `restore_failed` of the in-doubt variants.
    #[error("the plist {} {}", path.display(), put_back_found(*found))]
    PutBackBlocked { path: PathBuf, found: PutBackFound },

    /// An environment variable holds a value goetia cannot read as text, and no OS call failed. The
    /// value is never kept, because it is a password.
    #[error("`{variable}` is set but its value is not valid Unicode")]
    InvalidPassword { variable: String },

    /// A real account needs a password that was not given: to install, and for a task, to `enable` and
    /// `disable` it too, which register it again. `kind` is what the account runs; `absence` is why nobody
    /// was asked for it.
    #[error("{kind} account `{account}` needs a password")]
    PasswordRequired {
        account: String,
        kind: crate::spec::DaemonKind,
        absence: PromptAbsence,
    },

    /// The prompt for a real account's password was cancelled: that account goes without one.
    #[error("the prompt for the password of {kind} account `{account}` was cancelled")]
    PromptCancelled {
        account: String,
        kind: crate::spec::DaemonKind,
    },

    /// The prompt for a real account's password was interrupted: the whole command stops.
    #[error("the prompt for the password of {kind} account `{account}` was interrupted, so the command stopped")]
    PromptInterrupted {
        account: String,
        kind: crate::spec::DaemonKind,
    },

    /// The prompt for a real account's password failed.
    #[error("failed to ask for the password of {kind} account `{account}`")]
    PromptFailed {
        account: String,
        kind: crate::spec::DaemonKind,
        #[source]
        source: BoxError,
    },

    /// goetia cannot confirm the manager or its client is at least its floor; nothing was sent.
    /// The message is written from what each source reported.
    #[error("{}", unsupported_manager(client, manager))]
    UnsupportedManager {
        client: VersionReading,
        manager: VersionReading,
    },

    /// The manager's client exited `0` but announced no job, so the manager did nothing.
    #[error("{}", Written(self))]
    NotEnqueued {
        request: String,
        diagnostic: Option<String>,
    },

    /// The manager answered without properties goetia asked for.
    #[error("`{command}` answered without {}, so goetia cannot tell its live state", missing.join(", "))]
    IncompleteAnswer { command: String, missing: Vec<String> },

    /// The manager does not know a unit goetia finds installed.
    #[error(
        "systemd has not loaded the unit file goetia finds installed for `{unit}` (`LoadState=not-found`), so what it \
         reports is not that unit's state"
    )]
    UnitNotLoaded { unit: String },

    /// A thread or temporary file a request about `id` needs could not be made, so nothing was sent. The message
    /// leaves `id` out: the CLI's lead names it.
    #[error("no thread or temporary file could be made for a request, so none was sent")]
    Reservation {
        id: Option<String>,
        #[source]
        source: std::io::Error,
    },

    /// A path goetia needs as a directory exists and is not one. No OS call failed.
    #[error("the path {} is not a directory, so it cannot be a daemon's cwd or log directory", path.display())]
    NotADirectory { path: PathBuf },

    /// Task Scheduler refused to register `task` because the user name or password of its account is wrong
    /// (`ERROR_LOGON_FAILURE`). A password the prompt gave is asked for again at the account's next ask.
    #[error("failed to register the task `{task}`")]
    TaskPasswordRejected {
        task: String,
        #[source]
        source: BoxError,
    },

    /// SCM refused to start `service` because its account could not log on (`ERROR_SERVICE_LOGON_FAILED`): a wrong
    /// password, which SCM takes at the install without checking it, or an account that lacks the right to log on as a
    /// service or is disabled, locked out or expired. Where the account was not found, `source` is an
    /// [`Error::Diagnosed`] that says so.
    #[error("failed to start the service `{service}`")]
    ServiceLogonFailed {
        service: String,
        #[source]
        source: BoxError,
    },

    /// Task Scheduler deleted a task, and the folder it was in, left empty, could not be removed. The
    /// task is gone; only the empty folder is left.
    #[error("the task `{task}` is deleted, but its empty folder `{folder}` could not be removed")]
    TaskFolderKept {
        task: String,
        folder: String,
        #[source]
        source: BoxError,
    },

    /// Task Scheduler refused a registration of `task` for whether it exists, and its next read of the task says the
    /// opposite: to an `update`, it shows unchanged the task it calls missing; to a create, it shows none where it says
    /// there is one. Nothing was registered.
    #[error("{}", task_contradiction(task, *update))]
    TaskContradiction { task: String, update: bool },

    /// A directory that is a daemon's `cwd`, the directory of its log, or one of their ancestors is
    /// refused: `why` says what is wrong with it. No OS call failed.
    #[error("refusing {} for a daemon's cwd or log directory: {why}", path.display())]
    DirectoryRefused {
        path: PathBuf,
        why: String,
        /// What to do about it, each a hint of its own.
        hints: Vec<Hint<'static>>,
    },

    /// A folder goetia keeps what runs as `LocalSystem` or what it reads back in (the shim's folder, a
    /// task's run records), one of its ancestors, or the shim host file itself, or the folder a daemon's own
    /// `logs:` path is in, one of its ancestors, or the log itself, can be modified by an account goetia does
    /// not trust, so that account could replace what is in it. No OS call failed.
    #[error("refusing to use {}: {account} can {right} it, so it could {role}", path.display())]
    FolderUnsafe {
        path: PathBuf,
        account: String,
        right: &'static str,
        /// Boxed, so that the error stays small: see `clippy::result_large_err`.
        role: Box<FolderRole>,
    },

    /// A folder goetia makes for itself exists and is not as goetia makes it (its owner, whether its
    /// permissions are inherited, and its entries), or goetia may not read whether it is, or a link or a file is in
    /// its place. It is refused, never repaired: goetia cannot tell who made it or what is in it. Nor can it see who has
    /// the folder open, which is why it may ask to move the folder aside ([`OwnFolderRemedy::MoveAside`]).
    #[error("{}", Written(self))]
    FolderNotAsMade {
        path: PathBuf,
        /// Boxed, so that the error stays small: see `clippy::result_large_err`.
        found: Box<OwnFolderFound>,
    },

    /// The folder goetia was to make a folder in is not the one the permission check judged, at `judged`: it, or a
    /// link on the way to it, changed after the check. Nothing was made. No OS call failed.
    #[error(
        "refusing to make a folder in {}: it, or a link on the way to it, changed since goetia checked it ({})",
        path.display(),
        judged.display()
    )]
    FolderNotAsJudged { path: PathBuf, judged: PathBuf },

    /// A folder goetia made, and was to make a folder in, is a link. `kind` says which folder, and so what deleting
    /// the link takes with it. Nothing was made. No OS call failed.
    #[error("refusing to make a folder in {}: it is a link, which goetia did not make", path.display())]
    OwnFolderLink { path: PathBuf, kind: OwnFolderKind },

    /// A task's records directory is a link, which the task's account can make. Nothing was written where it leads.
    /// No OS call failed.
    #[error("the records folder {} is a link, which goetia did not make", path.display())]
    RecordsDirLink { path: PathBuf },

    /// A file that is to be the shim host has no goetia version marker: it is not a service host
    /// built from this library. No OS call failed.
    #[error("the program {} is not a goetia service host: it carries no version marker", path.display())]
    ShimMarkerMissing { path: PathBuf },

    /// A file that is to be the shim host carries the marker of another goetia version. Hosts and
    /// the program that installs them are built from one checkout, so this is a stale file. `found`
    /// is the file's own bytes, exactly (the output sink escapes them), and at most `expected`'s
    /// length plus one. No OS call failed.
    #[error("the service host {} is of version {found}, and this goetia is version {expected}", path.display())]
    ShimMarkerVersion {
        path: PathBuf,
        found: String,
        expected: String,
    },

    /// A `protocol: plain` service needs a service host and the manager was built without a shim
    /// provider. No OS call failed.
    #[error("no shim provider configured")]
    NoShimProvider,

    /// An install rendered its registration from the service host the provider's `preview` named,
    /// and the host the provider's `provide` placed under the install lock is another, so the
    /// registration would name a file that was never placed. Either the host changed while the
    /// install waited for the lock (the sibling shim was upgraded; running the install again picks up
    /// the new one), or `preview` and `provide` disagree (a defect of the provider, which running
    /// again does not fix): nothing here tells them apart. Nothing was registered, and the file
    /// provided stays for the provider's next sweep. No OS call failed.
    #[error(
        "the service host this install rendered is {} {:?}, but the provider placed {} {:?}. Nothing was registered",
        rendered.exe.display(),
        rendered.args,
        provided.exe.display(),
        provided.args
    )]
    ShimHostMismatch {
        // Boxed: two inline commands make `Error`, and every `Result` over it, large (`clippy::result_large_err`).
        rendered: Box<crate::shim::HostCommand>,
        provided: Box<crate::shim::HostCommand>,
    },

    /// A shim provider named its host, or the folder it keeps it in, by a path that is not
    /// absolute, which SCM would resolve against a directory goetia does not control. No OS call
    /// failed.
    #[error("the shim provider named {}, which is not an absolute path", path.display())]
    ShimPathRelative { path: PathBuf },

    /// The service host a shim provider placed is a link to a file. Goetia registers the file itself, not a name
    /// that leads to it. No OS call failed.
    #[error("refusing the service host {}: it is a link", path.display())]
    ShimHostLink { path: PathBuf },

    /// A shim provider named a service host at `path`, in a folder that holds no such name: Windows answered
    /// `ERROR_FILE_NOT_FOUND` to the open.
    #[error("the shim provider placed no file at {}, the service host it named", path.display())]
    ShimHostMissing { path: PathBuf },

    /// `EmbeddedStockShim` holds no bytes: the program was built without the stock shim. No OS
    /// call failed.
    #[error("built without a stock shim: GOETIA_SHIM_EXE was not set under the goetia-shim feature")]
    ShimNotEmbedded,

    /// The stock shim `goetia.exe` reads from beside itself is not there. No OS call failed.
    #[error("the stock shim {} is missing", path.display())]
    SiblingShimMissing { path: PathBuf },

    /// The machine-wide install lock exists and belongs to an account that is not SYSTEM,
    /// Administrators or TrustedInstaller, so what holds it cannot be trusted to serialise installs.
    /// `account` is its name, or its SID when it has none. The lock lives while any process has a
    /// handle to it, not only the one that holds it.
    #[error("the install lock `Global\\goetia-shim` is owned by {account}, which goetia does not trust")]
    ShimLockForeign { account: String },

    /// Access to the machine-wide install lock was denied to a token with Administrators enabled.
    /// Its permissions, or the token's integrity level or privileges, may be the cause; goetia does
    /// not know which. `owner` is the lock's owner's name (or SID), or `None` when it could not be
    /// read (the permissions that refused the open may refuse that too). Nothing says whether the
    /// owner is trusted: it was not read to decide that.
    #[error("{}", shim_lock_denied(owner))]
    ShimLockDenied { owner: Option<String> },

    /// SCM could not give the `ImagePath` of the service `name`, and its registry key gave none (the
    /// read failed, or said the service is gone, which is not taken as proof), as the chain holds, so
    /// what it references is unknown.
    #[error("could not read which program the service `{name}` runs, from SCM or from its registry key")]
    ServiceImageUnreadable {
        name: String,
        #[source]
        source: Box<Error>,
    },

    /// The `stop` of `id` named no wait, so it takes the daemon's stop action for one, and the installed
    /// definition that holds it will not decode; `source` is the decode failure. Nothing was sent. A stop
    /// that names its wait does not read the definition, so the hint, which [`report`](Error::report)
    /// prints last, is the flags that name one. `source` is always [`Kept`](Error::Kept), which ends every
    /// walk of the chain, so this is no wrapper of `wrapper!`; it is as indeterminate as `source` is. The
    /// message leaves `id` out: the CLI prefixes it.
    #[error(
        "nothing was sent: how long to wait comes from the daemon's `stop-action`, which could not be read from its \
         installed definition"
    )]
    StopActionUnreadable {
        id: String,
        #[source]
        source: Box<Error>,
    },

    /// A `.env` file beside the manifest could not be parsed. Distinct from
    /// [`Os`](Error::Os), which means the file could not be read at all.
    #[error("{}", Written(self))]
    EnvFile {
        path: PathBuf,
        line: usize,
        message: String,
    },

    /// A `${VAR}` reference in the manifest could not be resolved, or a `$`
    /// appeared where the interpolation grammar forbids one.
    #[error("{}", Written(self))]
    Interpolate { path: String, message: String },

    /// The document is not valid YAML, or fails a shape-level constraint
    /// checked during deserialization: a missing or duplicate `id`, an
    /// unknown field, or a malformed `user` field. `yaml_serde` attaches a
    /// line/column to the message.
    #[error(transparent)]
    Yaml(#[from] yaml_serde::Error),

    /// A `resolve()`-time validation failure: an invalid id, a control
    /// character in a user-supplied string, an `=` in an env key, an
    /// empty command, an unrecognized `restart` or `type`, or a malformed
    /// `restart-delay`. Also produced by `blob::decode`, which re-runs
    /// these same checks against a spec deserialized from an untrusted
    /// artifact.
    ///
    /// `source` is the parser's own error when one failed (`humantime`, an
    /// absolute-path resolution), printed by [`report`](Error::report).
    #[error("`{daemon}`: {message}")]
    Invalid {
        daemon: String,
        message: String,
        hints: Vec<Hint<'static>>,
        #[source]
        source: Option<SharedError>,
    },

    /// A manifest's `command[0]` is a bare name, which a spawn looks up in `PATH`. goetia does not look it up, and does
    /// not join it to the manifest's directory.
    #[error("{}", bare_command_message(daemon, program, lead))]
    BareCommand {
        daemon: String,
        program: String,
        /// What leads the message: the block and `.env` the name came from. Empty for the base's own text.
        lead: String,
        /// Where a program of that name is.
        hints: Vec<Hint<'static>>,
    },

    /// A Windows daemon's own `logs:` path is in a folder that does not exist, and the shim does not make it.
    /// Boxed, so that the error stays small: see `clippy::result_large_err`.
    #[error("{}", log_folder_missing(.0))]
    LogFolderMissing(Box<MissingLogFolder>),

    /// A metadata blob (`blob::decode`) is not usable: malformed base64,
    /// malformed JSON, or a schema this build does not understand.
    /// Distinct from `Invalid`, which a *structurally valid* blob can
    /// still trigger once its envelope decodes cleanly.
    ///
    /// `source` is the decoder's own error when one failed.
    #[error("goetia's metadata cannot be used: {message}")]
    Blob {
        message: String,
        #[source]
        source: Option<SharedError>,
    },

    /// No daemon named `id` is managed by Goetia, per a [`ServiceManager`]
    /// verb (`uninstall`/`start`/`stop`/`enable`/`disable`/`status`/`show`)
    /// that needs one to already exist.
    ///
    /// The strong reading: **nothing goetia-attributable is at this id**, not
    /// merely that the backend's primary artifact file is missing.
    /// `cli::uninstall` maps only this variant to exit `0` and "nothing to
    /// do", so a backend that reports it while the platform still applies a
    /// leftover (systemd's fragmentless `<id>.service.d` drop-in, or its
    /// `multi-user.target.wants` enablement link) certifies "confirmed gone"
    /// for a service still loaded, running and enrolled at boot, and
    /// contradicts its own `install`, which refuses that state as
    /// [`Foreign`](Error::Foreign).
    ///
    /// [`ServiceManager`]: crate::manager::ServiceManager
    #[error("`{id}` is not installed")]
    NotInstalled { id: String },

    /// Something exists at `id`, but it carries no Goetia marker at all,
    /// unlike [`NotInstalled`](Error::NotInstalled), where nothing is there.
    /// Every [`ServiceManager`] verb other than `install` refuses a foreign id
    /// with this, never `NotInstalled`, which would send the user looking for a missing
    /// service instead of to `recovery`: its note ends the message and its hint is in [`hints`](Error::hints). The
    /// wording is [`crate::decide::foreign_recovery`]'s.
    ///
    /// [`ServiceManager`]: crate::manager::ServiceManager
    #[error("`{id}` exists but is not managed by goetia{}", note_after(Some(recovery)))]
    Foreign { id: String, recovery: Recovery },

    /// A read that would have said whether anything is installed at `id`
    /// failed, so goetia does not know. `reason` is the failed read, which
    /// the chain ends in; `recovery` says what would make that read succeed,
    /// and [`report`](Error::report) prints it last, as one of its [`hints`](Error::hints).
    ///
    /// What this variant does **not** claim is its point.
    /// [`NotInstalled`](Error::NotInstalled) proves nothing goetia-attributable
    /// is at the id; [`Foreign`](Error::Foreign), and
    /// `cli::report::Kind::Unusable` ("goetia owns the id but cannot report on
    /// it"), prove something is. A failed read proves neither, so reporting
    /// either invents evidence: "installed but unusable" over an
    /// `/etc/systemd/system/<id>.service.d` an unelevated caller merely could
    /// not open puts goetia's name on what may be a stranger's override.
    /// Choose by what was established.
    ///
    /// Exit `4` (indeterminate), like `Unusable`: the question was not answered.
    #[error("cannot tell whether `{id}` is installed")]
    Undetermined {
        id: String,
        #[source]
        reason: Box<Error>,
        recovery: Hint<'static>,
    },

    /// A wait for `id` to reach `awaited` ran out of budget. Produced only
    /// through [`crate::manager::budget::timed_out`], so all three backends
    /// word one condition identically.
    ///
    /// Unlike [`Undetermined`](Error::Undetermined), nothing here is in doubt
    /// about what is *installed* at the id: that was answered before the wait
    /// began. From a backend, the request was issued (the budget never decides
    /// that; on launchd it may still be on its way in a `launchctl` goetia left
    /// running) and goetia stopped watching for its outcome. It was not
    /// cancelled, and the service may still arrive. `cli::restart` is the one
    /// producer that also reports a step it never issued: a start leg its
    /// budget ran out before, whose message says so. A backend must never
    /// report an expiry as `Ok(())`, nor as `Undetermined`.
    ///
    /// Exit `4` (indeterminate), like `Undetermined`.
    #[error("`{id}` did not report {awaited} within {waited}. {note}", waited = humantime::format_duration(*waited))]
    WaitTimeout {
        id: String,
        /// `"running"` or `"stopped"`, and nothing else.
        awaited: &'static str,
        waited: std::time::Duration,
        /// What is known of the request, as sentences without the last period.
        note: String,
        hints: Vec<Hint<'static>>,
    },

    /// A `stop` of `id` ran out of budget waiting on the service's process, not on SCM's answer.
    /// Produced only through [`crate::manager::budget::process_timed_out`].
    ///
    /// The stop was sent and SCM confirmed `STOPPED`; the process (`pid`) had not exited: the
    /// service is stopped, and a file the process runs stays in use until it does.
    ///
    /// Exit `4` (indeterminate), like [`WaitTimeout`](Error::WaitTimeout): the stop is not
    /// finished, though not failed.
    ///
    /// `terminate_failed` is not the source: the timeout is not an OS failure, and a source would
    /// have [`raw_os_error`](Error::raw_os_error) answer with the terminate's code. The `Display`
    /// sets it inside its message (see `Error::pieces`), where it is only mentioned, and ends with
    /// `note`.
    #[error("{}", Written(self))]
    ProcessWaitTimeout {
        id: String,
        pid: u32,
        waited: std::time::Duration,
        /// Why goetia's attempt to end the process failed, if it did.
        terminate_failed: Option<Arc<std::io::Error>>,
        /// What follows from it, as sentences without the last period.
        note: String,
        hints: Vec<Hint<'static>>,
    },

    /// `kill` found no process of `id`'s to end: the service is stopped, or between runs. Nothing
    /// was signalled.
    #[error("`{id}` is not running: there is no process to kill")]
    NotRunning { id: String },

    /// `run` was given a service: only a task has runs.
    #[error("`{id}` is a service, and `run` applies only to a task")]
    NotATask { id: String },

    /// `run` found the task running: it starts only an idle one, so as not to join or restart a run
    /// someone else began.
    #[error("`{id}` is already running, and `run` needs an idle task")]
    AlreadyRunning { id: String },

    /// A start requested right after a stop nobody waited for (`restart --timeout 0` of a launchd or
    /// Windows task) found the run that was asked to stop still alive, and so issued no start: the
    /// manager starts no new run of a task while one is in flight (launchd starts nothing and answers
    /// success; Task Scheduler under `IgnoreNew` accepts the start and begins nothing). Determinate:
    /// nothing was sent.
    #[error("`{id}` still has the run that was asked to stop (process {pid}), so no start was issued")]
    StillRunning { id: String, pid: u32 },

    /// An install that changes a daemon between a service and a task removes the old one first, and
    /// refuses while it runs. `old` is what is installed. Determinate: nothing was changed.
    #[error("`{id}` is running as a {old}, and changing it to a {} removes it first", old.other())]
    RetypeRunning { id: String, old: crate::spec::DaemonKind },

    /// `install`, or its preview, of an id whose Windows service was deleted and whose record Windows still keeps:
    /// `kept_by` is what keeps it. A service that has not stopped is refused at once; for a handle, `install` waited
    /// first. Determinate: goetia registered and removed nothing, and the old service goes when what keeps it ends.
    #[error("{}", marked_for_deletion(id, *kept_by))]
    MarkedForDeletion { id: String, kept_by: RecordHolder },

    /// An install that changes the account a task runs as registers the task again (an update would
    /// leave it unreadable by the new account), which removes the old registration first, and so it
    /// refuses while a run of the task is alive (whether or not its records are held too). Determinate: the old
    /// task stays, its flag on again (one that cannot be put back is reported with this error); a scheduled run
    /// that fell between the disable and the refusal was skipped.
    #[error("`{id}` is running, and installing it as another account removes the running task first")]
    AccountChangeRunning { id: String },

    /// An account change ([`Error::AccountChangeRunning`]) that finds no run alive but the task's run records
    /// held: `pin` is what holds them (a run that is starting, a `run` or `stop` of the task, or another
    /// program). Determinate; leaves the same traces as [`Error::AccountChangeRunning`].
    #[error(
        "`{id}` cannot change its account now: its run records (`{}`) are held by {RECORD_HOLDERS}",
        pin.display()
    )]
    AccountChangeHeld { id: String, pin: PathBuf },

    /// `install` of an id whose earlier task was uninstalled with `--no-stop` while a run of it went on, or whose
    /// run records another program holds: `pin` is what holds them. Installing would narrow the records to the new
    /// account and take the removal's marker away under that holder. Determinate: nothing was registered and the records
    /// and the marker are as they were; the same classifications as [`Error::AccountChangeHeld`].
    #[error(
        "`{id}` cannot be installed now: the run records of the task uninstalled at that id (`{}`) are held by a run \
         of it that is still going, or by another program",
        pin.display()
    )]
    RunRecordsHeld { id: String, pin: PathBuf },

    /// While an `uninstall` ran, an install took the id's run records over. Either the uninstall found a task at the id
    /// once it had the install lock, or it was waiting for the records a left run holds and an install cleared the
    /// removal's marker (`Runs::ensure`), whether or not it finished. The uninstall ended at once and removed nothing
    /// of the install's. Determinate, like [`Error::RunRecordsHeld`].
    #[error(
        "an install of `{id}` took over its run records while this uninstall ran. The uninstall ended there \
         and left what the install made"
    )]
    RunRecordsTakenOver { id: String },

    /// `uninstall --no-stop` on systemd found a file that is not goetia's at the path of the unit that
    /// keeps a left run alive, and refused: raised whether or not a run is in flight, since the next run
    /// may be, and only for an id whose job goetia removes (a timer alone gets no such unit). Determinate:
    /// nothing was changed.
    #[error(
        "`{id}` cannot be uninstalled with `--no-stop`: `{}` is not goetia's, and a run that is left needs that path",
        path.display()
    )]
    StandinBlocked { id: String, path: PathBuf },

    /// `uninstall --no-stop` on launchd met a job launchd keeps alive (its plist's `KeepAlive`) with a run in
    /// flight, or one it could not rule out (`run`): launchd would restart it from memory whatever is removed.
    /// Determinate: nothing was changed.
    #[error("{}", kept_alive(id, run))]
    KeptAlive { id: String, run: RunReading },

    /// `run` could not tell whether the task is running, and so did not start it. Exit `4`
    /// (indeterminate): the run itself was never requested, but the manager's state is unestablished.
    #[error("the manager does not say whether `{id}` is running, so `run` did not start it")]
    RunStateUnknown { id: String },

    /// The manager ended the start before any run began, as the journal records (a job result and no
    /// Starting entry), so the task did not run. `reason` is the manager's. Not indeterminate: goetia
    /// established that nothing ran.
    #[error("`{id}` did not run: {reason}")]
    RunNotStarted { id: String, reason: String },

    /// A run began, or may have, and its exit status was not established: it ended with none recorded
    /// where goetia reads it, the manager failed it with no exit recorded, or its launch ended before goetia
    /// could follow it (launchd). Exit `4` (indeterminate): the run may have happened, so repeating `run`
    /// may repeat it.
    ///
    /// `reason` says why. `source` is the failure that left the exit unrecorded, when there was one:
    /// the failed read of what the manager recorded, which follows `reason` in the report.
    #[error("the exit status of the run of `{id}` is not known: {reason}")]
    RunUnrecorded {
        id: String,
        reason: String,
        /// What to do about it, each a hint of its own.
        hints: Vec<Hint<'static>>,
        #[source]
        source: Option<Box<Error>>,
    },

    /// Steps goetia issued whose outcome nobody established. Produced only
    /// by `cli::restart` under a budget that does not wait, on a manager with
    /// no request-only restart (launchd, SCM), where the stop was issued
    /// without confirmation and the start that followed was refused. The
    /// daemon was not restarted; whether it is running the instance the stop
    /// is still taking down, is going down, or never moved, goetia proved
    /// none of the three.
    ///
    /// The refusal itself may be determinate (a launchd `bootstrap` that fails
    /// outright) or not (SCM's `ERROR_SERVICE_ALREADY_RUNNING` says only that
    /// the service is not stopped). Either way the stop was never confirmed,
    /// so where the daemon ended up is unestablished; the refusal answers
    /// whether the start went out, not that. Hence not a plain failure, exit
    /// `1`. (A plain `start --timeout 0` of the same service is exit `1`: with
    /// no stop before it, the refusal is the whole answer.) Not
    /// [`WaitTimeout`](Error::WaitTimeout): nothing waited. Not
    /// [`Undetermined`](Error::Undetermined): what is installed at the id was
    /// never in doubt.
    ///
    /// Exit `4` (indeterminate), like the two above.
    ///
    /// `refused` is the start's refusal, which the chain ends in.
    #[error(
        "`{id}` was not restarted, and whether it still runs is not known: the stop was issued without waiting for \
         it, and the start that followed was refused"
    )]
    Unestablished {
        id: String,
        #[source]
        refused: Box<Error>,
    },

    /// A request goetia lost track of before its outcome was established: the
    /// tool carrying it — `systemctl`, `launchctl` — may have started when it
    /// failed, so whatever it sends may already be sent. `request` is the
    /// tool's command line; `source` is how it was lost, and `note` is what a
    /// caller that knows more says before it (`Error::in_doubt_context`).
    /// `reached` is whether goetia knows the request reached the manager:
    /// systemd says so (`Enqueued anchor job`) once it has enqueued the job,
    /// which may already be running, and a request lost after that had
    /// reached it.
    ///
    /// It does **not** claim that nothing was sent, as a plain failure would;
    /// that goetia waited and gave up, as [`WaitTimeout`](Error::WaitTimeout)
    /// does; or that what is installed at the id is in doubt, as
    /// [`Undetermined`](Error::Undetermined) does. A failure goetia can place
    /// before the tool ran is never this.
    ///
    /// Exit `4` (indeterminate), like the three above.
    #[error("{}", in_doubt(request, *reached, note))]
    RequestInDoubt {
        request: String,
        reached: bool,
        note: Option<String>,
        hints: Vec<Hint<'static>>,
        #[source]
        source: BoxError,
    },

    /// `install` rewrote the plist of a daemon whose job launchd now has loaded, though it was not
    /// loaded when `install` checked: someone started it in between. Which definition the loaded job
    /// read, the old plist or the new, is not established, so the job may run a spec other than the
    /// installed one. launchd only (it cannot update a loaded job).
    ///
    /// `install` then puts the plist back as it was (the previous one, or none after a create), so a
    /// rerun is refused while the job is loaded. `restore_failed` is the failure of that put-back,
    /// when it failed, and says what is on disk.
    ///
    /// Exit `4` (indeterminate).
    #[error("{}", loaded_job_in_doubt(id, restore_failed.is_some()))]
    LoadedJobInDoubt {
        id: String,
        #[source]
        restore_failed: Option<Box<Error>>,
    },

    /// `install` wrote the plist of a daemon and could not read whether launchd has its job loaded
    /// afterwards, so which definition a job loaded meanwhile read is not established either.
    /// `read_failed` is the failed read, printed in the message; `restore_failed` is the
    /// [`source`](std::error::Error::source), as in [`LoadedJobInDoubt`](Error::LoadedJobInDoubt).
    /// launchd only.
    ///
    /// Exit `4` (indeterminate).
    #[error("{}", Written(self))]
    LoadedStateInDoubt {
        id: String,
        read_failed: Box<Error>,
        #[source]
        restore_failed: Option<Box<Error>>,
    },

    /// `install` booted out a job that answered to the label, then found `found` at `path`, where it
    /// was about to create the plist: a concurrent writer took the place. The `bootout` was sent, so
    /// the job is gone and the daemon is not installed. launchd only.
    ///
    /// Exit `4` (indeterminate).
    #[error("{}", Written(self))]
    StaleJobBootedOut { id: String, path: PathBuf, found: Occupant },

    /// goetia will ask no service manager here, on positive evidence: systemd's offline mode, a
    /// chroot, or a system systemd did not boot. `evidence` says which. goetia refuses there
    /// rather than act on unit files alone, or read a `systemctl` that asked nobody as an answer.
    ///
    /// Exit `1`, from every verb that reaches the manager, `status` and `list` included: a refusal,
    /// not an answer about the daemon — per id where the verb takes ids, and for the whole listing
    /// from `list`. Raised before anything is written or sent, and by any `systemctl` that says it
    /// ignored what it was asked, which did nothing.
    #[error(
        "goetia does not manage systemd here ({evidence}): it works only through the running systemd manager of the \
         system it runs on, never offline or from a chroot"
    )]
    NoManager { evidence: String },

    /// A mutating CLI subcommand was invoked without the elevation
    /// (root/Administrator) it requires, or, for a library caller on Windows, the install lock
    /// could not be created or opened for want of it. `what` is the noun phrase that needs it, as the
    /// message starts with it: the subcommand in backticks, or the action as a gerund. Never
    /// returned for `list`, `status`, `show`, `diff`, or `install --dry-run`.
    #[error("{what} needs root or Administrator rights")]
    ElevationRequired { what: String },

    /// [`crate::manager::native`] has no [`ServiceManager`] implementation
    /// for the running platform — anything but Linux, macOS or Windows. An
    /// error, never a panic.
    ///
    /// [`ServiceManager`]: crate::manager::ServiceManager
    #[error("no backend for {platform} yet")]
    UnsupportedPlatform { platform: String },

    /// Resolving a [`crate::spec::User`] to a real platform account failed, as `what` says.
    #[error(transparent)]
    AccountLookup { what: AccountFault },

    /// A `start` of `id` was judged as a service of protocol `judged_as`, without its spec blob, which
    /// could not be read, and then failed. `blob` is the unreadable blob's error, printed in the message;
    /// `source` is the failed start.
    #[error("{}", Written(self))]
    StartJudgedWithoutBlob {
        id: String,
        judged_as: crate::spec::Protocol,
        blob: Arc<Error>,
        #[source]
        source: Box<Error>,
    },

    /// A `stop` of `id` whose wait for the process failed, `source`, when goetia's attempt to end the
    /// process had failed too: `terminate_failed`, which the message only mentions. The service is
    /// stopped, and whether its process exited is not established. The error has the wait's class.
    #[error("{}", Written(self))]
    ProcessExitUnconfirmed {
        id: String,
        terminate_failed: Arc<std::io::Error>,
        #[source]
        source: Box<Error>,
    },

    /// A `stop` of `id` that could not wait for the service's process, because goetia could not hold
    /// it: `hold_failed`, a cause. `source` is the stop's failure, whose class the error has.
    #[error("{}", Written(self))]
    ProcessNotHeld {
        id: String,
        hold_failed: std::io::Error,
        #[source]
        source: Box<Error>,
    },

    /// A hold of the process `pid` of a daemon whose open was refused, `open_refused`, which the message only
    /// mentions, and whose re-read of what runs the daemon (the service manager, or the Task Scheduler's
    /// listing of a run) failed after that, `source`, so that it is not known whether the refusal was the
    /// daemon's. The re-read's class is the error's: `source` is the goetia error it carried, else its OS
    /// failure alone ([`RawOs`](Error::RawOs)).
    #[error("{}", Written(self))]
    ManagerUnreadAfterOpenRefused {
        pid: u32,
        open_refused: std::io::Error,
        #[source]
        source: Box<Error>,
    },

    /// A run of `id` whose wait failed, `source`, and whose output could not be shown either: `shown`,
    /// printed in the message. The wait's class is the error's, so a wait that left the outcome open
    /// stays open, which a [`Both`](Error::Both) of the two would not.
    #[error("{}", Written(self))]
    OutputAlsoFailed {
        id: String,
        shown: Box<Error>,
        #[source]
        source: Box<Error>,
    },

    /// A backend tried to create or move an artifact to `path`, but
    /// something already occupies it — a state none of that backend's own
    /// operations should produce.
    #[error("the file {} already exists (this should never happen)", path.display())]
    AlreadyExists { path: PathBuf },
}

/// A pattern for the variants that wrap one error, binding it as `$source`: the list that
/// [`Error::wrapped`] reads the chain through, [`Error::map_cause`] rewrites and
/// [`Error::is_indeterminate`] follows. The docs of [`Error::cause`] and
/// [`Error::wraps_unreadable_host`] name these variants, and are edited with it.
macro_rules! wrapper {
    ($source:ident) => {
        Error::Step { source: $source, .. }
            | Error::StartJudgedWithoutBlob { source: $source, .. }
            | Error::ProcessExitUnconfirmed { source: $source, .. }
            | Error::ProcessNotHeld { source: $source, .. }
            | Error::ManagerUnreadAfterOpenRefused { source: $source, .. }
            | Error::OutputAlsoFailed { source: $source, .. }
            | Error::InstalledUnreadable { source: $source, .. }
            | Error::WithLogTail { failed: $source, .. }
    };
}

impl Error {
    /// Whether this failure left the outcome open: what is at the id, whether a request reached the
    /// manager, or where the daemon ended up. `false` means goetia established that the operation
    /// failed or was refused. The CLI exits `4` for the first and `1` for the second.
    ///
    /// Exhaustive on purpose: a new variant must be classified here before it compiles.
    pub fn is_indeterminate(&self) -> bool {
        match self {
            Error::Undetermined { .. }
            | Error::WaitTimeout { .. }
            | Error::ProcessWaitTimeout { .. }
            | Error::Unestablished { .. }
            | Error::RequestInDoubt { .. }
            | Error::LoadedJobInDoubt { .. }
            | Error::LoadedStateInDoubt { .. }
            | Error::StaleJobBootedOut { .. }
            | Error::StartUnconfirmed { .. }
            | Error::StopUnconfirmed { .. }
            | Error::KillUnconfirmed { .. }
            | Error::RunStateUnknown { .. }
            | Error::RunUnrecorded { .. } => true,
            wrapper!(source)
            | Error::ServiceImageUnreadable { source, .. }
            | Error::StopActionUnreadable { source, .. } => source.is_indeterminate(),
            Error::Kept(kept) => kept.is_indeterminate(),
            Error::Both { first, then } => first.is_indeterminate() && then.is_indeterminate(),
            Error::Os { .. }
            | Error::RawOs { .. }
            | Error::Command { .. }
            | Error::Spawn { .. }
            | Error::ConcurrentChange { .. }
            | Error::QuarantineStranded { .. }
            | Error::AmbiguousInstall { .. }
            | Error::NotStarted { .. }
            | Error::Diagnosed { .. }
            | Error::LoadedJob { .. }
            | Error::PutBackBlocked { .. }
            | Error::InvalidPassword { .. }
            | Error::PasswordRequired { .. }
            | Error::PromptCancelled { .. }
            | Error::PromptInterrupted { .. }
            | Error::PromptFailed { .. }
            | Error::UnsupportedManager { .. }
            | Error::NotEnqueued { .. }
            | Error::IncompleteAnswer { .. }
            | Error::UnitNotLoaded { .. }
            | Error::Reservation { .. }
            | Error::NotADirectory { .. }
            | Error::DirectoryRefused { .. }
            | Error::TaskFolderKept { .. }
            | Error::TaskPasswordRejected { .. }
            | Error::TaskContradiction { .. }
            | Error::ServiceLogonFailed { .. }
            | Error::FolderUnsafe { .. }
            | Error::FolderNotAsMade { .. }
            | Error::FolderNotAsJudged { .. }
            | Error::OwnFolderLink { .. }
            | Error::RecordsDirLink { .. }
            | Error::ShimMarkerMissing { .. }
            | Error::ShimMarkerVersion { .. }
            | Error::NoShimProvider
            | Error::ShimHostMismatch { .. }
            | Error::ShimPathRelative { .. }
            | Error::ShimHostLink { .. }
            | Error::ShimHostMissing { .. }
            | Error::ShimNotEmbedded
            | Error::SiblingShimMissing { .. }
            | Error::ShimLockForeign { .. }
            | Error::ShimLockDenied { .. }
            | Error::EnvFile { .. }
            | Error::Interpolate { .. }
            | Error::Yaml(_)
            | Error::Invalid { .. }
            | Error::BareCommand { .. }
            | Error::LogFolderMissing(_)
            | Error::Blob { .. }
            | Error::NotInstalled { .. }
            | Error::Foreign { .. }
            | Error::NotRunning { .. }
            | Error::NotATask { .. }
            | Error::AlreadyRunning { .. }
            | Error::StillRunning { .. }
            | Error::RetypeRunning { .. }
            | Error::MarkedForDeletion { .. }
            | Error::AccountChangeRunning { .. }
            | Error::AccountChangeHeld { .. }
            | Error::RunRecordsHeld { .. }
            | Error::RunRecordsTakenOver { .. }
            | Error::StandinBlocked { .. }
            | Error::KeptAlive { .. }
            | Error::RunNotStarted { .. }
            | Error::NoManager { .. }
            | Error::ElevationRequired { .. }
            | Error::UnsupportedPlatform { .. }
            | Error::AccountLookup { .. }
            | Error::AlreadyExists { .. } => false,
        }
    }

    /// The error a chain of [`Step`](Error::Step) and the other wrappers (those of `wrapper!`) ends in,
    /// which classification reads: a step over [`NotInstalled`](Error::NotInstalled) is still "not
    /// installed". An error that carries
    /// another one in any other variant ([`Kept`](Error::Kept), [`Undetermined`](Error::Undetermined),
    /// [`Both`](Error::Both), and the rest) is itself the cause.
    /// [`map_cause`](Error::map_cause) walks the same chain.
    pub fn cause(&self) -> &Error {
        self.wrapped().map_or(self, Error::cause)
    }

    /// Whether this error, or what it wraps in a [`Step`](Error::Step) or another wrapper (those of
    /// `wrapper!`) or a [`Kept`](Error::Kept), is an [`InstalledUnreadable`](Error::InstalledUnreadable). [`cause`](Error::cause) cannot say: it
    /// walks through that variant. The errors carried by any other variant are not walked.
    pub(crate) fn wraps_unreadable_host(&self) -> bool {
        match self {
            Error::InstalledUnreadable { .. } => true,
            Error::Kept(kept) => kept.wraps_unreadable_host(),
            e => e.wrapped().is_some_and(Error::wraps_unreadable_host),
        }
    }

    /// Whether a person interrupted a password prompt to stop the command ([`PromptInterrupted`](Error::PromptInterrupted)):
    /// this error, or one it carries in a wrapper (those of `wrapper!`), a [`Kept`](Error::Kept) or either half of a
    /// [`Both`](Error::Both). A command stops at the first such error.
    pub fn interrupted(&self) -> bool {
        match self {
            Error::PromptInterrupted { .. } => true,
            Error::Kept(kept) => kept.interrupted(),
            Error::Both { first, then } => first.interrupted() || then.interrupted(),
            e => e.wrapped().is_some_and(Error::interrupted),
        }
    }

    /// The one error a wrapper variant adds its operation to. The chain every walk of
    /// [`cause`](Error::cause)'s kind follows; the variants are those of [`wrapper!`].
    fn wrapped(&self) -> Option<&Error> {
        match self {
            wrapper!(source) => Some(source),
            _ => None,
        }
    }

    /// This error with `f` applied to its [`cause`](Error::cause), the wrappers kept around the
    /// result: the operation that failed on the cause stays in the report.
    pub fn map_cause(mut self, f: impl FnOnce(Error) -> Error) -> Error {
        self.map_cause_in_place(f);
        self
    }

    /// [`map_cause`](Error::map_cause) on the error where it stands: the wrappers are never taken
    /// apart, only the cause is moved out, mapped and put back.
    fn map_cause_in_place(&mut self, f: impl FnOnce(Error) -> Error) {
        match self {
            wrapper!(source) => source.map_cause_in_place(f),
            cause => {
                // Stands in for the cause for the length of `f`, which owns it meanwhile.
                let vacated = Error::os(
                    "map_cause: the cause is with its mapper",
                    std::io::Error::other("vacated"),
                );
                let moved = std::mem::replace(cause, vacated);
                *cause = f(moved);
            }
        }
    }

    /// What the daemon's logs gained during the failed start this error tells of, where goetia read them: the
    /// [`WithLogTail`](Error::WithLogTail) that this error is, or carries as a cause.
    pub fn log_tail(&self) -> Option<&LogTail> {
        find(self, &|e| match e.downcast_ref::<Error>() {
            Some(Error::WithLogTail { log, .. }) => Some(log),
            _ => None,
        })
    }

    /// The first OS error code this error carries; the search order is `report::os_error_in`'s.
    pub fn raw_os_error(&self) -> Option<i32> {
        report::os_error_in(self)
    }

    /// The failed read and its recovery, when this error's [`cause`](Error::cause) is an
    /// [`Undetermined`](Error::Undetermined); any other error comes back as it is. The wrappers
    /// stay around the read. Only the launchd and SCM `list` scans take an `Undetermined` apart.
    #[cfg(any(target_os = "macos", windows, test))]
    pub(crate) fn into_undetermined(self) -> std::result::Result<(Box<Error>, Hint<'static>), Error> {
        let Error::Undetermined { recovery, .. } = self.cause() else {
            return Err(self);
        };
        let recovery = recovery.clone();
        let read = self.map_cause(|cause| match cause {
            Error::Undetermined { reason, .. } => *reason,
            other => other,
        });
        Ok((Box::new(read), recovery))
    }

    /// The failures of `errors` in one error: `None` for none, the error itself for one, and for
    /// more nested [`Both`](Error::Both)s in the order given. How every caller that tries each of
    /// several things and reports what failed folds them.
    pub(crate) fn both_all(errors: impl IntoIterator<Item = Error>) -> Option<Error> {
        errors.into_iter().reduce(|first, then| Error::Both {
            first: Box::new(first),
            then: Box::new(then),
        })
    }

    /// What clears this failure, each a sentence of its own, in the order to try them. The errors this one carries have
    /// their own. [`report`](Error::report) prints all of them after the chain, and the CLI each on its own line; an
    /// error's [`Display`](fmt::Display) leaves its own out.
    ///
    /// Exhaustive on purpose, like [`is_indeterminate`](Error::is_indeterminate).
    pub fn hints(&self) -> Vec<Hint<'_>> {
        match self {
            Error::Undetermined { recovery, .. } => vec![recovery.clone()],
            Error::Foreign { recovery, .. } => vec![recovery.hint.clone()],
            Error::StopUnconfirmed { hints, .. }
            | Error::WaitTimeout { hints, .. }
            | Error::ProcessWaitTimeout { hints, .. }
            | Error::RequestInDoubt { hints, .. }
            | Error::Step { hints, .. }
            | Error::DirectoryRefused { hints, .. }
            | Error::RunUnrecorded { hints, .. }
            | Error::Invalid { hints, .. }
            | Error::BareCommand { hints, .. } => hints.clone(),
            Error::ConcurrentChange { .. } | Error::TaskContradiction { .. } => {
                vec![Hint::new("Run the command again")]
            }
            Error::QuarantineStranded { occupied, .. } => vec![Hint::new(format!(
                "Compare the two files, leave the right one at {} and delete the other",
                occupied.display()
            ))],
            Error::AmbiguousInstall { .. } => vec![Hint::new("Remove one of them, then run the command again")],
            Error::NotStarted {
                id,
                account: StartAccount::Launch(LaunchEnd::CannotExecute { .. }),
            } => vec![Hint::new(format!(
                "Check that the file is there, is executable and is built for this Mac, then run `goetia daemon start {id}` \
                 again: launchd does not try again by itself"
            ))],
            Error::LoadedJob { id, kind } => vec![Hint::new(match kind {
                crate::spec::DaemonKind::Service => {
                    format!("Run `goetia daemon stop {id}`, also if it is not running, then install again and start it")
                }
                crate::spec::DaemonKind::Task => stop_then_install(id),
            })],
            Error::RetypeRunning { id, .. } | Error::AccountChangeRunning { id } => {
                vec![Hint::new(stop_then_install(id))]
            }
            Error::MarkedForDeletion { id, kept_by } => vec![match kept_by {
                RecordHolder::Service => Hint::new(stop_then_install(id)),
                RecordHolder::Handle => {
                    Hint::new("Close the Services console or any other tool that watches services, then install again")
                }
            }],
            Error::AccountChangeHeld { .. } | Error::RunRecordsHeld { .. } => {
                vec![Hint::new("Wait for that to end, then install again")]
            }
            Error::PasswordRequired { absence, .. } => vec![Hint::new(format!(
                "Set GOETIA_SERVICE_PASSWORD and run the command again{}",
                how_to_be_asked(*absence)
            ))],
            Error::FolderUnsafe { path, role, .. } => role.hints(path),
            Error::FolderNotAsMade { found, .. } => found.hints(),
            Error::FolderNotAsJudged { .. } => vec![Hint::new("Install again to check it as it is now")],
            Error::OwnFolderLink { kind, .. } => vec![Hint::new(match kind {
                OwnFolderKind::Goetia => "Delete the link, run the command again and install every daemon again",
                OwnFolderKind::Runs => "Delete the link and install every task again",
                OwnFolderKind::JustMade => "Delete the link and run the command again",
            })],
            Error::RecordsDirLink { .. } => vec![Hint::new("Uninstall the task, which removes the link")],
            Error::ShimMarkerMissing { .. } => vec![Hint::new("Build it with `goetia::shim::main()`")],
            Error::ShimMarkerVersion { .. } => vec![Hint::new("Build the host again with this version")],
            Error::ShimHostMismatch { .. } => vec![
                Hint::new("Run the install again: the host may have changed while this one waited for the lock"),
                Hint::new("If it happens again, the provider's `preview` and `provide` disagree"),
            ],
            Error::ShimHostLink { .. } => vec![Hint::new("Register the file it leads to")],
            Error::SiblingShimMissing { .. } => vec![Hint::new("Put goetia-shim.exe beside goetia.exe")],
            Error::ShimLockForeign { .. } => {
                vec![Hint::new("End that account's processes that have the lock open")]
            }
            Error::ShimLockDenied { .. } => vec![Hint::new(
                "If the lock is someone else's, end the processes that have it open",
            )],
            Error::LogFolderMissing(missing) => vec![
                Hint::with_commands(
                    format!(
                        "Make it so that only administrators and {} can change it. Run these lines in an elevated \
                         Windows PowerShell, then install again:",
                        missing.account
                    ),
                    &missing.statements,
                ),
                Hint::new(OWN_LOG),
            ],
            Error::AlreadyRunning { id } => {
                vec![Hint::new(format!("Run `goetia daemon stop {id}` to end that run"))]
            }
            Error::StillRunning { id, .. } => vec![
                Hint::new(format!("Run `goetia daemon start {id}` once it has exited")),
                Hint::new(format!(
                    "Or run `goetia daemon restart {id}` without `--timeout 0`, which waits for the exit"
                )),
            ],
            Error::StandinBlocked { .. } => {
                vec![Hint::new("Remove the file, or uninstall without `--no-stop`")]
            }
            Error::Unestablished { id, .. } => vec![status_hint(id)],
            Error::LoadedJobInDoubt { id, restore_failed } | Error::LoadedStateInDoubt { id, restore_failed, .. } => {
                vec![Hint::new(if restore_failed.is_some() {
                    format!(
                        "Check what is on disk first. If `{id}` is installed, run `goetia daemon stop {id}`. Then \
                         install again and start it"
                    )
                } else {
                    format!(
                        "If `{id}` is installed, run `goetia daemon stop {id}` first. Then install again and start it"
                    )
                })]
            }
            Error::StaleJobBootedOut { .. } => vec![Hint::new("Install again")],
            Error::ServiceImageUnreadable { .. } => vec![Hint::new(
                "An administrator must make each named service's registry key readable, or let SCM query it \
                 (`SERVICE_QUERY_CONFIG`)",
            )],
            Error::StopActionUnreadable { .. } => vec![Hint::new(
                "Pass `--timeout <duration>` or `--no-timeout` to name the wait yourself",
            )],
            Error::KeptAlive { .. } => vec![Hint::new(
                "Uninstall it without `--no-stop`, from a process outside the job",
            )],
            Error::PromptFailed { .. } => vec![Hint::new("Set GOETIA_SERVICE_PASSWORD and run the command again")],
            Error::TaskPasswordRejected { .. } => vec![Hint::new(
                "The account rejected the password. If the password came from GOETIA_SERVICE_PASSWORD, set the \
                 variable to the account's password. Run the command again to retry this task",
            )],
            Error::ServiceLogonFailed { source, .. } if has_no_account(&**source) => vec![Hint::new(
                "If the account was deleted, create it, then uninstall the daemon and install it again. Or give the \
                 daemon another `user:` and install it",
            )],
            Error::ServiceLogonFailed { .. } => vec![Hint::new(
                "The account could not log on: the password may be wrong, or the account may lack the right to log \
                 on as a service or be disabled, locked out or expired. A service keeps the password it was installed \
                 with: if that is wrong, uninstall the daemon and install it again with the right one, correcting \
                 GOETIA_SERVICE_PASSWORD first if the password came from it",
            )],
            Error::AccountLookup {
                what: AccountFault::UidOnWindows { .. },
            } => vec![Hint::new("Use `user.name`, or `user.id` with a SID")],
            Error::StartUnconfirmed { id, doubt } => match doubt {
                StartDoubt::HeldBack => vec![Hint::new(format!(
                    "Run `launchctl print system/{id}` to see what launchd says of it"
                ))],
                StartDoubt::ExitCode78 { .. }
                | StartDoubt::Unreadable(_)
                | StartDoubt::OtherEnd(_)
                | StartDoubt::NoState
                | StartDoubt::Unloaded => Vec::new(),
            },
            Error::Kept(kept) => kept.hints(),
            Error::Os { .. }
            | Error::RawOs { .. }
            | Error::Command { .. }
            | Error::Spawn { .. }
            | Error::InstalledUnreadable { .. }
            | Error::Both { .. }
            | Error::NotStarted { .. }
            | Error::Diagnosed { .. }
            | Error::WithLogTail { .. }
            | Error::KillUnconfirmed { .. }
            | Error::PutBackBlocked { .. }
            | Error::InvalidPassword { .. }
            | Error::PromptCancelled { .. }
            | Error::PromptInterrupted { .. }
            | Error::UnsupportedManager { .. }
            | Error::NotEnqueued { .. }
            | Error::IncompleteAnswer { .. }
            | Error::UnitNotLoaded { .. }
            | Error::Reservation { .. }
            | Error::NotADirectory { .. }
            | Error::TaskFolderKept { .. }
            | Error::NoShimProvider
            | Error::ShimPathRelative { .. }
            | Error::ShimHostMissing { .. }
            | Error::ShimNotEmbedded
            | Error::EnvFile { .. }
            | Error::Interpolate { .. }
            | Error::Yaml(_)
            | Error::Blob { .. }
            | Error::NotInstalled { .. }
            | Error::NotRunning { .. }
            | Error::NotATask { .. }
            | Error::RunRecordsTakenOver { .. }
            | Error::RunStateUnknown { .. }
            | Error::RunNotStarted { .. }
            | Error::NoManager { .. }
            | Error::ElevationRequired { .. }
            | Error::UnsupportedPlatform { .. }
            | Error::AccountLookup { .. }
            | Error::StartJudgedWithoutBlob { .. }
            | Error::ProcessExitUnconfirmed { .. }
            | Error::ProcessNotHeld { .. }
            | Error::ManagerUnreadAfterOpenRefused { .. }
            | Error::OutputAlsoFailed { .. }
            | Error::AlreadyExists { .. } => Vec::new(),
        }
    }

    /// Whether what [`report`](Error::report) writes up to its first `; then: ` names the daemon `id` as goetia names
    /// one, so that a line which says so too would name it twice. A variant that quotes something else (an account, a
    /// unit, a command) does not name a daemon, whatever that is called: only the free text of [`Os`](Error::Os) and
    /// [`Step`](Error::Step), of the note of a [`RequestInDoubt`](Error::RequestInDoubt), and of a context an OS
    /// failure is told in, is searched for the id. What a child, the OS or a log says, and the
    /// [`hints`](Error::hints), never count.
    ///
    /// Exhaustive on purpose, like [`is_indeterminate`](Error::is_indeterminate).
    #[cfg(feature = "cli")]
    pub(crate) fn names_daemon(&self, id: &str) -> bool {
        let own = match self {
            Error::InstalledUnreadable { id: named, .. }
            | Error::ConcurrentChange { id: named, .. }
            | Error::QuarantineStranded { id: named, .. }
            | Error::AmbiguousInstall { id: named, .. }
            | Error::NotStarted { id: named, .. }
            | Error::StartUnconfirmed { id: named, .. }
            | Error::StopUnconfirmed { id: named, .. }
            | Error::LoadedJob { id: named, .. }
            | Error::NotInstalled { id: named, .. }
            | Error::Foreign { id: named, .. }
            | Error::Undetermined { id: named, .. }
            | Error::WaitTimeout { id: named, .. }
            | Error::ProcessWaitTimeout { id: named, .. }
            | Error::NotRunning { id: named, .. }
            | Error::NotATask { id: named, .. }
            | Error::AlreadyRunning { id: named, .. }
            | Error::StillRunning { id: named, .. }
            | Error::RetypeRunning { id: named, .. }
            | Error::MarkedForDeletion { id: named, .. }
            | Error::AccountChangeRunning { id: named, .. }
            | Error::AccountChangeHeld { id: named, .. }
            | Error::RunRecordsHeld { id: named, .. }
            | Error::RunRecordsTakenOver { id: named, .. }
            | Error::StandinBlocked { id: named, .. }
            | Error::KeptAlive { id: named, .. }
            | Error::RunStateUnknown { id: named, .. }
            | Error::RunNotStarted { id: named, .. }
            | Error::RunUnrecorded { id: named, .. }
            | Error::Unestablished { id: named, .. }
            | Error::LoadedJobInDoubt { id: named, .. }
            | Error::LoadedStateInDoubt { id: named, .. }
            | Error::StaleJobBootedOut { id: named, .. }
            | Error::ProcessExitUnconfirmed { id: named, .. }
            | Error::ProcessNotHeld { id: named, .. }
            | Error::OutputAlsoFailed { id: named, .. }
            | Error::ServiceLogonFailed { service: named, .. }
            | Error::ServiceImageUnreadable { name: named, .. }
            | Error::Invalid { daemon: named, .. } => named == id,
            Error::LogFolderMissing(missing) => missing.daemon == id,
            // Its text is led by the daemon only where it names a block or `.env`.
            Error::BareCommand { daemon, lead, .. } => daemon == id && !lead.is_empty(),
            Error::StartJudgedWithoutBlob {
                id: named, judged_as, ..
            } => match judged_as {
                crate::spec::Protocol::Plain => named == id,
                // Its text says "its spec blob".
                crate::spec::Protocol::Native => false,
            },
            Error::Os { what, .. } | Error::Step { what, .. } => report::quotes(what, id),
            Error::RequestInDoubt { note, .. } => note.as_deref().is_some_and(|note| report::quotes(note, id)),
            Error::Kept(kept) => return kept.names_daemon(id),
            Error::Both { first, .. } => return first.names_daemon(id),
            Error::WithLogTail { failed, .. } => return failed.names_daemon(id),
            Error::Diagnosed { .. }
            | Error::Reservation { .. }
            | Error::RawOs { .. }
            | Error::Command { .. }
            | Error::Spawn { .. }
            | Error::KillUnconfirmed { .. }
            | Error::PutBackBlocked { .. }
            | Error::InvalidPassword { .. }
            | Error::PasswordRequired { .. }
            | Error::PromptCancelled { .. }
            | Error::PromptInterrupted { .. }
            | Error::PromptFailed { .. }
            | Error::UnsupportedManager { .. }
            | Error::NotEnqueued { .. }
            | Error::IncompleteAnswer { .. }
            | Error::UnitNotLoaded { .. }
            | Error::NotADirectory { .. }
            | Error::TaskPasswordRejected { .. }
            | Error::TaskFolderKept { .. }
            | Error::TaskContradiction { .. }
            | Error::DirectoryRefused { .. }
            | Error::FolderUnsafe { .. }
            | Error::FolderNotAsMade { .. }
            | Error::FolderNotAsJudged { .. }
            | Error::OwnFolderLink { .. }
            | Error::RecordsDirLink { .. }
            | Error::ShimMarkerMissing { .. }
            | Error::ShimMarkerVersion { .. }
            | Error::NoShimProvider
            | Error::ShimHostMismatch { .. }
            | Error::ShimPathRelative { .. }
            | Error::ShimHostLink { .. }
            | Error::ShimHostMissing { .. }
            | Error::ShimNotEmbedded
            | Error::SiblingShimMissing { .. }
            | Error::ShimLockForeign { .. }
            | Error::ShimLockDenied { .. }
            | Error::StopActionUnreadable { .. }
            | Error::EnvFile { .. }
            | Error::Interpolate { .. }
            | Error::Yaml(_)
            | Error::Blob { .. }
            | Error::NoManager { .. }
            | Error::ElevationRequired { .. }
            | Error::UnsupportedPlatform { .. }
            | Error::AccountLookup { .. }
            | Error::ManagerUnreadAfterOpenRefused { .. }
            | Error::AlreadyExists { .. } => false,
        };
        own || std::error::Error::source(self).is_some_and(|source| report::names_daemon(source, id))
    }

    /// The message `Display` writes with errors set inside it, which `report` writes as it writes any
    /// error, so as to collect their hints, or with words that are not goetia's at its start or end;
    /// `None` for an error whose `Display` is its own text. Where it is `Some`, none of the errors in it is the `source`. A [`Kept`](Error::Kept) error has none of
    /// its own: [`parts`](report::parts) reads the error it holds.
    ///
    /// The one place the shape of such a variant is stated: its `#[error]` is `"{}", Written(self)`, so
    /// its text is these pieces, and [`parts`](report::parts) reads them. Exhaustive on purpose, like
    /// [`is_indeterminate`](Error::is_indeterminate): a new variant must be classified here before it
    /// compiles.
    pub(crate) fn pieces(&self) -> Option<Pieces<'_>> {
        match self {
            Error::Both { first, then } => Some(both_message(first, then)),
            Error::StaleJobBootedOut { id, path, found } => Some(stale_job_booted_out(id, path, found)),
            Error::LoadedStateInDoubt {
                id,
                read_failed,
                restore_failed,
            } => Some(loaded_state_in_doubt(id, read_failed, restore_failed.is_some())),
            Error::StartJudgedWithoutBlob {
                id, judged_as, blob, ..
            } => Some(start_judged_without_blob_message(id, *judged_as, blob)),
            Error::ProcessExitUnconfirmed {
                id, terminate_failed, ..
            } => Some(process_exit_unconfirmed_message(id, terminate_failed)),
            Error::ProcessNotHeld { id, hold_failed, .. } => Some(process_not_held_message(id, hold_failed)),
            Error::ManagerUnreadAfterOpenRefused { pid, open_refused, .. } => {
                Some(manager_unread_after_open_refused_message(*pid, open_refused))
            }
            Error::OutputAlsoFailed { id, shown, .. } => Some(output_also_failed_message(id, shown)),
            Error::NotStarted { id, account } => Some(not_started_message(id, account)),
            Error::StartUnconfirmed { id, doubt } => Some(start_unconfirmed_message(id, doubt)),
            Error::WithLogTail { failed, .. } => Some(Pieces::new().cause(&**failed)),
            Error::Diagnosed { finding, code, refusal } => Some(diagnosed_message(finding, *code, refusal)),
            Error::AccountLookup { what } => Some(what.pieces()),
            Error::RawOs { os } => Some(raw_os_message(os)),
            Error::FolderNotAsMade { path, found } => Some(folder_not_as_made_message(path, found)),
            Error::NotEnqueued { request, diagnostic } => Some(not_enqueued_message(request, diagnostic.as_deref())),
            Error::EnvFile { path, line, message } => Some(path_message(path).text(format!(":{line}: {message}"))),
            Error::Interpolate { path, message } => {
                Some(Pieces::new().quoted(path.as_str()).text(format!(": {message}")))
            }
            // The library's words. Its `Display` stays transparent, which gives it the library's `source()` too.
            Error::Yaml(e) => Some(Pieces::new().text("the manifest is not valid: ").quoted(e.to_string())),
            Error::ProcessWaitTimeout {
                id,
                pid,
                waited,
                terminate_failed,
                note,
                ..
            } => Some(process_wait_timeout_message(
                id,
                *pid,
                *waited,
                terminate_failed.as_deref(),
                note,
            )),
            Error::Os { .. }
            | Error::Command { .. }
            | Error::Spawn { .. }
            | Error::Step { .. }
            | Error::InstalledUnreadable { .. }
            | Error::ServiceImageUnreadable { .. }
            | Error::StopActionUnreadable { .. }
            | Error::ConcurrentChange { .. }
            | Error::QuarantineStranded { .. }
            | Error::AmbiguousInstall { .. }
            | Error::StopUnconfirmed { .. }
            | Error::KillUnconfirmed { .. }
            | Error::LoadedJob { .. }
            | Error::PutBackBlocked { .. }
            | Error::InvalidPassword { .. }
            | Error::PasswordRequired { .. }
            | Error::PromptCancelled { .. }
            | Error::PromptInterrupted { .. }
            | Error::PromptFailed { .. }
            | Error::UnsupportedManager { .. }
            | Error::IncompleteAnswer { .. }
            | Error::UnitNotLoaded { .. }
            | Error::Reservation { .. }
            | Error::NotADirectory { .. }
            | Error::DirectoryRefused { .. }
            | Error::TaskFolderKept { .. }
            | Error::TaskPasswordRejected { .. }
            | Error::TaskContradiction { .. }
            | Error::ServiceLogonFailed { .. }
            | Error::FolderUnsafe { .. }
            | Error::FolderNotAsJudged { .. }
            | Error::OwnFolderLink { .. }
            | Error::RecordsDirLink { .. }
            | Error::ShimMarkerMissing { .. }
            | Error::ShimMarkerVersion { .. }
            | Error::NoShimProvider
            | Error::ShimHostMismatch { .. }
            | Error::ShimPathRelative { .. }
            | Error::ShimHostLink { .. }
            | Error::ShimHostMissing { .. }
            | Error::ShimNotEmbedded
            | Error::SiblingShimMissing { .. }
            | Error::ShimLockForeign { .. }
            | Error::ShimLockDenied { .. }
            | Error::Invalid { .. }
            | Error::BareCommand { .. }
            | Error::Blob { .. }
            | Error::NotInstalled { .. }
            | Error::Foreign { .. }
            | Error::Undetermined { .. }
            | Error::WaitTimeout { .. }
            | Error::NotRunning { .. }
            | Error::NotATask { .. }
            | Error::AlreadyRunning { .. }
            | Error::StillRunning { .. }
            | Error::RetypeRunning { .. }
            | Error::MarkedForDeletion { .. }
            | Error::AccountChangeRunning { .. }
            | Error::AccountChangeHeld { .. }
            | Error::RunRecordsHeld { .. }
            | Error::RunRecordsTakenOver { .. }
            | Error::StandinBlocked { .. }
            | Error::KeptAlive { .. }
            | Error::RunStateUnknown { .. }
            | Error::RunNotStarted { .. }
            | Error::RunUnrecorded { .. }
            | Error::Unestablished { .. }
            | Error::RequestInDoubt { .. }
            | Error::LoadedJobInDoubt { .. }
            | Error::NoManager { .. }
            | Error::ElevationRequired { .. }
            | Error::UnsupportedPlatform { .. }
            | Error::LogFolderMissing(_)
            | Error::AlreadyExists { .. }
            | Error::Kept(_) => None,
        }
    }

    /// The error and its causes, joined as `context: cause: cause`, then the [`hints`](Error::hints)
    /// found along the chain, outermost first, each as `. hint`, or ` hint` after words that end in
    /// `.`, `!` or `?`; a [`Both`](Error::Both) prints as `first; then: then`. What the CLI prints: [`Display`](fmt::Display) alone is the outermost
    /// context. The control and direction characters of what an error quotes are written as
    /// `\u{XXXX}`, as the CLI's other human sinks write them; a child's stderr keeps its line feeds
    /// and tabs.
    pub fn report(&self) -> impl fmt::Display + '_ {
        Report {
            error: self,
            escaped: true,
        }
    }

    /// [`report`](Error::report) with every character as it is: the exact text for `--json`.
    #[cfg(any(feature = "cli", test))]
    pub(crate) fn report_unescaped(&self) -> impl fmt::Display + '_ {
        Report {
            error: self,
            escaped: false,
        }
    }

    /// Writes [`report`](Error::report) into `out`, which decides how it is escaped.
    #[cfg_attr(not(feature = "cli"), allow(dead_code))]
    pub(crate) fn write_report(&self, out: &mut Sink) -> fmt::Result {
        report::write_report(self, out)
    }

    /// The error a snapshot kept, handed out again: what each verb that reads a blob that will not
    /// decode returns for it.
    pub(crate) fn kept(kept: &Arc<Error>) -> Error {
        Error::Kept(Arc::clone(kept))
    }

    /// This error, or the error it hands out if it is a [`Kept`](Error::Kept) one.
    pub(crate) fn unkept(&self) -> &Error {
        match self {
            Error::Kept(kept) => kept.unkept(),
            other => other,
        }
    }

    /// The diagnostic of a failed [`Command`](Error::Command), which `Display` leaves out. A
    /// [`Kept`](Error::Kept) error answers as the error it holds.
    pub(crate) fn stderr(&self) -> Option<&str> {
        match self {
            Error::Command { stderr, .. } => Some(stderr),
            Error::Kept(kept) => kept.stderr(),
            _ => None,
        }
    }

    /// A [`RequestInDoubt`](Error::RequestInDoubt) with `context` said ahead of any note it
    /// already has, and `more` after its hints: what the caller that holds it knows of the request, and what to do. Any
    /// other error is returned as it is.
    #[cfg(any(feature = "cli", target_os = "linux", test))]
    pub(crate) fn in_doubt_context(self, context: String, more: Vec<Hint<'static>>) -> Self {
        match self {
            Error::RequestInDoubt {
                request,
                reached,
                note,
                mut hints,
                source,
            } => Error::RequestInDoubt {
                request,
                reached,
                note: Some(match note {
                    Some(note) => format!("{context}: {note}"),
                    None => context,
                }),
                hints: {
                    hints.extend(more);
                    hints
                },
                source,
            },
            e => e,
        }
    }

    /// A metadata blob that is not usable, for a reason that is goetia's own to state.
    pub(crate) fn blob(message: impl Into<String>) -> Self {
        Error::Blob {
            message: message.into(),
            source: None,
        }
    }

    /// A metadata blob that is not usable because `source` failed to decode it.
    pub(crate) fn blob_from(
        message: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Error::Blob {
            message: message.into(),
            source: Some(Arc::new(source)),
        }
    }

    /// An OS call failed with no path to name.
    pub(crate) fn os(what: impl Into<String>, source: impl Into<BoxError>) -> Self {
        Error::Os {
            what: what.into(),
            path: None,
            source: source.into(),
        }
    }

    /// `command` exited unsuccessfully with `status`, having written `stderr`.
    pub(crate) fn command(command: impl Into<String>, status: std::process::ExitStatus, stderr: &[u8]) -> Self {
        Error::Command {
            command: command.into(),
            status,
            stderr: String::from_utf8_lossy(stderr).trim().to_string(),
        }
    }

    /// `command` could not be run, or its run was lost.
    pub(crate) fn spawn(command: impl Into<String>, source: impl Into<BoxError>) -> Self {
        Error::Spawn {
            command: command.into(),
            source: source.into(),
        }
    }

    /// An OS call failed on `path`.
    pub(crate) fn os_at(what: impl Into<String>, path: impl Into<PathBuf>, source: impl Into<BoxError>) -> Self {
        Error::Os {
            what: what.into(),
            path: Some(path.into()),
            source: source.into(),
        }
    }
}

/// One thing to do about an [`Error`], and the commands it names, if it says to run some: sentences without the last
/// one's period, which is added where the hint is printed as a line of its own or followed by another. `Display` writes
/// the text as held, and each command on a line of its own, indented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint<'a> {
    text: Cow<'a, str>,
    commands: Cow<'a, [String]>,
}

impl<'a> Hint<'a> {
    /// The hint that says `text`, whose closing period is dropped.
    pub fn new(text: impl Into<Cow<'a, str>>) -> Self {
        let mut text = text.into();
        if text.ends_with('.') {
            match &mut text {
                Cow::Borrowed(text) => *text = &text[..text.len() - 1],
                Cow::Owned(text) => drop(text.pop()),
            }
        }
        Hint {
            text,
            commands: Cow::Borrowed(&[]),
        }
    }

    /// The hint that says `text`, which ends with a colon, and then `commands`.
    fn with_commands(text: impl Into<Cow<'a, str>>, commands: &'a [String]) -> Self {
        Hint {
            commands: commands.into(),
            ..Hint::new(text)
        }
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn commands(&self) -> &[String] {
        &self.commands
    }

    /// The hint with nothing borrowed.
    pub(crate) fn owned(&self) -> Hint<'static> {
        Hint {
            text: Cow::Owned(self.text.to_string()),
            commands: Cow::Owned(self.commands.to_vec()),
        }
    }
}

impl<'a> From<&'a str> for Hint<'a> {
    fn from(text: &'a str) -> Self {
        Hint::new(text)
    }
}

impl From<String> for Hint<'_> {
    fn from(text: String) -> Self {
        Hint::new(text)
    }
}

impl fmt::Display for Hint<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)?;
        statement_lines(&self.commands).fmt(f)
    }
}

/// The command that installs `id` over what is there, in the middle of a sentence. It names the manifest, since `install`
/// takes the one in the current directory where it is told none, and that can be another daemon's.
#[cfg(any(feature = "cli", windows))]
pub(crate) fn force_install(id: &str) -> String {
    format!("`goetia daemon install --force` with the manifest of `{id}`")
}

/// How to see what became of `id`.
pub(crate) fn status_hint(id: &str) -> Hint<'static> {
    Hint::new(format!("Run `goetia daemon status {id}` to see its state"))
}

fn stop_then_install(id: &str) -> String {
    format!("Run `goetia daemon stop {id}`, then install again")
}

pub(crate) const OWN_LOG: &str = "Or remove `logs:` to use goetia's own log";

/// What [`Error::LogFolderMissing`] knows: `missing` is the first folder of `log`'s that does not exist, and
/// `statements` make it and each missing folder below it so that only administrators and `account` can change them.
/// The hint that says to run the statements prints each on a line of its own, indented.
#[derive(Debug)]
pub struct MissingLogFolder {
    pub daemon: String,
    pub log: PathBuf,
    pub missing: PathBuf,
    pub account: String,
    pub statements: Vec<String>,
}

/// What [`Error::FolderNotAsMade`] found where a folder of goetia's own is to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnFolderFound {
    /// A link, or something that is no folder, whatever its owner and permissions: no command mends it.
    NotAFolder,
    /// A folder whose owner or permissions are not those goetia gives it.
    Folder {
        /// What differs, a line each.
        differences: Vec<String>,
        remedy: OwnFolderRemedy,
    },
    /// A folder whose owner and permissions goetia may not read (access denied). It is always moved aside: goetia
    /// cannot tell who has a hold on it.
    Unreadable {
        /// The command that renames the folder.
        command: String,
    },
}

impl OwnFolderFound {
    /// What to do about the folder. Its command comes last.
    fn hints(&self) -> Vec<Hint<'_>> {
        /// What the command that moves a folder aside comes after.
        fn move_aside(command: &String) -> [Hint<'_>; 2] {
            [
                Hint::new(
                    "The logs and run records are kept in the moved folder. Other accounts may still be able to read or \
                     change them, so make sure they have not been tampered with before you rely on them, and delete the \
                     folder when you no longer need it",
                ),
                Hint::with_commands(
                    "First stop every daemon that goetia installed, as Windows does not rename a folder while something \
                     in it is open. Then run the command below in an elevated Command Prompt or PowerShell, and then \
                     `goetia daemon install` for every daemon:",
                    std::slice::from_ref(command),
                ),
            ]
        }

        match self {
            OwnFolderFound::NotAFolder => vec![
                Hint::new(
                    "Delete the link or file itself, not what a link leads to, and run the command again: goetia makes \
                     the folder",
                ),
                Hint::new("Then install every daemon again: only its own install makes what goetia keeps for it there"),
            ],
            OwnFolderFound::Folder {
                remedy: OwnFolderRemedy::TakeOver { command },
                ..
            } => vec![
                Hint::new(
                    "An older goetia may have made the folder this way, or somebody changed it. First make sure the \
                     folder has not been tampered with: that it is still a folder and not a link, and that nothing is in \
                     it that you do not expect",
                ),
                Hint::with_commands(
                    "Then run this command in an elevated Command Prompt or PowerShell. Until it is done, other accounts \
                     may still be able to change the folder, so look again after it, and only then run the goetia \
                     command again. The command gives the folder goetia's owner and permissions, and keeps the logs and \
                     records in it:",
                    std::slice::from_ref(command),
                ),
            ],
            OwnFolderFound::Folder {
                remedy: OwnFolderRemedy::MoveAside { command },
                ..
            } => std::iter::once(Hint::new(
                "An older goetia may have made the folder this way, or somebody changed it. Another account may have put \
                 something in the folder, or in the `logs` or `runs` in it, or have it open, and new permissions would \
                 not take that back. So move the folder aside, and goetia makes a new one",
            ))
            .chain(move_aside(command))
            .collect(),
            OwnFolderFound::Unreadable { command } => [
                Hint::new(
                    "If you did not run goetia as an administrator, do that first: a folder goetia made lets every \
                     administrator read them",
                ),
                Hint::new("Otherwise move the folder aside, and goetia makes a new one"),
            ]
            .into_iter()
            .chain(move_aside(command))
            .collect(),
        }
    }
}

/// What a refused folder of goetia's own takes, by whether another account may have a hold on it: something of its own in
/// it, or it open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnFolderRemedy {
    /// None is taken to: the folder is like a `Goetia` that goetia 0.4.0 left, and the command gives it goetia's owner
    /// and permissions.
    TakeOver { command: String },
    /// One may, as in any other folder: the command renames the folder, and goetia makes a new one.
    MoveAside { command: String },
}

/// What an object that [`Error::FolderUnsafe`] refuses is for, which decides what to do. Its `Display` is what the
/// account could do, after "so it could".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderRole {
    /// What the shim, which runs as `LocalSystem`, is read from, or what goetia reads back.
    Shim,
    /// The path of the `logs:` of a daemon that runs as `daemon`, whose shim appends to it.
    DaemonLog {
        /// The name of the account the daemon runs as.
        daemon: String,
        /// What was refused, which decides what to do instead.
        refused: LogRefusal,
    },
}

/// Which folder goetia made [`Error::OwnFolderLink`] found to be a link, which decides what to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnFolderKind {
    /// `Goetia`, which holds every task's records directory and the default logs: the command makes the folder again,
    /// and each daemon is without its own until it is installed again.
    Goetia,
    /// `runs`, which holds every task's records directory: deleting the link leaves each task without one until it is
    /// installed again.
    Runs,
    /// A folder this command made, one of a chain of missing folders, to make the next in: running the command again
    /// makes it again. Every such chain (goetia's folders, a shim's folder) grants write to SYSTEM and Administrators
    /// alone (`Descriptor::for_folder`, `Descriptor::for_logs`), so the permission check of the run again passes the
    /// folders it made before; a daemon's `logs:` folders are made otherwise.
    JustMade,
}

/// What of a daemon's own `logs:` path [`Error::FolderUnsafe`] refused, which decides what to do instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogRefusal {
    /// The owner or an entry of an object on the way to the log, of the log's folder or of the log. A new folder,
    /// made by the commands install prints for a missing one, passes, except under a refused folder that is there
    /// above the missing one: no folder made in it passes.
    Permissions,
    /// The volume keeps no permissions.
    Volume,
}

impl fmt::Display for FolderRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FolderRole::Shim => f.write_str("replace what goetia keeps in it"),
            FolderRole::DaemonLog { daemon, .. } => write!(
                f,
                "point the log of the daemon, which runs as {daemon}, at any file {daemon} can write"
            ),
        }
    }
}

impl FolderRole {
    /// What to do about the refused object at `path`.
    fn hints(&self, path: &Path) -> Vec<Hint<'static>> {
        match self {
            FolderRole::Shim => vec![Hint::new(format!("Fix the permissions of {}", path.display()))],
            // No command for what is there: one right for every existing folder would need a model of Windows'
            // access check. A folder made by the commands for a missing one passes.
            FolderRole::DaemonLog { refused, .. } => vec![
                Hint::new(match refused {
                    LogRefusal::Permissions => {
                        "Name a `logs:` path in a folder of its own that does not exist yet (install prints the \
                         commands that make it), in folders that account cannot change"
                    }
                    LogRefusal::Volume => "Put `logs:` on an NTFS volume, which keeps permissions",
                }),
                Hint::new(OWN_LOG),
            ],
        }
    }
}

/// Why a `PasswordPrompt` gave no password.
#[derive(Debug, thiserror::Error)]
pub enum PromptError {
    /// The person cancelled: this account goes without a password, and the command goes on.
    #[error("the prompt was cancelled")]
    Cancelled,
    /// The person interrupted: the whole command stops.
    #[error("the prompt was interrupted")]
    Interrupted,
    /// The prompt could not ask.
    #[error("the prompt failed")]
    Failed(#[source] BoxError),
}

/// Why nobody was asked for the password of [`Error::PasswordRequired`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAbsence {
    /// Nothing can ask: the manager was given no prompt (a library caller), or the command has no flag to ask.
    NoPrompt,
    /// The command was told not to ask: `--no-interactive`.
    Declined,
    /// The command had no console to ask on: stdin is not one. stderr is a terminal.
    NoConsole,
    /// stdin is a console, but stderr, where the prompt is drawn, is not a terminal.
    StderrRedirected,
    /// stdin is not a console, and stderr is not a terminal.
    NoConsoleAndStderrRedirected,
    /// stdin is a console and stderr a terminal, but the console has no window, so likely nobody sees a prompt there;
    /// `--interactive` was not given.
    NoConsoleWindow,
    /// `--no-interactive`, and no console, one with no window, or one whose stderr is not a terminal.
    DeclinedWithoutConsole,
}

/// How [`Error::PasswordRequired`]'s hint ends for `absence`: the other way to give the password, or nothing.
fn how_to_be_asked(absence: PromptAbsence) -> &'static str {
    match absence {
        PromptAbsence::NoPrompt | PromptAbsence::DeclinedWithoutConsole => "",
        PromptAbsence::Declined => ", or run it without `--no-interactive` to be asked for it",
        PromptAbsence::NoConsole => ", or run it from a console to be asked for it",
        PromptAbsence::StderrRedirected => ", or run it without redirecting stderr to be asked for it",
        PromptAbsence::NoConsoleAndStderrRedirected => {
            ", or run it from a console without redirecting stderr to be asked for it"
        }
        PromptAbsence::NoConsoleWindow => {
            ", or run it in a console window, or with `--interactive`, to be asked for it"
        }
    }
}

/// What `install`'s put-back found at the plist's path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutBackFound {
    /// Nothing: the plist was removed or moved.
    Gone,
    /// A plist other than the one `install` wrote.
    Replaced,
}

/// What `install` found where it was about to create a plist ([`Error::StaleJobBootedOut`]).
#[derive(Debug)]
pub enum Occupant {
    File,
    Directory,
    Symlink,
    /// A device, socket or the like.
    Special,
    /// The path could not be inspected. The error is part of the message, not the error's
    /// [`source`](std::error::Error::source), which would print it a second time.
    Unreadable(std::io::Error),
}

impl Occupant {
    /// What `Display` renders; the error of an unreadable one is only mentioned in it.
    fn pieces(&self) -> Pieces<'_> {
        let text = match self {
            Occupant::File => "a file",
            Occupant::Directory => "a directory",
            Occupant::Symlink => "a symlink",
            Occupant::Special => "a special file",
            Occupant::Unreadable(e) => {
                return Pieces::new()
                    .text("something that could not be read (")
                    .mentioned(e)
                    .text(")");
            }
        };
        Pieces::new().text(text)
    }
}

impl fmt::Display for Occupant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.pieces().fmt(f)
    }
}

/// [`Error::PutBackBlocked`]'s predicate.
fn put_back_found(found: PutBackFound) -> &'static str {
    match found {
        PutBackFound::Gone => "no longer exists",
        PutBackFound::Replaced => "no longer holds what install wrote",
    }
}

/// How it is known that a service did not start: see [`Error::NotStarted`].
#[derive(Debug)]
pub enum StartAccount {
    /// The manager's own account. goetia adds no claim that no process runs.
    Manager(Box<Error>),
    /// Why launchd did not run the service's program.
    Launch(LaunchEnd),
}

/// Why launchd did not run a service's program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchEnd {
    /// There is no file at `path`, or it is not one that launchd can execute: it has no execute permission, or it is no
    /// program for this Mac's processor. launchd's record does not say which.
    CannotExecute { path: PathBuf },
    /// The service's account `name` does not exist.
    NoAccount { name: String },
}

impl fmt::Display for LaunchEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LaunchEnd::CannotExecute { path } => {
                write!(
                    f,
                    "launchd cannot run {}: it is missing, not executable, or not a program this Mac can run",
                    path.display()
                )
            }
            LaunchEnd::NoAccount { name } => write!(f, "the account `{name}` does not exist"),
        }
    }
}

/// Why [`Error::StartUnconfirmed`] is open.
#[derive(Debug)]
pub enum StartDoubt {
    /// The launch ended with exit code 78: launchd's code for a missing interpreter or `cwd`, which a program can also
    /// exit with. `finding` is what goetia then found wrong.
    ExitCode78 { finding: Option<Finding> },
    /// The manager's record of the launch cannot be read, for this reason.
    Unreadable(Box<Error>),
    /// The launch ended with this, in launchd's words, which do not say whether the program ran.
    OtherEnd(String),
    /// launchd holds the daemon back, for a reason goetia does not know.
    HeldBack,
    /// The state the manager shows does not say whether the program ran.
    NoState,
    /// The daemon was unloaded from launchd during the start, by a `goetia daemon stop` for example. The start did not
    /// load it again.
    Unloaded,
}

/// [`Error::StartUnconfirmed`]'s message.
fn start_unconfirmed_message<'a>(id: &str, doubt: &'a StartDoubt) -> Pieces<'a> {
    let message = Pieces::new().text(format!("`{id}` may not have started: "));
    match doubt {
        StartDoubt::ExitCode78 { finding: Some(finding) } => {
            message.then(finding::coded(finding.pieces(), RefusalCode::Exit(Exit::Code(78))))
        }
        StartDoubt::ExitCode78 { finding: None } => message.text(
            "its launch ended with exit code 78, which launchd also leaves when it cannot run the program (a missing \
             interpreter or `cwd`)",
        ),
        StartDoubt::Unreadable(read_failed) => message.text("its state cannot be read: ").cause(&**read_failed),
        StartDoubt::OtherEnd(words) => message.text(format!(
            "launchd says its launch ended with `{words}`, which does not tell whether the program ran"
        )),
        StartDoubt::HeldBack => message.text("launchd holds it back, for a reason goetia does not know"),
        StartDoubt::NoState => message.text("its state is not established"),
        StartDoubt::Unloaded => message.text(format!(
            "it was unloaded from launchd during the start, by a `goetia daemon stop {id}` for example"
        )),
    }
}

/// [`Error::NotStarted`]'s message.
fn not_started_message<'a>(id: &str, account: &'a StartAccount) -> Pieces<'a> {
    let message = Pieces::new().text(format!("`{id}` did not start: "));
    match account {
        StartAccount::Manager(said) => message.cause(&**said),
        StartAccount::Launch(end) => message.text(end.to_string()),
    }
}

/// [`Error::Diagnosed`]'s message.
fn diagnosed_message<'a>(finding: &'a Finding, code: RefusalCode, refusal: &'a Error) -> Pieces<'a> {
    finding::coded(finding.pieces(), code).hidden(refusal)
}

/// Whether `refusal`, of a logon, is for an account that was not found.
fn has_no_account(refusal: &report::Dyn) -> bool {
    matches!(
        refusal.downcast_ref::<Error>(),
        Some(Error::Diagnosed {
            finding: Finding::AccountNotFound { .. },
            ..
        })
    )
}

/// What a version source reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionReading {
    /// The major version it reported.
    Major(u32),
    /// The text it reported, which has no version goetia can read.
    Unreadable(String),
}

/// [`Error::UnsupportedManager`]'s message: one sentence, with a clause for each of the manager and its
/// client that is below the floor or unreadable.
fn unsupported_manager(client: &VersionReading, manager: &VersionReading) -> String {
    use crate::backend::systemd::SYSTEMD_FLOOR;
    let clause = |reading: &VersionReading, whose: &str, asked: &str| match reading {
        VersionReading::Major(n) if *n >= SYSTEMD_FLOOR => None,
        VersionReading::Major(n) => Some(format!("{whose} is {n}")),
        VersionReading::Unreadable(text) => Some(format!("goetia cannot read the version {asked} reports ({text:?})")),
    };
    let found: Vec<String> = [
        clause(manager, "the running systemd", "the running systemd"),
        clause(client, "the `systemctl` client", "`systemctl --version`"),
    ]
    .into_iter()
    .flatten()
    .collect();
    debug_assert!(
        !found.is_empty(),
        "UnsupportedManager is raised only for a reading below the floor"
    );
    format!(
        "goetia requires systemd {SYSTEMD_FLOOR} or newer, but {}.",
        found.join(" and ")
    )
}

fn path_suffix(path: &Option<PathBuf>) -> String {
    path.as_deref()
        .map(Path::display)
        .map(|p| format!(" {p}"))
        .unwrap_or_default()
}

fn read_at(path: &Option<PathBuf>) -> String {
    path.as_deref()
        .map(Path::display)
        .map(|p| format!(" at {p}"))
        .unwrap_or_default()
}

/// [`Error::NotEnqueued`]'s message, which ends with the client's diagnostic, or says that it gave none.
fn not_enqueued_message<'a>(request: &str, diagnostic: Option<&'a str>) -> Pieces<'a> {
    let message = Pieces::new().text(format!(
        "`{request}` exited 0 without enqueuing a job, so the manager did not act on it"
    ));
    match diagnostic {
        Some(diagnostic) => message.text(": ").quoted(diagnostic),
        None => message.text(" and said nothing about why"),
    }
}

/// The start of a message that begins with `path`.
fn path_message(path: &Path) -> Pieces<'_> {
    Pieces::new().quoted(path.display().to_string())
}

/// [`Error::ShimLockDenied`]'s message.
fn shim_lock_denied(owner: &Option<String>) -> String {
    let (owned_by, unread) = match owner {
        Some(owner) => (format!(", owned by {owner},"), ""),
        None => (String::new(), ". Its owner could not be read"),
    };
    format!(
        "the install lock `Global\\goetia-shim`{owned_by} could not be opened, although goetia has Administrator \
         rights: the lock's permissions, or this process's integrity level or privileges, refuse it{unread}"
    )
}

/// [`Error::RequestInDoubt`]'s message: what goetia knows of how far the
/// request got, and no more.
fn in_doubt(request: &str, reached: bool, note: &Option<String>) -> String {
    let note = note.as_deref().map(|note| format!(": {note}")).unwrap_or_default();
    if reached {
        format!(
            "`{request}` reached the service manager, but goetia lost track of it before its outcome was confirmed{note}"
        )
    } else {
        format!(
            "`{request}` may have started before it failed, so it may or may not have reached the service manager{note}"
        )
    }
}

/// What launchd showed of a job's run when `uninstall --no-stop` was refused ([`Error::KeptAlive`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunReading {
    /// A process, state `running`, or a start launchd has accepted.
    InFlight,
    /// A state not shown to be idle, or a read that showed none: what launchd showed.
    NotRuledOut(String),
}

/// [`Error::KeptAlive`]'s message.
fn kept_alive(id: &str, run: &RunReading) -> String {
    let run = match run {
        RunReading::InFlight => "it has a run in flight".to_string(),
        RunReading::NotRuledOut(shown) => format!("a run cannot be ruled out: {shown}"),
    };
    format!(
        "`{id}` cannot be uninstalled with `--no-stop`: launchd keeps its job alive, and {run}. Nothing was changed"
    )
}

/// How far a `kill` whose outcome is open had got when a wait failed: see [`Error::KillUnconfirmed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillProgress {
    /// The signal was sent; whether the process exited is not established.
    Signalled,
    /// The signal was sent and the process exited; the manager's record of the exit is not confirmed.
    Exited,
    /// The process had exited before it could be opened, so nothing was signalled; the manager's record of
    /// the exit is not confirmed.
    AlreadyGone,
}

/// [`Error::KillUnconfirmed`]'s message: what is known of the process.
fn kill_unconfirmed_message(pid: u32, progress: KillProgress) -> String {
    match progress {
        KillProgress::Signalled => {
            format!("process {pid} was signalled, but goetia could not establish that it exited")
        }
        KillProgress::Exited => format!(
            "process {pid} was signalled and has exited, but goetia could not confirm that the manager recorded it"
        ),
        KillProgress::AlreadyGone => {
            format!("process {pid} had already exited, but goetia could not confirm that the manager recorded it")
        }
    }
}

/// [`Error::Both`]'s message: `first; then: then`, each written as any error is.
fn both_message<'a>(first: &'a Error, then: &'a Error) -> Pieces<'a> {
    Pieces::new().cause(first).text("; then: ").cause(then)
}

/// [`Error::BareCommand`]'s message. With no lead, it has no daemon either.
fn bare_command_message(daemon: &str, program: &str, lead: &str) -> String {
    let lead = match lead {
        "" => String::new(),
        lead => format!("`{daemon}`: {lead}"),
    };
    format!("{lead}cannot resolve command[0] (`{program}`): PATH lookup is not allowed")
}

/// [`Error::LogFolderMissing`]'s message.
fn log_folder_missing(
    MissingLogFolder {
        daemon, log, missing, ..
    }: &MissingLogFolder,
) -> String {
    format!(
        "`logs: {}` of `{daemon}` is in a folder that does not exist ({}), and goetia does not make it",
        log.display(),
        missing.display(),
    )
}

/// `statements`, each on a line of its own after what comes before: only the line breaks are layout, so a statement is
/// escaped as any text is.
pub(crate) fn statement_lines(statements: &[String]) -> Pieces<'_> {
    statements.iter().fold(Pieces::new(), |lines, statement| {
        lines.line_break().quoted(statement.as_str())
    })
}

/// How [`Error::FolderNotAsMade`] starts each difference it lists, which is not how a command starts.
pub(crate) const LISTED_ITEM: &str = "- ";

/// [`Error::FolderNotAsMade`]'s message.
fn folder_not_as_made_message<'a>(path: &Path, found: &'a OwnFolderFound) -> Pieces<'a> {
    let refusal = |why: &str| Pieces::new().text(format!("refusing {}: {why}", path.display()));
    match found {
        OwnFolderFound::NotAFolder => refusal("it is a link or not a folder"),
        OwnFolderFound::Folder { differences, .. } => differences.iter().fold(
            refusal("its owner or permissions are not those goetia gives the folder. What differs:"),
            |lines, difference| lines.line_break().text(LISTED_ITEM).text(difference.as_str()),
        ),
        OwnFolderFound::Unreadable { .. } => refusal("goetia may not read its owner and permissions (access denied)"),
    }
}

/// [`Error::StaleJobBootedOut`]'s message.
fn stale_job_booted_out<'a>(id: &str, path: &Path, found: &'a Occupant) -> Pieces<'a> {
    Pieces::new()
        .text(format!("a loaded job of `{id}` was booted out, but "))
        .then(found.pieces())
        .text(format!(
            " appeared at {} before the plist could be created, so `{id}` is not installed",
            path.display()
        ))
}

/// `lead`, then, if ending a process failed, that it did and `terminate_failed`, then `tail`: how
/// [`Error::ProcessWaitTimeout`] and the notice of a wait for the process say the process is still
/// running because goetia could not end it. The failed terminate is only mentioned.
pub(crate) fn terminating_failed<'a>(
    lead: Pieces<'a>,
    terminate_failed: Option<&'a std::io::Error>,
    tail: impl Into<Cow<'a, str>>,
) -> Pieces<'a> {
    match terminate_failed {
        None => lead,
        Some(e) => lead.text(", and terminating it failed: ").mentioned(e),
    }
    .text(tail)
}

/// The message of [`Error::StartJudgedWithoutBlob`]: `blob` is the unreadable blob's error.
fn start_judged_without_blob_message<'a>(id: &str, judged_as: crate::spec::Protocol, blob: &'a Error) -> Pieces<'a> {
    use crate::spec::Protocol;
    match judged_as {
        Protocol::Native => Pieces::new()
            .text("its spec blob could not be read, so the start was judged as a `protocol: native` service's ("),
        Protocol::Plain => Pieces::new().text(format!(
            "`{id}`'s spec blob could not be read, so the start was judged as a goetia shim's, by the registered image ("
        )),
    }
    .cause(blob)
    .text(")")
}

/// The message of [`Error::ProcessExitUnconfirmed`]: `terminate_failed` is only mentioned.
fn process_exit_unconfirmed_message<'a>(id: &str, terminate_failed: &'a std::io::Error) -> Pieces<'a> {
    terminating_failed(
        Pieces::new().text(format!(
            "`{id}` is stopped, but goetia could not tell that its process exited"
        )),
        Some(terminate_failed),
        ". The wait for it failed",
    )
}

/// The message of [`Error::ProcessNotHeld`]: `hold_failed` is why the process could not be held.
fn process_not_held_message<'a>(id: &str, hold_failed: &'a std::io::Error) -> Pieces<'a> {
    Pieces::new()
        .text(format!("goetia could not hold `{id}`'s process ("))
        .cause(hold_failed)
        .text("), so it could not wait for the process to exit")
}

/// The message of [`Error::ManagerUnreadAfterOpenRefused`]: `open_refused` is only mentioned.
fn manager_unread_after_open_refused_message(pid: u32, open_refused: &std::io::Error) -> Pieces<'_> {
    Pieces::new()
        .text(format!("the process (pid {pid}) could not be opened ("))
        .mentioned(open_refused)
        .text("), and the re-read of what runs the daemon failed")
}

/// The message of [`Error::RawOs`]: `os` is the whole of it, and the cause of the failure it states.
fn raw_os_message(os: &std::io::Error) -> Pieces<'_> {
    Pieces::new().cause(os)
}

/// The message of [`Error::OutputAlsoFailed`]: `shown` is why the output could not be shown.
fn output_also_failed_message<'a>(id: &str, shown: &'a Error) -> Pieces<'a> {
    Pieces::new()
        .text(format!("goetia could not show the output of `{id}` either: "))
        .cause(shown)
}

/// The message of [`Error::ProcessWaitTimeout`]: `terminate_failed` is why goetia's attempt to end
/// the process failed, if it did.
fn process_wait_timeout_message<'a>(
    id: &str,
    pid: u32,
    waited: std::time::Duration,
    terminate_failed: Option<&'a std::io::Error>,
    note: &'a str,
) -> Pieces<'a> {
    terminating_failed(
        Pieces::new().text(format!(
            "`{id}` is stopped, but its process {pid} had not exited within {}",
            humantime::format_duration(waited)
        )),
        terminate_failed,
        format!(". {note}"),
    )
}

/// The message of [`Error::LoadedJob`].
fn loaded_job(id: &str, kind: crate::spec::DaemonKind) -> String {
    match kind {
        crate::spec::DaemonKind::Service => {
            format!("`{id}` is loaded in launchd, which cannot update a loaded job. The installed plist is unchanged")
        }
        crate::spec::DaemonKind::Task => format!(
            "`{id}` has a run in flight, and launchd cannot replace its plist under one. The installed plists are \
             unchanged"
        ),
    }
}

/// What keeps the record of a deleted Windows service: see [`Error::MarkedForDeletion`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordHolder {
    /// The service itself, which has not stopped.
    Service,
    /// A handle to the stopped service, open in some program for as long as `install` waited
    /// ([`Budget::DEFAULT_WAIT`](crate::manager::Budget::DEFAULT_WAIT)).
    Handle,
}

/// The message of [`Error::MarkedForDeletion`].
fn marked_for_deletion(id: &str, kept_by: RecordHolder) -> String {
    match kept_by {
        RecordHolder::Service => format!("`{id}` is being deleted and goes once it stops"),
        RecordHolder::Handle => format!(
            "the deleted Windows service `{id}` was still held open by a program after {}; nothing was installed or \
             removed",
            humantime::format_duration(crate::manager::Budget::DEFAULT_WAIT)
        ),
    }
}

/// The message of [`Error::TaskContradiction`].
fn task_contradiction(task: &str, update: bool) -> String {
    let answers = if update {
        format!("shows the task `{task}`, but says it does not exist when asked to update it")
    } else {
        format!("says there is no task `{task}`, but says there is one when asked to create it")
    };
    format!("Task Scheduler {answers}")
}

/// What can hold a task's run records, worded for a message.
pub(crate) const RECORD_HOLDERS: &str = "a run that is starting, a run still going after `uninstall --no-stop`, a `run` or `stop` of the task, or another \
     program";

/// The message of [`Error::LoadedJobInDoubt`].
fn loaded_job_in_doubt(id: &str, restore_failed: bool) -> String {
    format!(
        "`{id}` was loaded in launchd while its plist was written{}",
        loaded_in_doubt_tail(restore_failed)
    )
}

/// The message of [`Error::LoadedStateInDoubt`]; `read_failed` is the failed read.
fn loaded_state_in_doubt<'a>(id: &str, read_failed: &'a Error, restore_failed: bool) -> Pieces<'a> {
    Pieces::new()
        .text(format!(
            "`{id}`'s plist was written, but whether launchd has its job loaded could not be read ("
        ))
        .cause(read_failed)
        .text(format!("){}", loaded_in_doubt_tail(restore_failed)))
}

/// What both in-doubt messages end with. `restore_failed` is whether the put-back of the plist
/// failed, whose error is the variant's source.
fn loaded_in_doubt_tail(restore_failed: bool) -> String {
    let plist = if restore_failed {
        "could not be put back as it was before this install"
    } else {
        "is back as it was before this install, so the change is not installed"
    };
    format!(", so goetia cannot tell whether a loaded job holds the old definition or the new one. The plist {plist}")
}

/// What `Display` writes for a variant whose message sets errors inside it: its [`pieces`](Error::pieces).
/// A variant that `pieces` leaves unclassified is written as its `Debug`: `Display` never panics, and a
/// test renders every such variant.
struct Written<'a>(&'a Error);

impl fmt::Display for Written<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.pieces() {
            Some(pieces) => pieces.fmt(f),
            None => write!(f, "{:?}", self.0),
        }
    }
}

/// This crate's `Result` alias, used throughout [`crate::manager`] and
/// `crate::cli`.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
#[path = "error_tests.rs"]
pub(crate) mod error_tests;
