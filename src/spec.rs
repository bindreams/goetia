//! `goetia.yaml`: types, parsing, resolution, and the injection validation
//! gate.
//!
//! `RawSpec -> DaemonSpec` (see `resolve`) is the crate's parse-don't-validate
//! boundary. A [`DaemonSpec`] has passed every field rule, so nothing
//! downstream re-derives them; only [`ServiceSpec::new`] makes a [`ServiceSpec`], from the
//! plain-data [`ServiceFields`]. [`load`] and `blob::decode` go through it.
//!
//! A daemon may also carry a `backend-specific:` block overriding its
//! fields per [`BackendKind`]; see `overrides`'s module doc for the
//! manifest-facing reference.

mod backend;
mod field;
mod interpolate;
mod no_null;
mod overrides;
mod program_hints;
mod raw;
mod resolve;
mod schedule;
mod stop_action;
mod user;
mod vars;

#[cfg(test)]
pub(crate) mod test_support;

pub use backend::BackendKind;
pub(crate) use resolve::invalid;
pub use resolve::load;
pub(crate) use schedule::DaySelection;
pub use schedule::{CronField, DayRule, HashSeed, Schedule};
pub use stop_action::{NativeSignal, StopAction, StopSignal};
pub use user::{AccountId, User};

// Read by `crate::backend::scm::generate` and `crate::backend::systemd::generate`, which cannot see through the
// private `mod backend;`.
// `windows_only_account` stays out of this line: only `BackendKind::error` reads it, inside
// `spec::backend`.
pub(crate) use backend::{scm_restart_delay, systemd_defect, systemd_raw_value_defect, windows_builtin};
#[cfg(windows)]
pub(crate) use stop_action::StopRequest;
// Read by `diff`, which renders what a stop action writes.
pub(crate) use stop_action::Written;
// Named from `generate_tests.rs` alone.
#[cfg(test)]
pub(crate) use backend::MAX_SC_ACTION_DELAY;
// Named from `generate_tests.rs` alone; production code only infers it from `windows_builtin`.
#[allow(unused_imports)]
pub(crate) use backend::Builtin;

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use crate::error::{Error, Hint};

// Id ==================================================================================================================

/// Every daemon id (and only a daemon id) must match this pattern: ASCII
/// letters, digits, `.`, `_`, `-`, 1 to 80 characters. Loose enough for a
/// docker-compose-style key, tight enough that the id is always usable
/// unescaped as a systemd unit name, a launchd label component, and an SCM
/// service name. Ids differing only in case are both valid; where the manager
/// does not tell them apart, `install` refuses the second (see
/// [`crate::decide::Outcome::RefuseOtherDaemon`]).
fn is_valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 80
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A daemon id that has already been checked against `is_valid_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Id(String);

impl Id {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for Id {
    type Error = Error;

    fn try_from(value: String) -> Result<Self, Error> {
        if is_valid_id(&value) {
            Ok(Id(value))
        } else {
            Err(Error::Invalid {
                daemon: value.clone(),
                message: format!("id `{value}` does not match the required pattern ^[A-Za-z0-9._-]{{1,80}}$"),
                hints: Vec::new(),
                source: None,
            })
        }
    }
}

impl TryFrom<&str> for Id {
    type Error = Error;

    fn try_from(value: &str) -> Result<Self, Error> {
        Id::try_from(value.to_owned())
    }
}

impl std::str::FromStr for Id {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        Id::try_from(s)
    }
}

// DaemonSpec ==========================================================================================================

/// The fields every kind of daemon has, before goetia checks them: plain data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonFields {
    pub id: Id,
    pub name: String,
    pub command: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub user: User,
    pub logs: Option<PathBuf>,
}

/// What a service is, before goetia checks it: plain data a consumer fills in and passes to
/// [`ServiceSpec::new`]. It has no methods, so `Deref` from a [`ServiceSpec`] exposes only fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceFields {
    pub common: DaemonFields,
    pub restart: Restart,
    pub restart_delay: Option<Duration>,
    pub protocol: Protocol,
    pub stop_action: StopAction,
}

/// A service goetia has checked: it passed every field rule. Only [`ServiceSpec::new`] makes one;
/// fields read through `Deref`, there is no `DerefMut`.
///
/// A generator may rely on all of these:
/// - `command` is non-empty and `command[0]` is an absolute path;
/// - `cwd` and `logs`, when set, are absolute paths;
/// - no emitted field (`name`, `command`, `cwd`, `logs`, `env` keys and values, `user`) holds a
///   control character or an XML noncharacter;
/// - `cwd` and `logs` are valid UTF-8;
/// - every `env` key is non-empty and has no `=`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSpec(ServiceFields);

impl ServiceSpec {
    /// Check `fields` against the field rules and wrap them. Fails with [`Error::Invalid`] naming
    /// the field.
    pub fn new(fields: ServiceFields) -> Result<ServiceSpec, Error> {
        resolve::check_fields(&fields.common)?;
        resolve::check_stop_action(&fields.common.id, &fields.stop_action)?;
        Ok(ServiceSpec(fields))
    }

    /// Give the fields back, to build a variant and check it with [`ServiceSpec::new`].
    pub fn into_fields(self) -> ServiceFields {
        self.0
    }
}

impl std::ops::Deref for ServiceSpec {
    type Target = ServiceFields;

    fn deref(&self) -> &ServiceFields {
        &self.0
    }
}

/// What a task is, before goetia checks it: plain data a consumer fills in and passes to
/// [`TaskSpec::new`]. It has no methods, so `Deref` from a [`TaskSpec`] exposes only fields.
///
/// `schedule` is `None` for a task nothing starts on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskFields {
    pub common: DaemonFields,
    pub schedule: Option<Schedule>,
    pub stop_action: StopAction,
}

/// A task goetia has checked: it passed every field rule. Only [`TaskSpec::new`] makes one; fields
/// read through `Deref`, there is no `DerefMut`. [`ServiceSpec`]'s guarantees about `common` hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSpec(TaskFields);

impl TaskSpec {
    /// Check `fields` against the field rules and wrap them. Fails with [`Error::Invalid`] naming
    /// the field.
    pub fn new(fields: TaskFields) -> Result<TaskSpec, Error> {
        resolve::check_fields(&fields.common)?;
        resolve::check_stop_action(&fields.common.id, &fields.stop_action)?;
        Ok(TaskSpec(fields))
    }

    /// Give the fields back, to build a variant and check it with [`TaskSpec::new`].
    pub fn into_fields(self) -> TaskFields {
        self.0
    }
}

impl std::ops::Deref for TaskSpec {
    type Target = TaskFields;

    fn deref(&self) -> &TaskFields {
        &self.0
    }
}

/// A daemon goetia has checked, of one of the kinds goetia installs. No `Deref`: read the fields
/// every kind has with [`DaemonSpec::common`], and match the variant for the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonSpec {
    Service(ServiceSpec),
    Task(TaskSpec),
}

impl DaemonSpec {
    /// The fields every kind of daemon has.
    pub fn common(&self) -> &DaemonFields {
        match self {
            DaemonSpec::Service(service) => &service.common,
            DaemonSpec::Task(task) => &task.common,
        }
    }

    /// What a stop of this daemon asks of it.
    pub fn stop_action(&self) -> &StopAction {
        match self {
            DaemonSpec::Service(service) => &service.stop_action,
            DaemonSpec::Task(task) => &task.stop_action,
        }
    }

    /// Which kind of daemon this is.
    pub fn kind(&self) -> DaemonKind {
        match self {
            DaemonSpec::Service(_) => DaemonKind::Service,
            DaemonSpec::Task(_) => DaemonKind::Task,
        }
    }
}

impl From<ServiceSpec> for DaemonSpec {
    fn from(service: ServiceSpec) -> Self {
        DaemonSpec::Service(service)
    }
}

impl From<TaskSpec> for DaemonSpec {
    fn from(task: TaskSpec) -> Self {
        DaemonSpec::Task(task)
    }
}

/// The kinds of daemon goetia installs, as [`DaemonSpec::kind`] reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonKind {
    Service,
    Task,
}

impl DaemonKind {
    /// Every variant.
    pub const ALL: [DaemonKind; 2] = [DaemonKind::Service, DaemonKind::Task];

    /// The one spelling of the kind, used for `--json`, text output, the manifest's `type:` value and
    /// error messages. [`Serialize`](serde::Serialize) and [`Display`](std::fmt::Display) go through
    /// here, so they cannot drift. A blob persists a task's `type` separately: a serde attribute in
    /// `blob.rs`, which needs a literal.
    pub fn as_str(self) -> &'static str {
        match self {
            DaemonKind::Service => "service",
            DaemonKind::Task => "task",
        }
    }

    /// The kind whose [`as_str`](DaemonKind::as_str) is exactly `text`.
    pub fn parse(text: &str) -> Option<DaemonKind> {
        DaemonKind::ALL.into_iter().find(|kind| kind.as_str() == text)
    }

    pub fn other(self) -> DaemonKind {
        match self {
            DaemonKind::Service => DaemonKind::Task,
            DaemonKind::Task => DaemonKind::Service,
        }
    }
}

impl std::fmt::Display for DaemonKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl serde::Serialize for DaemonKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Restart policy. Corresponds to systemd's `Restart=`, launchd's
/// `KeepAlive`, and SCM recovery actions.
///
/// Parsed from its authored kebab-case string by `resolve::parse_restart`,
/// not derived `Deserialize`: `RawSpec::restart` is a `String` so a `${VAR}`
/// reference can be interpolated before this type is produced; a derived
/// `Deserialize` would fail on the unresolved placeholder at YAML-parse time.
///
/// The scm generator refuses `Always`, whose recovery actions never fire after a clean exit. For
/// scm it survives only in blobs installed before that refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restart {
    Never,
    OnFailure,
    Always,
}

/// Whether Goetia runs the command directly (via `goetia-shim` on Windows)
/// or the command is itself expected to behave as a native service.
///
/// Parsed from its authored kebab-case string (`plain`, `native`) by `resolve::parse_protocol`.
/// Not a derived `Deserialize`: its raw field (`RawSpec::protocol`, authored as `protocol:`) is an
/// `Option<String>`, and a value holding `$` is left unparsed at resolve time while substitution is pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Plain,
    Native,
}

/// What [`load`] makes of a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub spec: DaemonSpec,
    pub warnings: Vec<Warning>,
    /// Set where the spec's `command[0]` is other text than the manifest's.
    pub normalization: Option<Normalization>,
}

/// A `command[0]` that goetia resolved: `install` says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Normalization {
    /// As the manifest has it, after substitution from `.env`.
    pub written: String,
    /// The absolute path the spec holds.
    pub resolved: String,
}

/// A non-fatal parse/resolve-time advisory: a property was accepted but
/// cannot be faithfully honored on some platform, or will be silently
/// transformed (e.g. a sub-second `restart-delay` rounded up for launchd).
/// Every CLI command that parses a manifest prints these to stderr.
///
/// `id` is `None` for a manifest-level advisory that belongs to the file
/// rather than the daemon — e.g. a drive-relative `-f` argument, resolved
/// by `resolve::absolutize` before any check of the daemon runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    pub id: Option<Id>,
    pub message: String,
    /// What to do about it.
    pub hints: Vec<Hint<'static>>,
}

#[cfg(test)]
#[path = "spec_tests.rs"]
mod spec_tests;
