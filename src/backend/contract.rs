//! [`Backend`]: what one platform contributes to a [`ServiceManager`].
//!
//! A backend answers primitives: render a definition, read what is installed, write one. The
//! flows built from them (`install`, `preview_install`, `status`, `list`, the ownership gate) are
//! written once, in [`crate::manager::flow`], and the blanket impl below makes every [`Backend`] a
//! [`ServiceManager`]. A backend therefore cannot skip [`crate::decide::decide`] or classify an id
//! differently from its neighbours: it has no `install` to write.
//!
//! The gate is structural. A verb takes the [`Backend::Snapshot`] of the service it acts on, which
//! only [`Backend::read`] and [`Backend::scan`] make and only for a service carrying goetia's
//! marker, so a backend cannot act on a service goetia did not create. The blanket impl is the one
//! place that turns an id into a snapshot.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use crate::blob::Blob;
use crate::decide::ExternalConfig;
use crate::error::{Error, Result};
use crate::manager::budget::Deadline;
use crate::manager::{
    Budget, Exit, Installed, LogTail, RunInFlight, Sequence, ServiceManager, State, Status, Step, flow,
};
use crate::spec::{DaemonKind, DaemonSpec, Id, StopAction};

/// A marked artifact's metadata as `read` decoded it, or the failure kept in its place. Shared, so
/// every verb that reports the failure hands out the one error.
pub(crate) type Decoded = std::result::Result<Blob, Arc<Error>>;

// Backend =============================================================================================================

/// A service as it is installed, and goetia's by its marker: what [`Backend::read`] and
/// [`Backend::scan`] hand out for a marked id, and so the proof of ownership a verb is given.
pub(crate) trait InstalledService {
    fn id(&self) -> &Id;

    /// The metadata as `read` decoded it, or why it will not decode. Kept as the failure: the
    /// marker alone is proof of ownership. `status`, `kind` and `run` need the decoded blob, and so does
    /// a `stop` that names no wait ([`flow::stop_budget`]); each returns the kept failure, a `stop` as
    /// [`Error::StopActionUnreadable`]. `uninstall`, `start`, `enable`, `disable`, `kill` and a `stop` that
    /// names its wait work on the marker alone.
    fn blob(&self) -> std::result::Result<&Blob, &Arc<Error>>;

    /// The `stop-action` the metadata carries, or the failure to decode it: the one reader of it, for the
    /// default wait of a stop ([`flow::stop_budget`]) and for a launchd task's stop.
    fn stop_action(&self) -> std::result::Result<StopAction, &Arc<Error>> {
        self.blob().map(|blob| *blob.spec.stop_action())
    }
}

/// One platform's primitives. See the module doc.
pub(crate) trait Backend {
    /// The service's definition in this manager's form. Its `Display` is the text `decide`
    /// compares and diffs.
    type Definition: std::fmt::Display;
    /// What `read` saw at a marked id; only this backend looks inside. Built only by `read` and
    /// `scan`.
    type Snapshot: InstalledService;
    /// What an install needs before it reads anything that is not a [`Self::Reservation`]. It also
    /// holds what a [`Self::write`] makes besides the definition, which `install` keeps or takes
    /// back by whether the definition stands ([`Settle`]): the directories a Unix backend creates
    /// for a spec's `cwd` and `logs`.
    type InstallScope: Settle;
    /// What the verbs that send requests draw on, made by [`Self::reserve`] before anything is
    /// sent: see `bounded::Reservation`.
    type Reservation: 'static;
    /// A run [`Self::begin_run`] began: what a `run` follows to its end.
    type Run: RunHandle;
    /// Where each place that keeps a daemon's log ended when [`Self::mark_log`] read it.
    type LogMark;

    // Primitives ------------------------------------------------------------------------------------------------------

    /// Everything an install needs before it reads the installed definition, held until it ends: a
    /// version gate, a lock, the check that a manager can be asked. Fails before that is read or
    /// anything is written. Run after [`Self::render_for_install`] has succeeded, so it holds or
    /// writes nothing for an install that cannot be rendered. `desired` is that render: what a
    /// backend places for the install (SCM's service host) must be what `desired` names.
    /// `reservation` is the install's own, which a backend may keep an answer in for the steps that
    /// follow (systemd's version gate). `writes` says whether the install would write the definition,
    /// from a read of what is installed made when it is called, outside the scope: a backend calls it
    /// only when it must know before taking the scope (SCM, to ask for a password before the install
    /// lock), since it costs that read. A change racing the install can make the read under the scope
    /// find otherwise.
    fn begin_install(
        &self,
        spec: &DaemonSpec,
        desired: &Self::Definition,
        writes: impl FnOnce() -> Result<bool>,
        reservation: &mut Self::Reservation,
    ) -> Result<Self::InstallScope>;

    /// Make ready, all or none, what each of `steps` can draw under `budget`, before the first of
    /// them sends anything: a failure here means nothing was sent. See [`ServiceManager::prepare`].
    fn reserve(&self, steps: &[Step], budget: Budget) -> Result<Self::Reservation>;

    /// `spec` in this manager's form. Fails where the platform cannot express it (an account that
    /// does not resolve).
    fn render(&self, spec: &DaemonSpec) -> Result<Self::Definition>;

    /// `spec` as `render` would write it, judged against `snapshot`: what `judge`, `status` and
    /// `list` regenerate from a stored spec. A backend whose rendering depends on something that
    /// outlives the install (SCM's service host, which a provider may place elsewhere later) keeps
    /// that part from what is installed, so the comparison is of the spec alone. `install` and
    /// `preview_install` still render the desired definition, with [`Self::render_for_install`]. What it reads of the installed
    /// service must be no more than `live_status` reads, so `status` and `list` gain no failure
    /// mode; `judge` calls [`Self::installed`] first, so a failed read is never taken for a bad spec.
    /// A failed read of what is installed is [`Error::InstalledUnreadable`], which `status` and `list`
    /// report as that, not as a spec that cannot be regenerated.
    fn regenerate(&self, spec: &DaemonSpec, _snapshot: &Self::Snapshot) -> Result<Self::Definition> {
        self.render(spec)
    }

    /// [`Self::render`], for the definition an install writes and `diff` previews: also fails where
    /// the host, not the daemon, cannot carry it. `list` and `status` render every daemon with
    /// [`Self::render`], which must not fail for the host.
    fn render_for_install(&self, spec: &DaemonSpec) -> Result<Self::Definition> {
        self.render(spec)
    }

    /// What is at `id`. `Err` where the read did not complete: neither absence nor ownership is
    /// established.
    fn read(&self, id: &Id) -> Result<ReadOutcome<Self::Snapshot>>;

    /// What is at `spec`'s id, as an install of `spec` must judge it: [`Self::read`] unless a store
    /// that cannot be read matters less to this install than to a verb. SCM holds an id in two
    /// stores, and a machine whose Task Scheduler is unusable still installs a new service. Called
    /// only by [`flow::install`] and [`flow::preview`], beside [`Self::render_for_install`], whose
    /// install-only pattern it follows.
    fn read_for_install(&self, spec: &DaemonSpec) -> Result<ReadOutcome<Self::Snapshot>> {
        self.read(&spec.common().id)
    }

    /// The definition as installed, and the configuration applied to it from outside, read for a
    /// service `read` found marked.
    fn installed(&self, snapshot: &Self::Snapshot) -> Result<InstalledDefinition<Self::Definition>>;

    /// Write `definition` for the `Create`, `Update` or `Stale` `outcome` that `decide` chose over
    /// `snapshot` (`None` for `Create`).
    fn write(
        &self,
        spec: &DaemonSpec,
        definition: &Self::Definition,
        outcome: &crate::decide::Outcome,
        snapshot: Option<&Self::Snapshot>,
        scope: &mut Self::InstallScope,
        reservation: &mut Self::Reservation,
    ) -> Result<WriteOutcome>;

    /// What an install that found the definition up to date still sees to: what a [`Self::write`] makes or
    /// does besides the definition, and nothing else would make or do again if it were gone or undone.
    /// `snapshot` is what `read` found; `scope` and `reservation` are the install's, as `write` gets
    /// them. Runs before the scope settles, which is as standing whatever this returns: what a step that
    /// finished made is kept, and a step that fails undoes what it made itself (as `write`'s directories
    /// do). An error fails the install. Does nothing by default.
    fn ensure_beside(
        &self,
        _spec: &DaemonSpec,
        _definition: &Self::Definition,
        _snapshot: &Self::Snapshot,
        _scope: &mut Self::InstallScope,
        _reservation: &mut Self::Reservation,
    ) -> Result<()> {
        Ok(())
    }

    /// Whether the definition a [`Self::write`] was to leave is in place, read the way
    /// this backend reads one. Asked after every write that did not return [`WriteOutcome::Done`] (which
    /// is known to have landed), failed or not, and only if the write made something to keep or take back. Every backend states it: one whose scope makes nothing says
    /// [`Standing::Yes`].
    fn standing(&self, spec: &DaemonSpec, definition: &Self::Definition) -> Standing;

    /// The live state of a service `read` found marked. `Error::NotInstalled` where the query
    /// completed and found the service gone, which `list` omits; never for one that is present.
    fn live_status(&self, snapshot: &Self::Snapshot) -> Result<Status>;

    /// The run state of the task `snapshot` is: all [`flow::run`] reads before it requests a run, so
    /// that a part of the status that is unreadable (a task's last run, its timer) cannot refuse a
    /// run. The default is the state `live_status` reads, for a backend whose status is no more.
    fn task_state(&self, snapshot: &Self::Snapshot) -> Result<State> {
        Ok(self.live_status(snapshot)?.common().state)
    }

    /// Every id this backend can enumerate, as `read` would classify it, and what the enumeration
    /// itself reports (ids it could not read, a scan that stopped early).
    fn scan(&self) -> Scan<Self::Snapshot>;

    // Verbs -----------------------------------------------------------------------------------------------------------
    //
    // The [`ServiceManager`] methods other than the four flows, with the same contracts, on the
    // snapshot the ownership gate ([`flow::owned`]) yielded. Taken by value so a verb can let go of
    // what the snapshot holds when it must (SCM's open handle keeps a deleted service alive).

    /// See [`ServiceManager::uninstall`]: `in_flight` is what it does with a run in flight, and a backend
    /// that cannot honour [`RunInFlight::Leave`] refuses it before it reads or changes anything.
    fn uninstall(
        &self,
        snapshot: Self::Snapshot,
        in_flight: RunInFlight,
        reservation: &mut Self::Reservation,
    ) -> Result<()>;

    /// What `uninstall` of an `id` that is not installed does before it says so: a backend that keeps
    /// something of its own beyond the service itself (SCM's shim files, which an uninstall that
    /// failed to sweep leaves behind) cleans it up. A failure replaces [`Error::NotInstalled`], which
    /// the CLI renders as success, so that re-running `uninstall` is how a failed cleanup is retried.
    /// Never called for an id that is foreign or whose state is undetermined.
    ///
    /// `in_flight` as for [`ServiceManager::uninstall`], for a backend whose leftover has a run: systemd's
    /// stand-in (see its `standin` module), and a Windows task's run records, which `Leave` removes only if
    /// no run holds them and never waits for, where `Stop` waits for the run to release them. A backend
    /// with none ignores it.
    fn uninstall_absent(&self, _id: &Id, _in_flight: RunInFlight) -> Result<()> {
        Ok(())
    }

    /// See [`ServiceManager::enable`]. Draws nothing from `reservation`; it is handed one to share
    /// what the steps before it kept there (systemd's version gate).
    fn enable(&self, snapshot: Self::Snapshot, reservation: &mut Self::Reservation) -> Result<EnableOutcome>;

    /// See [`ServiceManager::disable`].
    fn disable(&self, snapshot: Self::Snapshot) -> Result<EnableOutcome>;

    /// See [`ServiceManager::start`]. `deadline` is `budget`'s, started when the verb began: a mark read since has
    /// spent of it.
    fn start(
        &self,
        snapshot: Self::Snapshot,
        budget: Budget,
        deadline: Deadline,
        reservation: &mut Self::Reservation,
    ) -> Result<()>;

    /// The manager's own restart for [`ServiceManager::request_restart`], where it has one. `None`
    /// where it has none, so that the gate is not run for a request that cannot be made.
    fn request_restart(&self) -> Option<NativeRestart<Self>> {
        None
    }

    /// Where the service's log ends now, read before a waited start is sent. A read that fails is kept in the mark for
    /// [`Self::log_since`] to tell: it does not stop the start.
    fn mark_log(&self, snapshot: &Self::Snapshot, deadline: Deadline) -> Self::LogMark;

    /// What each place gained since `mark`, read once a start failed as [`Error::NotStarted`]: at most
    /// [`TAIL_LINES`](crate::manager::log_tail::TAIL_LINES) lines each. No place at all where this backend reads none.
    /// Nothing it needs is in the start's [`Self::Reservation`]: a host too short to read a log still starts services.
    fn log_since(&self, mark: Self::LogMark, deadline: Deadline) -> LogTail;

    /// See [`ServiceManager::request_start_after_stop`].
    fn request_start_after_stop(&self, snapshot: Self::Snapshot, reservation: &mut Self::Reservation) -> Result<()>;

    /// See [`ServiceManager::stop`].
    fn stop(&self, snapshot: Self::Snapshot, budget: Budget, reservation: &mut Self::Reservation) -> Result<()>;

    /// See [`ServiceManager::kill`].
    fn kill(&self, snapshot: Self::Snapshot, reservation: &mut Self::Reservation) -> Result<()>;

    /// Requests a run of the task `snapshot` is (which [`flow::run`] has found idle), and returns the
    /// run it began: [`RunHandle::output`] names where its output goes and [`RunHandle::wait`] how it
    /// ended. Draws on a reservation made for [`Step::Start`]. Anything that must be read about the
    /// output's position (the size of a log file) is read before the request is sent.
    ///
    /// `notes` is where the backend says what it did that the run's output does not: the same writer
    /// `run`'s output goes to, written before the run's lines.
    ///
    /// [`Error::RunNotStarted`] where the manager ended the start before a run began. A failure after
    /// the request was sent is never that: the run may have happened.
    fn begin_run(
        &self,
        snapshot: Self::Snapshot,
        reservation: &mut Self::Reservation,
        notes: &mut dyn Write,
    ) -> Result<Self::Run>;
}

/// A run of a task that [`Backend::begin_run`] began.
pub(crate) trait RunHandle: Send + 'static {
    /// Where the run's output is. Read once, before [`Self::wait`].
    fn output(&self) -> OutputSource;

    /// Blocks until the run has ended, and says how. [`Error::RunUnrecorded`] where the run's exit could
    /// not be established (an entry that does not say it, or a failure with no exit recorded before
    /// it); an error that does not say the run ended (it may still be going), such as
    /// [`Error::RequestInDoubt`], where the wait lost track of it.
    fn wait(self) -> Result<Exit>
    where
        Self: Sized;
}

/// Where a run's output can be read from.
pub(crate) enum OutputSource {
    /// A file the run appends to, from byte `offset`: its length as it was before the run was
    /// requested, so an earlier run's output is not shown. A file that is not there is empty.
    ///
    /// `marker` is `Some` for a backend whose every run writes a [`Marker`] line first (so that runs
    /// that share the file are told apart); `None` for one that does not, whose file is shown as it is.
    /// A run whose marker is not after `offset` is looked for once more from byte 0 when it has ended,
    /// so `offset` does not hide its output, where [`Marker::earlier_start_possible`].
    LogFile {
        path: PathBuf,
        offset: u64,
        marker: Option<Marker>,
    },
    /// The lines the task's unit wrote to the system journal.
    #[cfg(target_os = "linux")]
    Journal(crate::backend::systemd::manager::JournalOutput),
    /// The task has no `logs` file, and the manager keeps no output of it that goetia reads.
    None,
}

/// The line a run writes first to the stream it shares with other runs, by which its own lines are told
/// from theirs.
pub(crate) struct Marker {
    /// What every run's marker line starts with, before a space: a line that starts so, after this
    /// run's marker, is another run's, and ends this run's output.
    pub(crate) prefix: &'static str,
    /// This run's marker line, without its newline.
    pub(crate) line: String,
    /// How many lowercase hex digits a marker line ends with after the prefix and a space. A run whose
    /// last line has no newline leaves the next run's marker at the end of that line, and it is told
    /// from the program's own text by this form.
    pub(crate) id_len: usize,
    /// Whether a run can have begun before `offset` was measured: a timer started it between the state
    /// read and the request, and the request joined it. Its marker is then before `offset`.
    pub(crate) earlier_start_possible: bool,
}

/// Whether the definition an install wrote is in place.
#[derive(Debug)]
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "only the Unix backends write anything but the definition")
)]
pub(crate) enum Standing {
    Yes,
    No,
    /// The read did not complete: why, naming what was read.
    Unknown(String),
}

/// What a [`Backend::write`] made besides the definition, in the [`Backend::InstallScope`]. A backend
/// that makes nothing implements it with an empty `settle` (SCM's, which only holds a lock).
pub(crate) trait Settle {
    /// Keep what was made, or take it back, by whether the definition stands. `standing` is asked
    /// only if something was made. What is not kept is taken back when the scope is dropped, so a
    /// write that lost a race and a later one that failed are both undone.
    fn settle(&mut self, standing: impl FnOnce() -> Standing);
}

/// One [`Backend`]'s native restart of a service the gate passed.
pub(crate) type NativeRestart<B> = fn(&B, <B as Backend>::Snapshot) -> Result<()>;

// Data ================================================================================================================

/// What [`Backend::read`] found at an id.
// `Marked` holds a whole snapshot, which embeds a full `DaemonSpec` through its blob, so it is much
// larger than the other variants. Boxing it would ripple into every match arm for no behavioral
// benefit: one `ReadOutcome` is built per daemon per verb, never in a hot loop. Same call as
// `decide::Ownership`.
#[allow(clippy::large_enum_variant)]
pub(crate) enum ReadOutcome<S> {
    /// Nothing goetia-attributable is here.
    Absent,
    /// Something is here that carries no Goetia marker, or a trace the platform still applies
    /// without an artifact of its own. `recovery` is the backend's own remedy where it has one;
    /// `None` means [`crate::decide::foreign_recovery`]. `status` and the ownership gate use it;
    /// `install` always uses `foreign_recovery`.
    Foreign { recovery: Option<String> },
    /// Goetia's marker is here, whether or not its metadata decodes.
    Marked(S),
}

/// A marked artifact as a backend's classifier found it, before its name is checked to be an id:
/// what `read` and `scan` share, and each turns into a snapshot by naming it ([`ReadOutcome::named`],
/// [`ScanEntry::of`]).
pub(crate) struct Unnamed<B> {
    pub blob: Decoded,
    /// What only this backend looks at: the snapshot minus its id and blob.
    pub body: B,
}

impl<S> ReadOutcome<S> {
    /// The same outcome with a marked snapshot turned into another by `make`.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn map<T>(self, make: impl FnOnce(S) -> T) -> ReadOutcome<T> {
        match self {
            Self::Absent => ReadOutcome::Absent,
            Self::Foreign { recovery } => ReadOutcome::Foreign { recovery },
            Self::Marked(snapshot) => ReadOutcome::Marked(make(snapshot)),
        }
    }
}

impl<B> ReadOutcome<Unnamed<B>> {
    /// The outcome at `id`, with a marked artifact made into the snapshot `make` builds.
    pub(crate) fn named<S>(self, id: &Id, make: impl FnOnce(Id, Decoded, B) -> S) -> ReadOutcome<S> {
        match self {
            Self::Absent => ReadOutcome::Absent,
            Self::Foreign { recovery } => ReadOutcome::Foreign { recovery },
            Self::Marked(Unnamed { blob, body }) => ReadOutcome::Marked(make(id.clone(), blob, body)),
        }
    }
}

/// One name [`Backend::scan`] classified.
// `Misnamed` holds a whole `Blob`, as `ReadOutcome::Marked` does through its snapshot; same call.
#[allow(clippy::large_enum_variant)]
pub(crate) enum ScanEntry<S> {
    /// As [`Backend::read`] would have.
    Read(ReadOutcome<S>),
    /// Goetia's marker is here, at a name that is no id, so there is no snapshot to make (a snapshot
    /// names its id). `blob` is the metadata as [`InstalledService::blob`] would say, and `name`
    /// why the name is no id.
    Misnamed { blob: Decoded, name: Arc<Error> },
}

impl<S> ScanEntry<S> {
    /// The same entry with a marked snapshot turned into another by `make`.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn map<T>(self, make: impl FnOnce(S) -> T) -> ScanEntry<T> {
        match self {
            Self::Read(read) => ScanEntry::Read(read.map(make)),
            Self::Misnamed { blob, name } => ScanEntry::Misnamed { blob, name },
        }
    }

    /// `found` at `name`: named an id where it is one, and otherwise [`Self::Misnamed`] if it is
    /// marked.
    pub(crate) fn of<B>(name: &str, found: ReadOutcome<Unnamed<B>>, make: impl FnOnce(Id, Decoded, B) -> S) -> Self {
        match (Id::try_from(name), found) {
            (Ok(id), found) => Self::Read(found.named(&id, make)),
            (Err(name), ReadOutcome::Marked(Unnamed { blob, .. })) => Self::Misnamed {
                blob,
                name: Arc::new(name),
            },
            (Err(_), ReadOutcome::Absent) => Self::Read(ReadOutcome::Absent),
            (Err(_), ReadOutcome::Foreign { recovery }) => Self::Read(ReadOutcome::Foreign { recovery }),
        }
    }
}

/// What [`Backend::installed`] read back.
pub(crate) struct InstalledDefinition<D> {
    pub definition: D,
    pub external: ExternalConfig,
    /// A line for the person about what the read could not check. The caller says it, not the backend: an install reads
    /// more than once and chooses which reads to report.
    pub warning: Option<String>,
}

/// How a [`Backend::write`] went.
#[derive(Debug)]
pub(crate) enum WriteOutcome {
    Done,
    /// Something changed at the id between `read` and the write, or the write waited for a person or for the install
    /// lock, so what was read may be old. It wrote nothing.
    Raced,
    /// The write found, before changing anything, that something at the id is not the daemon's to
    /// replace, which `read` could not see: `install` ends with this refusal, and re-reads nothing.
    /// systemd's, and launchd's for a task's timer name that a stranger holds.
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    Refused(crate::decide::Outcome),
}

/// How a [`Backend::enable`] or a [`Backend::disable`] went.
#[derive(Debug)]
pub(crate) enum EnableOutcome {
    Done,
    /// As [`WriteOutcome::Raced`]: nothing was changed, and the id is to be read again.
    #[cfg_attr(not(windows), allow(dead_code))]
    Raced,
}

/// What [`Backend::scan`] enumerated.
pub(crate) struct Scan<S> {
    /// Every id the scan classified, by name.
    pub entries: Vec<(String, ScanEntry<S>)>,
    /// What the scan itself reports, listed after the classified entries.
    pub reported: Vec<Installed>,
}

// RunInFlight::Leave, where it is not built yet =======================================================================

/// The refusal of [`RunInFlight::Leave`] for `what`, a kind of daemon that does not honour it yet (a Windows
/// service): the removal has changed nothing, and `uninstall` without `--no-stop` still works. Systemd, launchd and a
/// Windows task honour it.
#[cfg(windows)]
pub(crate) fn leave_not_built(id: &Id, what: &str) -> Error {
    Error::Invalid {
        daemon: id.to_string(),
        message: format!("`--no-stop` is not built for {what} yet, so nothing was changed: uninstall without it"),
        source: None,
    }
}

// ServiceManager ======================================================================================================

impl<B: Backend> ServiceManager for B {
    fn install(&self, spec: &DaemonSpec, force: bool) -> Result<crate::decide::Outcome> {
        // `install` has no `--timeout` of its own: its calls are unbounded.
        let mut reservation = flow::reserved(self, &spec.common().id, &[Step::Install], Budget::Unbounded)?;
        flow::install(self, spec, force, &mut reservation)
    }

    fn preview_install(&self, spec: &DaemonSpec) -> Result<crate::decide::Outcome> {
        flow::preview(self, spec)
    }

    fn uninstall(&self, id: &Id, in_flight: RunInFlight) -> Result<()> {
        let snapshot = match flow::owned(self, id) {
            Err(absent @ Error::NotInstalled { .. }) => {
                return Err(Backend::uninstall_absent(self, id, in_flight).err().unwrap_or(absent));
            }
            owned => owned?,
        };
        // `uninstall` has no `--timeout` of its own: its stop is unbounded.
        let mut reservation = flow::reserved(self, id, &[Step::Uninstall], Budget::Unbounded)?;
        Backend::uninstall(self, snapshot, in_flight, &mut reservation)
    }

    fn enable(&self, id: &Id) -> Result<()> {
        let mut reservation = flow::reserved(self, id, &[], Budget::Unbounded)?;
        flow::enable(self, id, &mut reservation)
    }

    fn disable(&self, id: &Id) -> Result<()> {
        flow::disable(self, id)
    }

    fn start(&self, id: &Id, budget: Budget) -> Result<Option<DaemonKind>> {
        let snapshot = flow::owned(self, id)?;
        let kind = flow::kind_of(&snapshot).ok();
        let mut reservation = flow::reserved(self, id, &[Step::Start], budget)?;
        flow::start(self, snapshot, budget, &mut reservation)?;
        Ok(kind)
    }

    fn prepare(&self, steps: &[Step], budget: Budget) -> Result<Box<dyn Sequence + '_>> {
        Ok(Box::new(Reserved {
            backend: self,
            reservation: Backend::reserve(self, steps, budget)?,
            unspent: steps.to_vec(),
        }))
    }

    fn request_restart(&self, id: &Id) -> Option<Result<()>> {
        let restart = Backend::request_restart(self)?;
        Some(flow::owned(self, id).and_then(|snapshot| restart(self, snapshot)))
    }

    fn request_start_after_stop(&self, id: &Id) -> Result<()> {
        let snapshot = flow::owned(self, id)?;
        let mut reservation = flow::reserved(self, id, &[Step::RequestStartAfterStop], Budget::Immediate)?;
        Backend::request_start_after_stop(self, snapshot, &mut reservation)
    }

    fn stop(&self, id: &Id, budget: Option<Budget>) -> Result<()> {
        let snapshot = flow::owned(self, id)?;
        let budget = flow::stop_budget(&snapshot, budget)?;
        let mut reservation = flow::reserved(self, id, &[Step::Stop], budget)?;
        Backend::stop(self, snapshot, budget, &mut reservation)
    }

    fn kill(&self, id: &Id) -> Result<()> {
        let snapshot = flow::owned(self, id)?;
        let mut reservation = flow::reserved(self, id, &[Step::Kill], Budget::Unbounded)?;
        Backend::kill(self, snapshot, &mut reservation)
    }

    fn run(&self, id: &Id, out: &mut dyn Write) -> Result<Exit> {
        flow::run(self, id, out)
    }

    fn status(&self, id: &Id) -> Result<Status> {
        flow::status(self, id)
    }

    fn kind(&self, id: &Id) -> Result<DaemonKind> {
        flow::kind_of(&flow::owned(self, id)?)
    }

    fn list(&self) -> Result<Vec<Installed>> {
        flow::list(self)
    }
}

// Sequence ============================================================================================================

/// [`ServiceManager::prepare`]'s sequence over a backend: the verbs the ownership gate lets through,
/// each drawing on the reservation made for the sequence.
struct Reserved<'a, B: Backend> {
    backend: &'a B,
    reservation: B::Reservation,
    /// The prepared steps no verb has used yet.
    unspent: Vec<Step>,
}

impl<B: Backend> Reserved<'_, B> {
    /// Use up one of `steps`, the first that is still unspent: see [`Sequence`].
    fn spend(&mut self, steps: &[Step]) {
        let found = steps
            .iter()
            .find_map(|step| self.unspent.iter().position(|unspent| unspent == step));
        debug_assert!(
            found.is_some(),
            "{steps:?} was not prepared for, or already ran: it would draw on a reservation not counted for it"
        );
        if let Some(found) = found {
            self.unspent.swap_remove(found);
        }
    }
}

impl<B: Backend> Sequence for Reserved<'_, B> {
    fn install(&mut self, spec: &DaemonSpec, force: bool) -> Result<crate::decide::Outcome> {
        self.spend(&[Step::Install]);
        flow::install(self.backend, spec, force, &mut self.reservation)
    }

    fn enable(&mut self, id: &Id) -> Result<()> {
        flow::enable(self.backend, id, &mut self.reservation)
    }

    fn stop(&mut self, id: &Id, budget: Option<Budget>) -> Result<()> {
        let snapshot = flow::owned(self.backend, id)?;
        let budget = flow::stop_budget(&snapshot, budget)?;
        self.spend(&[Step::Stop]);
        Backend::stop(self.backend, snapshot, budget, &mut self.reservation)
    }

    fn start(&mut self, id: &Id, budget: Budget) -> Result<()> {
        let snapshot = flow::owned(self.backend, id)?;
        self.spend(&[Step::Start]);
        flow::start(self.backend, snapshot, budget, &mut self.reservation)
    }

    /// Spends [`Step::RequestStartAfterStop`] or, failing that, [`Step::Start`], which counts the
    /// longest start: `restart` prepares `Start` and runs this in its place under a budget that does
    /// not wait.
    fn request_start_after_stop(&mut self, id: &Id) -> Result<()> {
        let snapshot = flow::owned(self.backend, id)?;
        self.spend(&[Step::RequestStartAfterStop, Step::Start]);
        Backend::request_start_after_stop(self.backend, snapshot, &mut self.reservation)
    }
}
