//! [`Fake`]: an in-memory `Backend` with no real I/O, and so a [`ServiceManager`].
//!
//! Every CLI test in this crate runs against `Fake`, never a real backend.
//! Its `install`, `status` and `list` are the shared flows in
//! `crate::manager::flow`, as for every backend; its tiny `generate`/`extract`
//! pair below (not any real format) exists only so `decide` has something to
//! compare.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::backend::{
    Decoded, EnableOutcome, InstalledDefinition, InstalledService, Marker, NativeRestart, OutputSource, ReadOutcome,
    RunHandle, Scan, ScanEntry, Standing, Unnamed, WriteOutcome,
};
use crate::blob::{self, Blob};
use crate::decide::{ExternalConfig, Outcome};
use crate::error::{Error, Reason, Result};
use crate::manager::budget;
use crate::manager::budget::Deadline;
use crate::manager::flow;
use crate::manager::{
    Budget, DaemonStatus, Exit, Installed, LogTail, RunInFlight, ServiceManager, State, Status, Step, TaskStatus,
};
use crate::spec::{DaemonFields, DaemonKind, DaemonSpec, Id, ServiceFields, ServiceSpec, User};

/// The fake's own artifact marker, deliberately not any real backend's
/// `Marker`/`Schema`/`Version`/`Spec` field names: no real manager reads it.
const FAKE_MARKER: &str = "FAKE-GOETIA-ARTIFACT";

/// A fake "PID" reported by [`ServiceManager::status`] while an entry is
/// running. Never a real process.
const FAKE_PID: u32 = 1;

/// Why an opaque id could not be classified — see [`Fake::seed_opaque`].
/// Shared by [`Store::undetermined`] and `Fake::scan` so the error and the
/// `list` entry describe the condition alike.
fn opaque_reason() -> Error {
    Error::os(
        "read the artifact",
        std::io::Error::other("seeded opaque by Fake::seed_opaque"),
    )
}

/// The pid `Fake` reports for a given state. `status` and `list` share this
/// rule so they cannot disagree about the same entry.
fn pid_for(state: State) -> Option<u32> {
    if state == State::Running { Some(FAKE_PID) } else { None }
}

/// What [`Fake`]'s `read` and `scan` saw at a marked id.
pub(crate) struct Artifact {
    id: Id,
    blob: Decoded,
    entry: Entry,
}

impl Artifact {
    fn new(id: Id, blob: Decoded, entry: Entry) -> Self {
        Self { id, blob, entry }
    }

    /// The kind of the artifact's spec. An undecodable blob is read as a service.
    fn kind(&self) -> DaemonKind {
        self.blob.as_ref().map_or(DaemonKind::Service, |blob| blob.spec.kind())
    }
}

/// The state of an entry that is not running: a task is idle between runs, a service stopped.
fn at_rest(kind: DaemonKind) -> State {
    match kind {
        DaemonKind::Task => State::Idle,
        DaemonKind::Service => State::Stopped,
    }
}

impl InstalledService for Artifact {
    fn id(&self) -> &Id {
        &self.id
    }

    fn blob(&self) -> std::result::Result<&Blob, &Arc<Error>> {
        self.blob.as_ref()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Entry {
    /// The fake's own "artifact" text: either what `generate` produced
    /// (ours), or arbitrary seeded text (foreign).
    text: String,
    enabled: bool,
    /// Not just running/stopped: [`Fake::seed_state`] forces `Failed` and
    /// `Unknown`, which no install/start/stop sequence produces.
    state: State,
    /// What a task reports of its runs — see [`Fake::seed_task_status`].
    runs: Runs,
}

/// What the manager knows of a task's runs, as [`TaskStatus`] carries it.
#[derive(Debug, Clone, Copy, Default)]
struct Runs {
    last_result: Option<Exit>,
    last_run: Option<SystemTime>,
    next_run: Option<SystemTime>,
}

/// A seeded failure: made afresh at each use, since an [`Error`] cannot be cloned.
#[derive(Clone)]
struct Failure(Arc<dyn Fn() -> Error + Send + Sync>);

impl std::fmt::Debug for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Failure")
    }
}

/// What [`Fake`]'s run of a task does: see [`Fake::seed_run_exit`] and the seeds beside it.
#[derive(Debug, Clone, Default)]
struct RunScript {
    /// How the run ends; `Code(0)` if unseeded.
    exit: Option<Exit>,
    /// The log the run appends `text` to, from the length it had before the request.
    writes: Option<(PathBuf, String)>,
    /// The marker prefix and line the run's log carries, as a systemd task's does.
    marker: Option<(&'static str, String)>,
    /// What `begin_run` writes to its notes writer.
    note: Option<String>,
    begin_fails: Option<Failure>,
    wait_fails: Option<Failure>,
}

/// An in-memory [`ServiceManager`]. See the module doc comment.
///
/// Cheaply `Clone`: every clone shares the same store through an `Arc`.
/// `dispatch`'s `get_manager` closure returns an owned box on every call, so a
/// CLI test that dispatches more than once against the same fake needs a
/// clone to see the same state each time.
#[derive(Debug, Default, Clone)]
pub struct Fake {
    state: Arc<Mutex<Store>>,
}

/// [`Fake`]'s whole world: the artifacts, plus the ids that carry only a
/// *residual* one. Separate maps: residue is defined by the primary artifact
/// being gone.
#[derive(Debug, Default)]
struct Store {
    entries: BTreeMap<String, Entry>,
    /// Ids with no artifact of their own but some goetia-attributable trace
    /// the platform still applies, each with the backend's own remedy if it
    /// has one — see [`Fake::seed_residual_artifact`].
    residual: BTreeMap<String, Option<String>>,
    /// Ids whose artifact this process cannot read at all — see
    /// [`Fake::seed_opaque`]. Consulted before `entries`, because the read
    /// that would have found an entry is the one that failed.
    opaque: BTreeSet<String>,
    /// One reason per seeded aggregate — see
    /// [`Fake::seed_aggregate_undetermined`]. Not ids: an aggregate's ids are
    /// not known.
    aggregates: Vec<String>,
    start_stalls: BTreeSet<String>,
    stop_stalls: BTreeSet<String>,
    start_in_doubt: BTreeSet<String>,
    stop_in_doubt: BTreeSet<String>,
    native_restart: bool,
    prepare_fails: Option<Step>,
    no_manager: bool,
    unresolvable: BTreeSet<String>,
    unfit_for_install: BTreeSet<String>,
    /// The host a provider names now, written into what `render` produces — see [`Fake::seed_host`].
    host: Option<String>,
    /// `render` fails for want of a shim provider — see [`Fake::seed_no_provider`].
    no_provider: bool,
    installed_fails: BTreeMap<String, Failure>,
    /// What `uninstall_absent` fails with, if seeded — see [`Fake::seed_absent_cleanup_fails`].
    absent_cleanup_fails: Option<Failure>,
    live_status_fails: BTreeMap<String, Failure>,
    write_races: BTreeMap<String, usize>,
    /// Ids whose writes make something besides the entry: see [`Fake::seed_write_makes_something`].
    write_makes: BTreeSet<String>,
    /// What `ensure_beside` fails with at an id, if seeded: see [`Fake::seed_ensure_fails`].
    ensure_fails: BTreeMap<String, Failure>,
    /// Installs whose scope was dropped holding something made and not kept: see [`Fake::taken_back`].
    taken_back: usize,
    /// Ids whose service is gone by the time it is regenerated against or its live state is queried.
    live_status_gone: BTreeSet<String>,
    /// What another process does at an id just before this Fake's next write, `enable` or `disable` there, by id: the
    /// text it puts there, or `None` for a removal.
    interlopers: BTreeMap<String, Option<String>>,
    /// What the manager applies to an id from outside its artifact, by id; absent means none.
    externals: BTreeMap<String, ExternalConfig>,
    writes: usize,
    /// Times an install settled its scope.
    settles: usize,
    /// Times an install asked for the definition's standing.
    standings: usize,
    /// Installs that found the definition up to date and ran `ensure_beside`.
    ensures: usize,
    calls: Vec<(&'static str, String)>,
    /// The id of every `read_for_install`, kept apart from `calls`: a read is no request to the manager.
    install_reads: Vec<String>,
    /// Which `read_for_install` of an id fails, if seeded, counted from 1: see [`Fake::seed_install_read_fails`].
    install_read_fails: BTreeMap<String, usize>,
    /// Whether `begin_install` asks whether the install writes: see [`Fake::seed_reads_ahead`].
    reads_ahead: bool,
    /// What each of those asks was told.
    read_ahead: Vec<bool>,
    /// What `installed` warns of at an id, if seeded: see [`Fake::seed_installed_warning`].
    installed_warnings: BTreeMap<String, String>,
    prepared: Vec<(Vec<Step>, Budget)>,
    /// Whether a start of the id that did not start is of a `restart: always` daemon: see
    /// [`Fake::seed_start_not_started`].
    not_started: BTreeMap<String, bool>,
    /// What `log_since` answers at an id, once: see [`Fake::seed_start_log`].
    start_logs: BTreeMap<String, LogTail>,
    log_reads: Vec<(&'static str, String, usize)>,
    start_deadlines: Vec<(&'static str, Deadline)>,
    /// What a run of each task does, by id; absent means a clean exit and no output.
    run_scripts: BTreeMap<String, RunScript>,
}

impl Store {
    /// [`Fake::seed_no_manager`]'s refusal, if seeded.
    fn manager(&self) -> Result<()> {
        if self.no_manager {
            return Err(Error::NoManager {
                evidence: "seeded".to_string(),
            });
        }
        Ok(())
    }

    /// [`Fake::seed_unresolvable_account`]'s refusal of `spec`, if seeded.
    fn resolve_account(&self, spec: &DaemonSpec) -> Result<()> {
        if let User::Name(user) = &spec.common().user
            && self.unresolvable.contains(user)
        {
            return Err(Error::AccountLookup {
                detail: format!("account `{user}` cannot be resolved (seeded)"),
                source: None,
            });
        }
        Ok(())
    }

    /// What is at `id`, as `Backend::read` reports it. An opaque id fails
    /// first: the read that would have found an entry is the one that failed.
    fn read(&self, id: &Id) -> Result<ReadOutcome<Artifact>> {
        if self.opaque.contains(id.as_str()) {
            return Err(Self::undetermined(id));
        }
        Ok(match self.entries.get(id.as_str()) {
            Some(entry) => Self::classify(entry).named(id, Artifact::new),
            // Never absent: `NotInstalled` is the one error `cli::uninstall`
            // renders as success, and the platform still applies this residue.
            None => match self.residual.get(id.as_str()) {
                Some(recovery) => ReadOutcome::Foreign {
                    recovery: recovery.clone(),
                },
                None => ReadOutcome::Absent,
            },
        })
    }

    fn classify(entry: &Entry) -> ReadOutcome<Unnamed<Entry>> {
        let blob = match extract(&entry.text) {
            Ok(None) => return ReadOutcome::Foreign { recovery: None },
            Ok(Some(blob)) => Ok(blob),
            Err(e) => Err(Arc::new(e)),
        };
        ReadOutcome::Marked(Unnamed {
            blob,
            body: entry.clone(),
        })
    }

    /// The fake's single [`Error::Undetermined`] constructor: one wording
    /// for one condition, however many verbs reach it.
    fn undetermined(id: &Id) -> Error {
        Error::Undetermined {
            id: id.as_str().to_string(),
            reason: Box::new(opaque_reason()),
            recovery: "re-run with enough privilege to read the artifact; if it is unreadable at \
                       any privilege level, repair or remove it out of band"
                .to_string(),
        }
    }
}

impl Fake {
    pub fn new() -> Self {
        Self::default()
    }

    /// Test-only seeding: place `text`, carrying no Goetia marker, at `id`,
    /// simulating a pre-existing service Goetia did not create. The shared
    /// flow classifies it as `ReadOutcome::Foreign`.
    pub fn seed_foreign(&self, id: &str, text: impl Into<String>) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.entries.insert(
            id.to_string(),
            Entry {
                text: text.into(),
                enabled: false,
                state: State::Stopped,
                runs: Runs::default(),
            },
        );
    }

    /// Test-only seeding: place `spec`'s artifact at `id`, whatever `spec.id` says. This is the
    /// answer a case-insensitive manager (SCM, launchd on APFS) gives for a request that differs
    /// from the installed id only in case: the service of `frpc` found at `FRPC`.
    pub fn seed_installed_as(&self, id: &str, spec: &DaemonSpec) {
        self.seed_foreign(id, generate(spec));
    }

    /// Test-only seeding: place a Goetia-marked entry at `id` whose blob will
    /// not decode — simulating a newer-schema artifact or one that bit-rotted.
    /// `install_then_hand_edit` cannot produce this state: `extract` reads only
    /// the marker and `Spec` line. The only way to reach
    /// `Ownership::OursUnusable`/[`Installed::OursUnusable`] from outside
    /// the crate.
    ///
    /// [`Installed::OursUnusable`]: crate::manager::Installed::OursUnusable
    pub fn seed_unusable(&self, id: &str) {
        self.seed_foreign(id, format!("{FAKE_MARKER}\nSpec: not-valid-base64!!!\n"));
    }

    /// Test-only seeding: place a Goetia-marked entry at `id` whose blob's
    /// *envelope* decodes cleanly but whose spec content is out of range, so
    /// [`blob::decode`] rejects it with [`Error::Invalid`] rather than
    /// [`Error::Blob`].
    ///
    /// [`Fake::seed_unusable`] cannot reach this: malformed base64 fails at the
    /// envelope and yields `Error::Blob`. `spec::Id::try_from` *also* produces
    /// `Error::Invalid`, so a CLI classifying failures by variant rather than
    /// by operation would misroute it to `invalid-id`. Nothing else can
    /// produce it from a manager.
    ///
    /// The out-of-range value is `restart_delay.nanos == 1_000_000_000`, which
    /// `blob::duration_from_wire` checks because `Duration::new` would panic.
    pub fn seed_invalid_content(&self, id: &str) {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;

        let spec = ServiceSpec::new(ServiceFields {
            common: DaemonFields {
                id: Id::try_from(id).expect("seed_invalid_content needs a valid id"),
                name: id.to_string(),
                command: vec![std::env::temp_dir().join("daemon").to_string_lossy().into_owned()],
                cwd: None,
                env: std::collections::BTreeMap::new(),
                user: crate::spec::User::Root,
                logs: None,
            },
            restart: crate::spec::Restart::OnFailure,
            // Replaced with the out-of-range value below; present so the field is on the wire.
            restart_delay: Some(std::time::Duration::from_secs(1)),
            protocol: crate::spec::Protocol::Plain,
            stop_action: Default::default(),
        })
        .expect("a valid spec")
        .into();
        let encoded = blob::encode(&spec);
        let bytes = BASE64.decode(&encoded).expect("blob::encode emits valid base64");
        let mut envelope: serde_json::Value = serde_json::from_slice(&bytes).expect("blob::encode emits valid JSON");
        envelope["spec"]["restart_delay"]["nanos"] = serde_json::json!(1_000_000_000u32);
        let tampered = BASE64.encode(serde_json::to_vec(&envelope).expect("a Value re-serializes"));

        self.seed_foreign(id, format!("{FAKE_MARKER}\nSpec: {tampered}\n"));
    }

    /// Test-only seeding: install `spec` normally, then append `extra_line`
    /// to the stored artifact, simulating a hand-edit made outside Goetia.
    pub fn install_then_hand_edit(&self, spec: &DaemonSpec, extra_line: &str) {
        self.install(spec, false).expect("seed install must succeed");
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        let entry = state
            .entries
            .get_mut(spec.common().id.as_str())
            .expect("just installed by the line above");
        entry.text.push_str(extra_line);
        if !entry.text.ends_with('\n') {
            entry.text.push('\n');
        }
    }

    /// Test-only seeding: place a Goetia-marked entry at `id` whose blob
    /// decodes cleanly but carries `version` instead of the running crate's,
    /// simulating an artifact written by a different Goetia release, so
    /// `decide` reports [`Outcome::Stale`] rather than [`Outcome::Conflict`].
    /// Patches a real blob as [`Fake::seed_invalid_content`] does, since
    /// [`blob::encode`] always embeds [`crate::version()`].
    pub fn seed_stale(&self, spec: &DaemonSpec, version: &str) {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;

        let encoded = blob::encode(spec);
        let bytes = BASE64.decode(&encoded).expect("blob::encode emits valid base64");
        let mut envelope: serde_json::Value = serde_json::from_slice(&bytes).expect("blob::encode emits valid JSON");
        envelope["version"] = serde_json::json!(version);
        let tampered = BASE64.encode(serde_json::to_vec(&envelope).expect("a Value re-serializes"));

        self.seed_foreign(spec.common().id.as_str(), format!("{FAKE_MARKER}\nSpec: {tampered}\n"));
    }

    /// Test-only seeding: leave `id` with no artifact of its own, but with a
    /// goetia-attributable trace the platform still applies — the class
    /// systemd's fragmentless `<id>.service.d/*.conf` drop-in and its
    /// leftover `multi-user.target.wants/<id>.service` enablement link both
    /// belong to. Both outlive the unit fragment, and the second keeps the
    /// id enrolled at boot.
    ///
    /// No other seeder reaches it: it is defined by what is *not* there.
    /// `cli::uninstall` maps only [`Error::NotInstalled`] to exit `0` and
    /// "nothing to do", so answering it here would certify "confirmed gone"
    /// for an id the platform still acts on, while `install` refuses it as
    /// foreign. `Fake` answers [`Error::Foreign`] instead, and `list` omits
    /// the id: residue is not a daemon to report on.
    pub fn seed_residual_artifact(&self, id: &str) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.entries.remove(id);
        state.residual.insert(id.to_string(), None);
    }

    /// [`Fake::seed_residual_artifact`] for a backend that has its own remedy for the residue
    /// (systemd's names the leftover paths): `status` and the ownership gate carry `recovery`
    /// instead of [`crate::decide::foreign_recovery`].
    pub fn seed_residual_recovery(&self, id: &str, recovery: &str) {
        self.seed_residual_artifact(id);
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.residual.insert(id.to_string(), Some(recovery.to_string()));
    }

    /// Test-only seeding: make `id`'s artifact unreadable to this process —
    /// the class a root-only unit file under an unelevated `list` belongs
    /// to. Every verb then answers [`Error::Undetermined`] and `list`
    /// reports [`Installed::Undetermined`], because a read that did not
    /// complete establishes neither the id's absence nor its ownership.
    ///
    /// The fake's artifacts are always readable, so the failure is modelled.
    /// It is not a field on `Entry` because an opaque id must also refuse
    /// `install`, which never looks an `Entry` up.
    ///
    /// Independent of whether anything is installed at `id`: over an existing
    /// entry it is a permission change on a live artifact; over a bare id it is
    /// the state `manager::conformance` seeds at `UNDETERMINED_ID`.
    ///
    /// [`Installed::Undetermined`]: crate::manager::Installed::Undetermined
    pub fn seed_opaque(&self, id: &str) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.opaque.insert(id.to_string());
    }

    /// Test-only seeding: make `list` report one [`Installed::Undetermined`]
    /// entry that names nobody — the shape a backend produces when it cannot
    /// usefully name what the entry stands for, as Windows SCM does when more
    /// than one service's `Parameters` cannot be read (routine on an unelevated
    /// `list`; the names are known, but one entry cannot carry them all) or
    /// when its scan could not finish.
    ///
    /// `reason` is a complete sentence, because that is how it is rendered:
    /// there is no name to prefix it with.
    ///
    /// [`Installed::Undetermined`]: crate::manager::Installed::Undetermined
    pub fn seed_aggregate_undetermined(&self, reason: impl Into<String>) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.aggregates.push(reason.into());
    }

    /// Test-only seeding: mark `id` as a service whose manager never
    /// confirms a start — the state every timeout test needs and no
    /// sequence of real verbs can produce.
    ///
    /// The fake **never sleeps** for it: `stalled` reads the budget and
    /// reports the expiry directly, so a `--timeout 1h` test finishes instantly.
    pub fn seed_start_stalls(&self, id: &str) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.start_stalls.insert(id.to_string());
    }

    /// Test-only seeding: every start of `id` — `start` and
    /// `request_start_after_stop` alike — fails as a real backend's does when
    /// the tool carrying the request may have started, and was then lost:
    /// [`Error::RequestInDoubt`], changing nothing here.
    pub fn seed_start_in_doubt(&self, id: &str) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.start_in_doubt.insert(id.to_string());
    }

    /// Test-only seeding: a waited start of `id` fails as [`Error::NotStarted`], leaving the state as it was.
    pub fn seed_start_not_started(&self, id: &str, keep_alive: bool) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.not_started.insert(id.to_string(), keep_alive);
    }

    /// Test-only seeding: what the log of `id` gains during its next start that did not start. The log of an id
    /// without it, read, fails the test.
    pub fn seed_start_log(&self, id: &str, log: LogTail) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.start_logs.insert(id.to_string(), log);
    }

    /// Every read of a log: `mark` or `since`, the id, and how many [`Fake::calls`] came before the mark.
    pub fn log_reads(&self) -> Vec<(&'static str, String, usize)> {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.log_reads.clone()
    }

    /// The deadline of every `mark`, `start` and `since`, in the order they were asked.
    pub fn start_deadlines(&self) -> Vec<(&'static str, Deadline)> {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.start_deadlines.clone()
    }

    /// [`Fake::seed_start_in_doubt`]'s mirror for `stop`.
    pub fn seed_stop_in_doubt(&self, id: &str) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.stop_in_doubt.insert(id.to_string());
    }

    /// [`Fake::seed_start_stalls`]'s mirror for `stop`.
    pub fn seed_stop_stalls(&self, id: &str) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.stop_stalls.insert(id.to_string());
    }

    /// Test-only seeding: give this Fake a [`ServiceManager::request_restart`],
    /// as systemd's `systemctl restart --no-block` is. Without it the Fake has
    /// none, as launchd and SCM have none.
    pub fn seed_native_restart(&self) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.native_restart = true;
    }

    /// Test-only seeding: no manager can be asked, as systemd's offline mode
    /// shows. Every verb that reaches the manager refuses with
    /// [`Error::NoManager`] once it has found an artifact of goetia's to act
    /// on, changing nothing; `preview_install` never reaches it.
    pub fn seed_no_manager(&self) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.no_manager = true;
    }

    /// Test-only seeding: `render` fails for a spec whose `user` is `User::Name(user)`, as a
    /// backend's does for an account the platform cannot resolve.
    pub fn seed_unresolvable_account(&self, user: &str) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.unresolvable.insert(user.to_string());
    }

    /// Test-only seeding: `render` names `host` as the service host, as an SCM manager's provider
    /// does. What is installed keeps the host it was written with, and `regenerate` reads it back.
    pub fn seed_host(&self, host: &str) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.host = Some(host.to_string());
    }

    /// Test-only seeding: `render` fails with [`Error::NoShimProvider`], as an SCM manager with no
    /// provider does for a service that needs a host; `regenerate` never asks for one.
    pub fn seed_no_provider(&self) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.no_provider = true;
    }

    /// Test-only seeding: `render_for_install` fails for a spec whose `user` is `User::Name(user)`,
    /// where `render` succeeds, as a backend's does for a host that cannot carry the definition.
    pub fn seed_unfit_for_install(&self, user: &str) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.unfit_for_install.insert(user.to_string());
    }

    /// Test-only seeding: reading back what is installed at `id` fails with what `error` makes, as a
    /// backend's does for a drop-in directory it cannot list.
    pub fn seed_installed_fails(&self, id: &str, error: impl Fn() -> Error + Send + Sync + 'static) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.installed_fails.insert(id.to_string(), Failure(Arc::new(error)));
    }

    /// Test-only seeding: reading back what is installed at `id` warns with `line`, as a Windows task's does when
    /// the account it is registered for cannot be looked up.
    pub fn seed_installed_warning(&self, id: &str, line: &str) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.installed_warnings.insert(id.to_string(), line.to_string());
    }

    /// Test-only seeding: `begin_install` asks whether the install writes, as SCM's does to ask for a password
    /// before its lock.
    pub fn seed_reads_ahead(&self) {
        self.state.lock().expect("Fake mutex poisoned").reads_ahead = true;
    }

    /// What each install that [read ahead](Self::seed_reads_ahead) was told, in order.
    pub fn read_ahead(&self) -> Vec<bool> {
        self.state.lock().expect("Fake mutex poisoned").read_ahead.clone()
    }

    /// Test-only seeding: the `nth` read an install makes of `id`, counted from 1, fails, as when what is installed
    /// becomes unreadable between the read ahead of the install's scope and the one under it.
    pub fn seed_install_read_fails(&self, id: &str, nth: usize) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.install_read_fails.insert(id.to_string(), nth);
    }

    /// Test-only seeding: what `uninstall` of an id that is not installed cleans up (see
    /// `Backend::uninstall_absent`) fails with what `error` makes, as a backend's sweep does for a file
    /// it cannot delete.
    pub fn seed_absent_cleanup_fails(&self, error: impl Fn() -> Error + Send + Sync + 'static) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.absent_cleanup_fails = Some(Failure(Arc::new(error)));
    }

    /// Test-only seeding: the live state of `id` cannot be queried, failing with what `error` makes
    /// as a backend's does when the tool it asks is down. Not [`Error::NoManager`], which refuses
    /// every id at once: this is one entry's failure.
    pub fn seed_live_status_fails(&self, id: &str, error: impl Fn() -> Error + Send + Sync + 'static) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.live_status_fails.insert(id.to_string(), Failure(Arc::new(error)));
    }

    /// Test-only seeding: the next `times` writes at `id` lose a race and write nothing, as when
    /// something appears at the id between a backend's read and its write.
    pub fn seed_write_races(&self, id: &str, times: usize) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.write_races.insert(id.to_string(), times);
    }

    /// Test-only seeding: every write at `id`, and every up-to-date `ensure_beside`, makes something
    /// besides the entry, so the scope is asked whether the definition stands when settled after a write
    /// that did not land.
    pub fn seed_write_makes_something(&self, id: &str) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.write_makes.insert(id.to_string());
    }

    /// Test-only seeding: `ensure_beside` at `id` fails with what `error` makes, after it has made what
    /// [`Fake::seed_write_makes_something`] says.
    pub fn seed_ensure_fails(&self, id: &str, error: impl Fn() -> Error + Send + Sync + 'static) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.ensure_fails.insert(id.to_string(), Failure(Arc::new(error)));
    }

    /// Test-only seeding: `id` is found gone when its live state is queried, as when a concurrent
    /// uninstall removes it after `read` or `scan` saw it. The query completes and says
    /// [`Error::NotInstalled`], and so does `regenerate`, which reads what is installed on SCM.
    pub fn seed_live_status_gone(&self, id: &str) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.live_status_gone.insert(id.to_string());
    }

    /// Test-only seeding: just before the next write at `id`, another process places `text` there,
    /// as [`Fake::seed_foreign`] does. That write then finds the id changed since it was read, so
    /// it writes nothing and loses the race for real.
    pub fn seed_write_interloper(&self, id: &str, text: impl Into<String>) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.interlopers.insert(id.to_string(), Some(text.into()));
    }

    /// Test-only seeding: while the next `enable` or `disable` at `id` waits, another process replaces what is
    /// there with `text`, or removes it (`None`), as when a person types the password of a Windows task's account.
    /// That call changes nothing and answers `Raced`.
    pub fn seed_enable_interloper(&self, id: &str, text: Option<String>) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.interlopers.insert(id.to_string(), text);
    }

    /// Test-only seeding: the manager applies `external` to `id` from outside its artifact, as
    /// systemd's drop-ins are. Reported by reading back what is installed.
    pub fn seed_external(&self, id: &str, external: ExternalConfig) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.externals.insert(id.to_string(), external);
    }

    /// Test-only seeding: make every reservation that includes `step` fail, as launchd's does when
    /// no thread can be made to reap a request. Any other reservation succeeds, so a test can tell
    /// whether the failing one was made before the verbs ahead of `step` sent anything.
    pub fn seed_prepare_fails(&self, step: Step) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.prepare_fails = Some(step);
    }

    /// Test-only seeding: the next runs of the task `id` end with `exit`. Unseeded, a run ends with
    /// `Exit::Code(0)`.
    pub fn seed_run_exit(&self, id: &str, exit: Exit) {
        self.script_run(id, |script| script.exit = Some(exit));
    }

    /// Test-only seeding: a run of the task `id` appends `text` to the log at `log`, as the program
    /// does after the start request, and names the log's length from before it as where the run's
    /// output begins. Unseeded, a run has no output.
    pub fn seed_run_writes(&self, id: &str, log: &Path, text: &str) {
        self.script_run(id, |script| script.writes = Some((log.to_path_buf(), text.to_string())));
    }

    /// Test-only seeding: the runs of the task `id` write a marker to their log, so their output is
    /// shown from the line `line`, as a systemd task's is: every marker line starts with `prefix` and a
    /// space, and a marker glued to a line ends with 32 hex digits.
    pub fn seed_run_marker(&self, id: &str, prefix: &'static str, line: &str) {
        self.script_run(id, |script| script.marker = Some((prefix, line.to_string())));
    }

    /// Test-only seeding: a request to run the task `id` writes `text` to its notes writer.
    pub fn seed_run_note(&self, id: &str, text: &str) {
        self.script_run(id, |script| script.note = Some(text.to_string()));
    }

    /// Test-only seeding: the request to run the task `id` fails with what `error` makes.
    pub fn seed_begin_run_fails(&self, id: &str, error: impl Fn() -> Error + Send + Sync + 'static) {
        self.script_run(id, |script| script.begin_fails = Some(Failure(Arc::new(error))));
    }

    /// Test-only seeding: waiting for the end of a run of the task `id` fails with what `error` makes.
    pub fn seed_run_wait_fails(&self, id: &str, error: impl Fn() -> Error + Send + Sync + 'static) {
        self.script_run(id, |script| script.wait_fails = Some(Failure(Arc::new(error))));
    }

    fn script_run(&self, id: &str, edit: impl FnOnce(&mut RunScript)) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        edit(state.run_scripts.entry(id.to_string()).or_default());
    }

    /// Every `start`/`stop`/`restart`/`kill` this Fake was asked to perform, in order, recorded
    /// once the ownership gate passed rather than when it succeeded. A run of a task is recorded as
    /// `begin_run`, and as `wait_run` once it is waited for.
    ///
    /// For assertions about the **absence** of a call, which no state read can
    /// express: `start` on an already-`Running` entry leaves the state
    /// byte-identical, so "never called" and "called, changed nothing" look
    /// alike from outside.
    pub fn calls(&self) -> Vec<(&'static str, String)> {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.calls.clone()
    }

    /// Whether the entry at `id` is enabled: what `status` says for a usable one, and the only way to
    /// tell for one whose blob does not decode, which has no status.
    pub fn is_enabled(&self, id: &str) -> bool {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.entries.get(id).is_some_and(|entry| entry.enabled)
    }

    /// The id of every read an install or a preview made of what is installed, in order: reads made
    /// for an install of a spec, which a backend may answer differently from a verb's.
    pub fn install_reads(&self) -> Vec<String> {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.install_reads.clone()
    }

    /// How many writes were attempted, the raced ones included.
    pub fn writes(&self) -> usize {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.writes
    }

    /// How many times an install settled what its writes made.
    pub fn settles(&self) -> usize {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.settles
    }

    pub fn ensures(&self) -> usize {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.ensures
    }

    /// How many installs ended with what a write or `ensure_beside` made not kept, which a real scope
    /// takes back when it drops.
    pub fn taken_back(&self) -> usize {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.taken_back
    }

    /// How many times an install asked whether the definition it wrote stands: a read-back a write
    /// that is known to have landed does not need.
    pub fn standings(&self) -> usize {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.standings
    }

    /// The steps and budget every reservation was asked for, in order, failed
    /// ones included: [`ServiceManager::prepare`]'s, and one for each verb run
    /// outside a sequence.
    pub fn prepared(&self) -> Vec<(Vec<Step>, Budget)> {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.prepared.clone()
    }

    /// Test-only: force `id`'s reported [`State`] directly, bypassing
    /// `start`/`stop` (which can only produce `Running`/`Stopped`). `id`
    /// must already be installed.
    pub fn seed_state(&self, id: &str, new_state: State) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        let entry = state
            .entries
            .get_mut(id)
            .unwrap_or_else(|| panic!("seed_state({id}, ..): not installed"));
        entry.state = new_state;
    }

    /// Test-only: force the run history `status` and `list` report for the installed task `id`:
    /// how its last run ended, when that run started, and when the schedule next fires. A task
    /// installs with none of them (`None`). `id` must already be installed.
    pub fn seed_task_status(
        &self,
        id: &str,
        last_result: Option<Exit>,
        last_run: Option<SystemTime>,
        next_run: Option<SystemTime>,
    ) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        let entry = state
            .entries
            .get_mut(id)
            .unwrap_or_else(|| panic!("seed_task_status({id}, ..): not installed"));
        entry.runs = Runs {
            last_result,
            last_run,
            next_run,
        };
    }
}

// generate/extract ====================================================================================================

/// The prefix of the line that names a host in what `Fake::render` writes after seeding one.
const HOST_LINE: &str = "Host: ";

pub(in crate::manager) fn generate(spec: &DaemonSpec) -> String {
    format!("{FAKE_MARKER}\nSpec: {}\n", blob::encode(spec))
}

fn extract(text: &str) -> Result<Option<Blob>> {
    let mut lines = text.lines();
    if lines.next() != Some(FAKE_MARKER) {
        return Ok(None);
    }
    let spec_line = lines
        .next()
        .ok_or_else(|| Error::blob("fake artifact has no Spec line".to_string()))?;
    let encoded = spec_line
        .strip_prefix("Spec: ")
        .ok_or_else(|| Error::blob(format!("fake artifact's second line is not `Spec: ...`: {spec_line}")))?;
    let blob = blob::decode(encoded)?;
    Ok(Some(blob))
}

/// What a **stalled** entry's `start`/`stop` reports for `budget`, without
/// ever sleeping: the fake derives the expiry rather than living it.
///
/// The rule branches on the budget's *kind*, not on [`Budget::waits`], and
/// that distinction is the whole of it:
///
/// | budget | result |
/// |---|---|
/// | `Immediate`, and `Bounded(ZERO)` with it | `Ok(())`, state untouched — the honest model of "requested, not confirmed" |
/// | `Bounded(d)`, `d > 0` | [`budget::timed_out`] |
/// | `Unbounded` | **panic** |
///
/// This is the contract the systemd and SCM managers share. A launchd task's `stop` is the one real
/// behaviour that departs from it (a zero `Bounded` bound ends in a wait timeout there); the fake does not
/// model it, since systemd and SCM, which back tasks too, keep the contract.
///
/// `Unbounded` has to panic. `waits()` is true for it, so "a stalled entry
/// under a waiting budget times out" would route it into `budget::timed_out`,
/// whose `debug_assert!` requires a `Bounded` budget, or report an expiry that
/// cannot have happened. The honest model is "hang forever", unusable in a
/// test, and a fake that cannot model a case must refuse it. Deterministic,
/// loud, and impossible to mistake for a backend behaviour.
fn stalled(id: &Id, awaited: &'static str, budget: Budget) -> Result<()> {
    match budget {
        Budget::Immediate | Budget::Bounded(Duration::ZERO) => Ok(()),
        Budget::Bounded(_) => Err(budget::timed_out(id.as_str(), awaited, budget)),
        Budget::Unbounded => panic!(
            "Fake: a stalled entry cannot be awaited under Budget::Unbounded — that wait has no \
             end. Use Budget::Bounded to exercise the expiry path."
        ),
    }
}

/// [`Fake::seed_start_in_doubt`]'s failure, for a start of `id`.
fn in_doubt(state: &Store, id: &Id) -> Result<()> {
    lost(&state.start_in_doubt, "start", id)
}

/// The failure a `seed_*_in_doubt` seeded in `ids`, for a `verb` of `id`.
fn lost(ids: &BTreeSet<String>, verb: &str, id: &Id) -> Result<()> {
    if ids.contains(id.as_str()) {
        return Err(Error::RequestInDoubt {
            request: format!("fake {verb} {id}"),
            reached: false,
            note: None,
            source: std::io::Error::other("lost (seeded)").into(),
        });
    }
    Ok(())
}

// Backend =============================================================================================================

impl Store {
    /// The entry `snapshot` was read from, which must still be there, still marked and still the
    /// text the snapshot saw, as of this lock: no clone can change the id between the gate and
    /// the verb. Ownership errors beat [`Error::NoManager`].
    fn confirm(&mut self, snapshot: &Artifact) -> Result<&mut Entry> {
        let id = snapshot.id();
        let current = flow::require_marked(id, self.read(id)?)?;
        if current.entry.text != snapshot.entry.text {
            return Err(Error::ConcurrentChange {
                id: id.as_str().to_string(),
                path: None,
            });
        }
        self.manager()?;
        self.entries.get_mut(id.as_str()).ok_or_else(|| Error::NotInstalled {
            id: id.as_str().to_string(),
        })
    }

    /// What was seeded to happen at `id` ([`Store::interlopers`]) happens. Whether anything was.
    fn interlope(&mut self, id: &str) -> bool {
        match self.interlopers.remove(id) {
            None => return false,
            Some(None) => {
                self.entries.remove(id);
            }
            Some(Some(text)) => {
                let entry = Entry {
                    text,
                    enabled: self.entries.get(id).is_some_and(|entry| entry.enabled),
                    state: State::Stopped,
                    runs: Runs::default(),
                };
                self.entries.insert(id.to_string(), entry);
            }
        }
        true
    }
}

impl Fake {
    /// `enable` and `disable`: `Raced` when something was seeded to happen meanwhile.
    fn set_enabled(&self, snapshot: &Artifact, enabled: bool) -> Result<EnableOutcome> {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        if state.interlope(snapshot.id().as_str()) {
            return Ok(EnableOutcome::Raced);
        }
        state.confirm(snapshot)?.enabled = enabled;
        Ok(EnableOutcome::Done)
    }

    /// [`Fake::seed_native_restart`]'s restart of a service the gate passed. Recorded as `restart`.
    fn restart_natively(&self, snapshot: Artifact) -> Result<()> {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.calls.push(("restart", snapshot.id().as_str().to_string()));
        state.confirm(&snapshot).map(drop)
    }
}

/// What an install of [`Fake`] holds: whether a write made something besides the entry (see
/// [`Fake::seed_write_makes_something`]), and the times the install settled it.
pub struct FakeScope {
    state: Arc<Mutex<Store>>,
    made: bool,
}

impl crate::backend::Settle for FakeScope {
    /// Asks the standing only if a write made something (see [`Settle`](crate::backend::Settle)),
    /// as `CreatedDirs` settles: what was made is settled by `Yes` or
    /// `Unknown`, and after `No` it stays, so the next settle asks again.
    fn settle(&mut self, standing: impl FnOnce() -> Standing) {
        self.state.lock().expect("Fake mutex poisoned").settles += 1;
        if self.made && !matches!(standing(), Standing::No) {
            self.made = false;
        }
    }
}

impl Drop for FakeScope {
    fn drop(&mut self) {
        // A poisoned lock means a thread panicked under it: the count is not worth a second panic.
        if self.made
            && let Ok(mut state) = self.state.lock()
        {
            state.taken_back += 1;
        }
    }
}

impl crate::backend::Backend for Fake {
    type Definition = String;
    type Snapshot = Artifact;
    type InstallScope = FakeScope;
    type Reservation = ();
    type Run = FakeRun;
    /// The id, and how many [`Fake::calls`] came before the mark.
    type LogMark = (String, usize);

    /// Records the steps asked for, and fails if they include the step [`Fake::seed_prepare_fails`]
    /// named. Makes nothing ready: the fake draws nothing.
    fn reserve(&self, steps: &[Step], budget: Budget) -> Result<()> {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.prepared.push((steps.to_vec(), budget));
        if state.prepare_fails.is_some_and(|failing| steps.contains(&failing)) {
            return Err(Error::Reservation {
                id: None,
                source: std::io::Error::other("injected test failure"),
            });
        }
        Ok(())
    }

    /// An opaque id, then no manager. Before `read`, which has no way to say a manager is missing.
    fn begin_install(
        &self,
        spec: &DaemonSpec,
        _desired: &String,
        writes: impl FnOnce() -> Result<bool>,
        _reservation: &mut (),
    ) -> Result<FakeScope> {
        // Not under the mutex: `writes` reads through this fake.
        let reads_ahead = self.state.lock().expect("Fake mutex poisoned").reads_ahead;
        if reads_ahead {
            let writes = writes()?;
            self.state.lock().expect("Fake mutex poisoned").read_ahead.push(writes);
        }
        let state = self.state.lock().expect("Fake mutex poisoned");
        if state.opaque.contains(spec.common().id.as_str()) {
            return Err(Store::undetermined(&spec.common().id));
        }
        state.manager()?;
        Ok(FakeScope {
            state: Arc::clone(&self.state),
            made: false,
        })
    }

    fn render(&self, spec: &DaemonSpec) -> Result<String> {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.resolve_account(spec)?;
        if state.no_provider {
            return Err(Error::NoShimProvider);
        }
        let mut text = generate(spec);
        if let Some(host) = &state.host {
            text.push_str(&format!("{HOST_LINE}{host}\n"));
        }
        Ok(text)
    }

    /// `spec` with the host the installed text names, if any, whatever the provider names now.
    /// Reads what is installed to find it, as SCM's does, so it fails where [`Fake::seed_installed_fails`]
    /// makes that read fail.
    fn regenerate(&self, spec: &DaemonSpec, snapshot: &Artifact) -> Result<String> {
        let state = self.state.lock().expect("Fake mutex poisoned");
        if state.live_status_gone.contains(snapshot.id().as_str()) {
            return Err(Error::NotInstalled {
                id: snapshot.id().as_str().to_string(),
            });
        }
        if let Some(failure) = state.installed_fails.get(snapshot.id().as_str()) {
            return Err(failure.0());
        }
        state.resolve_account(spec)?;
        let mut text = generate(spec);
        if let Some(host) = snapshot.entry.text.lines().find_map(|l| l.strip_prefix(HOST_LINE)) {
            text.push_str(&format!("{HOST_LINE}{host}\n"));
        }
        Ok(text)
    }

    fn render_for_install(&self, spec: &DaemonSpec) -> Result<String> {
        let definition = self.render(spec)?;
        if let User::Name(user) = &spec.common().user {
            let state = self.state.lock().expect("Fake mutex poisoned");
            if state.unfit_for_install.contains(user) {
                return Err(Error::Invalid {
                    daemon: spec.common().id.to_string(),
                    message: "unfit for install (seeded)".to_string(),
                    source: None,
                });
            }
        }
        Ok(definition)
    }

    fn read(&self, id: &Id) -> Result<ReadOutcome<Artifact>> {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.read(id)
    }

    /// Recorded (see [`Fake::install_reads`]), then what `read` answers: the fake has one store.
    fn read_for_install(&self, spec: &DaemonSpec) -> Result<ReadOutcome<Artifact>> {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        let id = &spec.common().id;
        state.install_reads.push(id.as_str().to_string());
        let nth = state.install_reads.iter().filter(|read| *read == id.as_str()).count();
        if state.install_read_fails.get(id.as_str()) == Some(&nth) {
            return Err(Store::undetermined(id));
        }
        state.read(id)
    }

    fn installed(&self, snapshot: &Artifact) -> Result<InstalledDefinition<String>> {
        let id = snapshot.id();
        let state = self.state.lock().expect("Fake mutex poisoned");
        if let Some(failure) = state.installed_fails.get(id.as_str()) {
            return Err(failure.0());
        }
        Ok(InstalledDefinition {
            definition: snapshot.entry.text.clone(),
            external: state
                .externals
                .get(id.as_str())
                .cloned()
                .unwrap_or(ExternalConfig::Absent),
            warning: state.installed_warnings.get(id.as_str()).cloned(),
        })
    }

    /// Keeps the entry's enablement and run state across an update. Writes nothing and returns
    /// `Raced` unless the entry is still the text `snapshot` saw (`None`: still absent).
    fn write(
        &self,
        spec: &DaemonSpec,
        definition: &String,
        _outcome: &Outcome,
        snapshot: Option<&Artifact>,
        scope: &mut FakeScope,
        _reservation: &mut (),
    ) -> Result<WriteOutcome> {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.interlope(spec.common().id.as_str());
        state.writes += 1;
        scope.made |= state.write_makes.contains(spec.common().id.as_str());
        if let Some(left) = state.write_races.get_mut(spec.common().id.as_str())
            && *left > 0
        {
            *left -= 1;
            return Ok(WriteOutcome::Raced);
        }
        let current = state.entries.get(spec.common().id.as_str());
        if current.map(|e| &e.text) != snapshot.map(|s| &s.entry.text) {
            return Ok(WriteOutcome::Raced);
        }
        let (enabled, run_state, runs) =
            current
                .map(|e| (e.enabled, e.state, e.runs))
                .unwrap_or((false, State::Stopped, Runs::default()));
        // A run in flight survives an update, and so does an unknown state. Anything else rests as
        // the new kind does: a task is never `Failed`, a failed run being its `last_result`, but a
        // service keeps the failure it was seeded with.
        let run_state = match (spec.kind(), run_state) {
            (_, State::Running | State::Unknown) => run_state,
            (DaemonKind::Service, State::Failed) => State::Failed,
            _ => at_rest(spec.kind()),
        };
        state.entries.insert(
            spec.common().id.as_str().to_string(),
            Entry {
                text: definition.clone(),
                enabled,
                state: run_state,
                runs,
            },
        );
        Ok(WriteOutcome::Done)
    }

    fn ensure_beside(
        &self,
        spec: &DaemonSpec,
        _definition: &String,
        _snapshot: &Artifact,
        scope: &mut FakeScope,
        _reservation: &mut (),
    ) -> Result<()> {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.ensures += 1;
        scope.made |= state.write_makes.contains(spec.common().id.as_str());
        match state.ensure_fails.get(spec.common().id.as_str()) {
            Some(failure) => Err(failure.0()),
            None => Ok(()),
        }
    }

    /// Counts the asks: the scope asks only after a write that made something.
    fn standing(&self, _spec: &DaemonSpec, _definition: &String) -> Standing {
        self.state.lock().expect("Fake mutex poisoned").standings += 1;
        Standing::Yes
    }

    fn live_status(&self, snapshot: &Artifact) -> Result<Status> {
        let id = snapshot.id();
        let state = self.state.lock().expect("Fake mutex poisoned");
        state.manager()?;
        if let Some(failure) = state.live_status_fails.get(id.as_str()) {
            return Err(failure.0());
        }
        if state.live_status_gone.contains(id.as_str()) {
            return Err(Error::NotInstalled {
                id: id.as_str().to_string(),
            });
        }
        let common = DaemonStatus {
            state: snapshot.entry.state,
            pid: pid_for(snapshot.entry.state),
            enabled: snapshot.entry.enabled,
        };
        Ok(if snapshot.kind() == DaemonKind::Task {
            let runs = snapshot.entry.runs;
            Status::Task(TaskStatus {
                common,
                last_result: runs.last_result,
                last_run: runs.last_run,
                next_run: runs.next_run,
            })
        } else {
            Status::Service(common)
        })
    }

    /// Recorded as `task_state`. The state alone, as the systemd backend reads it: a seeded failure
    /// of the whole `live_status` is not this read's.
    fn task_state(&self, snapshot: &Artifact) -> Result<State> {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.manager()?;
        state.calls.push(("task_state", snapshot.id().as_str().to_string()));
        Ok(snapshot.entry.state)
    }

    /// Aggregates first, then the opaque ids last-to-first: `ServiceManager::list` promises no
    /// ordering at all, so a caller that renders this order instead of imposing its own must fail
    /// a test rather than pass by luck. An opaque id is never classified from the entry its failed
    /// read would have found.
    fn scan(&self) -> Scan<Artifact> {
        let state = self.state.lock().expect("Fake mutex poisoned");
        let aggregates = state.aggregates.iter().map(|reason| Installed::Undetermined {
            name: None,
            reason: Reason::said(reason.clone()),
        });
        let opaque = state.opaque.iter().rev().map(|name| Installed::Undetermined {
            name: Some(name.clone()),
            reason: Reason::failed(opaque_reason()),
        });
        Scan {
            entries: state
                .entries
                .iter()
                .filter(|(name, _)| !state.opaque.contains(*name))
                .map(|(name, entry)| (name.clone(), ScanEntry::of(name, Store::classify(entry), Artifact::new)))
                .collect(),
            reported: aggregates.chain(opaque).collect(),
        }
    }

    /// A run in flight is stopped first, and recorded as `stop`, unless `in_flight` leaves it alone: the
    /// Fake has no process to keep, so what it models of a left run is that nothing was sent to it.
    fn uninstall(&self, snapshot: Artifact, in_flight: RunInFlight, _reservation: &mut ()) -> Result<()> {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        let running = state.confirm(&snapshot)?.state == State::Running;
        if running && in_flight == RunInFlight::Stop {
            state.calls.push(("stop", snapshot.id().as_str().to_string()));
        }
        state.entries.remove(snapshot.id().as_str());
        Ok(())
    }

    /// Recorded as `uninstall_absent`, and fails where [`Fake::seed_absent_cleanup_fails`] says. An absent
    /// id has no run to stop or leave, so `in_flight` changes nothing.
    fn uninstall_absent(&self, id: &Id, _in_flight: RunInFlight) -> Result<()> {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.calls.push(("uninstall_absent", id.as_str().to_string()));
        match &state.absent_cleanup_fails {
            Some(failure) => Err(failure.0()),
            None => Ok(()),
        }
    }

    fn enable(&self, snapshot: Artifact, _reservation: &mut ()) -> Result<EnableOutcome> {
        self.set_enabled(&snapshot, true)
    }

    fn disable(&self, snapshot: Artifact) -> Result<EnableOutcome> {
        self.set_enabled(&snapshot, false)
    }

    fn start(&self, snapshot: Artifact, budget: Budget, deadline: Deadline, _reservation: &mut ()) -> Result<()> {
        let id = snapshot.id();
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        // Recorded once the gate has passed, ahead of every check below: `calls` answers "was this
        // attempted", not whether it succeeded or changed anything.
        state.calls.push(("start", id.as_str().to_string()));
        state.start_deadlines.push(("start", deadline));
        in_doubt(&state, id)?;
        let stalls = state.start_stalls.contains(id.as_str());
        let not_started = state.not_started.get(id.as_str()).copied();
        let entry = state.confirm(&snapshot)?;
        // A task's start requests a run and reads no budget: nothing to stall, nothing to wait for.
        if snapshot.kind() == DaemonKind::Task {
            entry.state = State::Running;
            return Ok(());
        }
        if stalls {
            // No confirmation is coming, so the state is left as it was on every branch `stalled` takes.
            return stalled(id, "running", budget);
        }
        // Request-only establishes nothing, here as in every real backend.
        if budget.waits() {
            if let Some(keep_alive) = not_started {
                return Err(Error::NotStarted {
                    id: id.to_string(),
                    keep_alive,
                    source: None,
                });
            }
            entry.state = State::Running;
        }
        Ok(())
    }

    fn mark_log(&self, snapshot: &Artifact, deadline: Deadline) -> (String, usize) {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        let mark = (snapshot.id().to_string(), state.calls.len());
        state.log_reads.push(("mark", mark.0.clone(), mark.1));
        state.start_deadlines.push(("mark", deadline));
        mark
    }

    fn log_since(&self, (id, calls): (String, usize), deadline: Deadline) -> LogTail {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        let log = state.start_logs.remove(&id);
        state.log_reads.push(("since", id.clone(), calls));
        state.start_deadlines.push(("since", deadline));
        log.unwrap_or_else(|| panic!("the log of `{id}` was read: `Fake::seed_start_log` it"))
    }

    /// Only once [`Fake::seed_native_restart`]ed. Request-only, so it settles
    /// nothing, as for `start`.
    fn request_restart(&self) -> Option<NativeRestart<Self>> {
        let state = self.state.lock().expect("Fake mutex poisoned");
        state
            .native_restart
            .then_some(Fake::restart_natively as NativeRestart<Self>)
    }

    /// Models the strictest manager the contract allows, SCM's: a service
    /// still `Running` refuses the start, since the request-only `stop` before
    /// it settled nothing. Recorded as `start`, which is what it asks for.
    fn request_start_after_stop(&self, snapshot: Artifact, _reservation: &mut ()) -> Result<()> {
        let id = snapshot.id();
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.calls.push(("start", id.as_str().to_string()));
        in_doubt(&state, id)?;
        if state.confirm(&snapshot)?.state == State::Running {
            return Err(Error::os(
                format!("start `{id}`"),
                std::io::Error::other(
                    "ERROR_SERVICE_ALREADY_RUNNING: the stop issued before the start has not taken effect",
                ),
            ));
        }
        Ok(())
    }

    fn stop(&self, snapshot: Artifact, budget: Budget, _reservation: &mut ()) -> Result<()> {
        let id = snapshot.id();
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.calls.push(("stop", id.as_str().to_string()));
        lost(&state.stop_in_doubt, "stop", id)?;
        let stalls = state.stop_stalls.contains(id.as_str());
        let entry = state.confirm(&snapshot)?;
        if stalls {
            return stalled(id, "stopped", budget);
        }
        // Idempotent, as `ServiceManager::stop` requires of every backend.
        // Request-only settles nothing, as for `start`: the Fake models the
        // contract's minimum, not launchd's blocking `bootout`.
        if budget.waits() {
            entry.state = at_rest(snapshot.kind());
        }
        Ok(())
    }

    /// A running service becomes [`State::Failed`], with no pid: the Fake models the kill and
    /// nothing of the restart policy that follows it. A running task goes back to [`State::Idle`]
    /// with `last_result` `Signal(9)`, as a killed run is a result, not a state. Any other state has
    /// no process to end.
    fn kill(&self, snapshot: Artifact, _reservation: &mut ()) -> Result<()> {
        let id = snapshot.id();
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.calls.push(("kill", id.as_str().to_string()));
        let entry = state.confirm(&snapshot)?;
        if entry.state != State::Running {
            return Err(Error::NotRunning {
                id: id.as_str().to_string(),
            });
        }
        if snapshot.kind() == DaemonKind::Task {
            entry.state = State::Idle;
            entry.runs.last_result = Some(Exit::Signal(9));
        } else {
            entry.state = State::Failed;
        }
        Ok(())
    }

    /// Recorded as `begin_run`, once the gate has passed. Leaves the task's state alone: a run of the
    /// Fake is its script ([`Fake::seed_run_exit`]), not a process.
    fn begin_run(&self, snapshot: Artifact, _reservation: &mut (), notes: &mut dyn std::io::Write) -> Result<FakeRun> {
        let id = snapshot.id();
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.calls.push(("begin_run", id.as_str().to_string()));
        state.confirm(&snapshot)?;
        let script = state.run_scripts.get(id.as_str()).cloned().unwrap_or_default();
        if let Some(failure) = &script.begin_fails {
            return Err(failure.0());
        }
        if let Some(note) = &script.note {
            crate::manager::output::show(notes, note.as_bytes())?;
        }
        let log = script.writes.map(|(path, text)| {
            // What the run appends is after the length measured here, which is before it was requested.
            let offset = crate::manager::output::length_of(&path).unwrap_or(0);
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap_or_else(|e| panic!("Fake: cannot open the seeded log {}: {e}", path.display()));
            std::io::Write::write_all(&mut file, text.as_bytes()).expect("Fake: cannot write the seeded log");
            (path, offset)
        });
        Ok(FakeRun {
            id: id.clone(),
            state: Arc::clone(&self.state),
            log,
            marker: script.marker,
            exit: script.exit.unwrap_or(Exit::Code(0)),
            wait_fails: script.wait_fails,
        })
    }
}

/// A run of [`Fake`]: its script, answered when waited for.
pub(crate) struct FakeRun {
    id: Id,
    state: Arc<Mutex<Store>>,
    log: Option<(PathBuf, u64)>,
    marker: Option<(&'static str, String)>,
    exit: Exit,
    wait_fails: Option<Failure>,
}

impl RunHandle for FakeRun {
    fn output(&self) -> OutputSource {
        match &self.log {
            Some((path, offset)) => OutputSource::LogFile {
                path: path.clone(),
                offset: *offset,
                marker: self.marker.as_ref().map(|(prefix, line)| Marker {
                    prefix,
                    line: line.clone(),
                    id_len: 32,
                    earlier_start_possible: true,
                }),
            },
            None => OutputSource::None,
        }
    }

    fn wait(self) -> Result<Exit> {
        let mut state = self.state.lock().expect("Fake mutex poisoned");
        state.calls.push(("wait_run", self.id.as_str().to_string()));
        match self.wait_fails {
            Some(failure) => Err(failure.0()),
            None => Ok(self.exit),
        }
    }
}

#[cfg(test)]
#[path = "fake_tests.rs"]
pub(crate) mod fake_tests;
