//! The system journal, read through `journalctl`: what the manager wrote about a task's runs, and the
//! output a run wrote.
//!
//! A seam of its own ([`Journal`]) beside [`Client`](crate::backend::client::Client), which runs a
//! program to completion or a deadline and has no way to hand over what a program writes as it is
//! written. Every query passes `-a` (a `MESSAGE` of 4088 bytes or more is `null` in JSON without it)
//! and `-o json`; a field is a string, or an array of byte numbers where it is not UTF-8, and both
//! decode, to the bytes they are.
//!
//! Three reads: newest first (`status` asks it), following (the start's identity, a run's exit and its
//! output), and after a cursor (what a run's output still holds once its follower is stopped). A run's
//! entries (what the manager wrote when it started, and how its main process ended) are the
//! `MESSAGE_ID`s below, measured on systemd 255 (knowledge base: "A oneshot run ends in a different
//! journal entry per outcome").

mod journalctl;

#[cfg(test)]
pub(super) mod fake;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::backend::bounded::Reservation;
use crate::error::{Error, Result};
use crate::manager::Exit;
use crate::manager::budget::Deadline;

pub(super) use journalctl::Journalctl;

/// "Starting `<unit>`...": the manager began a run. Carries the run's `INVOCATION_ID` and the job's
/// `JOB_ID`.
pub(super) const STARTING: &str = "7d4958e842da4a758f6c1cdc7b36dcc5";

/// "Main process exited": a run's main process ended with `EXIT_CODE` (`exited`, `killed` or
/// `dumped`) and `EXIT_STATUS` (the exit status, or the signal's number).
pub(super) const MAIN_PROCESS_EXITED: &str = "98e322203f7a4ed290d09fe03c09fe15";

/// "Failed with result": the unit failed, with `UNIT_RESULT` (`exit-code`, `signal`, `resources` and
/// so on). Written after a main process's "Main process exited", so it comes first only
/// when no exit was recorded.
pub(super) const FAILED_WITH_RESULT: &str = "d9b373ed55a64feb8242e02dbe79a49c";

/// "Deactivated successfully": a run ended with exit status 0, which has no "Main process exited"
/// entry of its own.
pub(super) const DEACTIVATED: &str = "7ad2d189f7e94e70a38c781354912448";

/// "Scheduled restart job": the manager is about to start a unit again under `Restart=`. Carries the `INVOCATION_ID`
/// of the run that ended.
pub(super) const RESTART_SCHEDULED: &str = "5eb03494b6584870a536b337290809b3";

// Match / Entry =======================================================================================================

/// What `journalctl` is asked to read: one `FIELD=value` match, or [`Match::of_unit`]. An entry is read when it
/// holds, for each field a query matches on, one of the query's values: matches on one field are alternatives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Match {
    name: &'static str,
    value: String,
}

impl Match {
    pub(super) fn new(name: &'static str, value: impl Into<String>) -> Match {
        debug_assert_ne!(name, JOB_ID, "a job's entries are read through `Job`");
        Match {
            name,
            value: value.into(),
        }
    }

    /// Every entry by and about `unit`: what its processes wrote, and what the manager wrote of it. `journalctl`
    /// makes the match itself, of fields that are alternatives across names, which one `FIELD=value` cannot say.
    pub(super) fn of_unit(unit: &str) -> Match {
        Match::new("--unit", unit)
    }

    /// Every entry with the job number `number`, of an older manager's job too: only [`Job`] can tell them apart.
    fn of_number(number: u64) -> Match {
        Match {
            name: JOB_ID,
            value: number.to_string(),
        }
    }

    /// The argument `journalctl` takes it as.
    pub(super) fn argument(&self) -> String {
        format!("{}={}", self.name, self.value)
    }

    /// Whether this is a match on the field `field`.
    fn is(&self, field: &str) -> bool {
        self.name == field
    }
}

/// The field with the number of the job an entry is of.
const JOB_ID: &str = "JOB_ID";

/// Where in the journal an entry is: its `__CURSOR`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Cursor(String);

impl Cursor {
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }

    #[cfg(test)]
    pub(super) fn of(cursor: &str) -> Cursor {
        Cursor(cursor.to_string())
    }
}

/// One journal entry: its fields, each as the bytes the journal holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    fields: BTreeMap<String, Vec<u8>>,
}

impl Entry {
    /// The field `name` as text, if the entry has it and it is UTF-8. Every field goetia reads to
    /// identify an entry is.
    pub(super) fn get(&self, name: &str) -> Option<&str> {
        self.bytes(name).and_then(|bytes| std::str::from_utf8(bytes).ok())
    }

    /// The field `name` as the journal holds it.
    pub(super) fn bytes(&self, name: &str) -> Option<&[u8]> {
        self.fields.get(name).map(Vec::as_slice)
    }

    /// When the entry was written: its `__REALTIME_TIMESTAMP`, in microseconds.
    pub(super) fn realtime(&self) -> Result<SystemTime> {
        self.get("__REALTIME_TIMESTAMP")
            .and_then(|micros| micros.parse::<u64>().ok())
            .map(|micros| UNIX_EPOCH + Duration::from_micros(micros))
            .ok_or_else(|| lacks("a time"))
    }

    /// When journald took the entry in: its `__MONOTONIC_TIMESTAMP`, in microseconds of the clock [`ManagerStart`] is
    /// on.
    fn monotonic(&self) -> Result<u64> {
        self.get("__MONOTONIC_TIMESTAMP")
            .and_then(|micros| micros.parse().ok())
            .ok_or_else(|| lacks("a monotonic time"))
    }

    /// Where the entry is in the journal.
    pub(super) fn cursor(&self) -> Result<Cursor> {
        self.get("__CURSOR")
            .map(|cursor| Cursor(cursor.to_string()))
            .ok_or_else(|| lacks("a cursor"))
    }

    /// One line of `journalctl -o json`.
    pub(super) fn parse(line: &[u8]) -> Result<Entry> {
        let value: serde_json::Value = serde_json::from_slice(line)
            .map_err(|e| Error::os("read an entry of the journal's JSON", std::io::Error::other(e)))?;
        let serde_json::Value::Object(object) = value else {
            return Err(lacks("an object"));
        };
        let fields = object
            .into_iter()
            .filter_map(|(name, value)| field_bytes(&value).map(|bytes| (name, bytes)))
            .collect();
        Ok(Entry { fields })
    }

    /// This entry, stored `micros` after the kernel's boot.
    #[cfg(test)]
    pub(super) fn stored_at(mut self, micros: u64) -> Entry {
        self.fields
            .insert("__MONOTONIC_TIMESTAMP".to_string(), micros.to_string().into_bytes());
        self
    }

    #[cfg(test)]
    pub(super) fn of(fields: &[(&str, &str)]) -> Entry {
        Entry {
            fields: fields
                .iter()
                .map(|(name, value)| (name.to_string(), value.as_bytes().to_vec()))
                .collect(),
        }
    }
}

/// A field's value as bytes: a string as it is, an array of byte numbers (a value that is not UTF-8,
/// or has a control character) as the bytes it is, and the first of an array of values (a field the
/// entry holds more than once). `null` is no field.
fn field_bytes(value: &serde_json::Value) -> Option<Vec<u8>> {
    use serde_json::Value;
    match value {
        Value::String(text) => Some(text.as_bytes().to_vec()),
        Value::Array(items) if items.iter().all(Value::is_number) => items
            .iter()
            .map(|n| n.as_u64().and_then(|n| u8::try_from(n).ok()))
            .collect(),
        Value::Array(items) => items.first().and_then(field_bytes),
        _ => None,
    }
}

/// An answer of `journalctl` without `what`.
pub(super) fn lacks(what: &str) -> Error {
    Error::IncompleteAnswer {
        command: "journalctl".to_string(),
        missing: vec![what.to_string()],
    }
}

/// The source of the [`Error::Os`] of a query whose deadline passed before `journalctl` was done, or before it was
/// asked.
#[derive(Debug, thiserror::Error)]
#[error("`journalctl` did not finish in time")]
pub(super) struct RanOut;

// Job =================================================================================================================

/// When the running manager started: its `UserspaceTimestampMonotonic`, in microseconds of the kernel's monotonic
/// clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ManagerStart(u64);

impl ManagerStart {
    /// The property's value as `systemctl show` prints it. `None` for what is no time, and for `0`, which is how
    /// systemd writes a time that was never set: it sets this one first thing, before it can be asked.
    pub(super) fn parse(value: &str) -> Option<ManagerStart> {
        value.parse().ok().filter(|micros| *micros != 0).map(ManagerStart)
    }
}

/// A job of the running manager.
///
/// Its number alone does not name it. Numbers restart with the manager, and a container's manager can restart within
/// one boot of the kernel, whose id the container has, so a journal that outlives the container has older jobs of the
/// same number. An entry stored before the manager started is of one of those, and is passed over: every journald that
/// stores this manager's entries was started by it. The bound is not the moment of the request, since a request can
/// join a job that is already running.
///
/// The bound does not hold where the monotonic clock goes back between two managers: a container given a time namespace
/// with another offset at each start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Job {
    number: u64,
    manager: ManagerStart,
}

impl Job {
    pub(super) fn new(number: u64, manager: ManagerStart) -> Job {
        Job { number, manager }
    }

    pub(super) fn number(self) -> u64 {
        self.number
    }

    fn query(self, unit: &str) -> [Match; 2] {
        [Match::new("UNIT", unit), Match::of_number(self.number)]
    }

    /// The manager's entries of this job of `unit`, as [`Journal::follow`] gives them. Those of an older manager come
    /// first and are not given, so every entry is checked for a rotation: the first one given can be a later one.
    pub(super) fn follow(
        self,
        journal: &dyn Journal,
        unit: &str,
        deadline: Deadline,
        draws: &mut Reservation,
    ) -> Result<Box<dyn Follower>> {
        let entries = journal.follow(
            Scope::Manager,
            &self.query(unit),
            None,
            RotationCheck::Throughout,
            deadline,
            draws,
        )?;
        Ok(Box::new(OfThisManager {
            entries,
            manager: self.manager,
        }))
    }

    /// The manager's entries of this job of `unit`, as [`Journal::read_after`] gives them.
    pub(super) fn read(
        self,
        journal: &dyn Journal,
        unit: &str,
        deadline: Deadline,
        draws: &mut Reservation,
    ) -> Result<Box<dyn Entries>> {
        let entries = journal.read_after(Scope::Manager, &self.query(unit), None, deadline, draws)?;
        Ok(Box::new(OfThisManager {
            entries,
            manager: self.manager,
        }))
    }
}

/// The entries of a query that were stored since `manager` started.
struct OfThisManager<T: ?Sized> {
    entries: Box<T>,
    manager: ManagerStart,
}

impl<T: Entries + ?Sized> Entries for OfThisManager<T> {
    fn next(&mut self) -> Result<Option<Entry>> {
        while let Some(entry) = self.entries.next()? {
            if entry.monotonic()? >= self.manager.0 {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }
}

impl<T: Follower + ?Sized> Follower for OfThisManager<T> {
    fn stop(&self) -> Stop {
        self.entries.stop()
    }
}

// Journal =============================================================================================================

/// Which of the journal's files a query reads. The one place the choice is made is `Journalctl`'s
/// argument list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    /// The manager's own entries about a unit, which are in the system journal: `journalctl --system`.
    /// An account outside `systemd-journal` that has a user journal of its own would otherwise open
    /// that file alone and get exit 0 and no entry, an empty answer that cannot be told from a unit
    /// that never ran. With the flag such an account opens no file, and `journalctl` fails ("No
    /// journal files were opened due to insufficient permissions"), which is the error a journal that
    /// cannot be read must be. A host whose journal holds no files still answers with nothing (exit 0).
    Manager,
    /// A unit's own output, which journald splits by uid (`SplitMode=uid`): a unit that runs as a
    /// regular uid writes to that uid's user journal, which `--system` would hide. Every file the
    /// reader may open, which for root is all of them. `run` needs a reader of the system journal
    /// anyway (`sync` is refused to an account that is not one).
    Output,
}

/// When a follower checks that its `journalctl` did not pass over a file a rotation renamed or replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RotationCheck {
    /// Before its first entry only. For a query whose answer no newer entry can overtake: later entries
    /// can be missing.
    AtStart,
    /// Before every entry, each of which must have a cursor. None is missing before one that is given.
    Throughout,
}

/// The system journal, as the systemd backend reads it. `newest_first` is the manager's entries
/// ([`Scope::Manager`]); `follow` and `read_after` take the [`Scope`] of what they read.
pub(super) trait Journal: Send + Sync {
    /// The entries `matches` select ([`Match`]), newest first. `Err` where the journal cannot be
    /// read at all, which is never an empty answer: a host with no journal files answers with none.
    fn newest_first(&self, matches: &[Match]) -> Result<Box<dyn Entries>>;

    /// The entries `matches` select, oldest first, as they are written: every one there is from the
    /// start of the boot (or, with `after`, from the entry after it), then each new one as it
    /// arrives. A journal rotation while the `journalctl` starts loses none. With
    /// [`RotationCheck::Throughout`] no later rotation does either. With [`RotationCheck::AtStart`] a
    /// later one can.
    ///
    /// On systemd 255.0, rotation or not, the first entry after `after` is skipped when `matches` do not
    /// select the entry `after` names. So is one after a rotation under [`RotationCheck::Throughout`],
    /// when journald has already deleted the last entry given.
    ///
    /// It ends only when stopped ([`Follower::stop`]) or dropped, and is an `Err` where `deadline` passes
    /// first. A query on `JOB_ID` is bound to the current boot, which can still hold older jobs of the same
    /// number: [`Job`] reads one job's entries. The `journalctl` writes its diagnostics to a temp file drawn from
    /// `draws`, which the caller made before it sent anything.
    fn follow(
        &self,
        scope: Scope,
        matches: &[Match],
        after: Option<&Cursor>,
        check: RotationCheck,
        deadline: Deadline,
        draws: &mut Reservation,
    ) -> Result<Box<dyn Follower>>;

    /// Every entry `matches` select after `cursor` (from the start of the boot for a query on
    /// `JOB_ID`, and of the journal otherwise, with none) that the journal holds at the call: one written
    /// earlier but not yet stored is missing ([`Journal::sync`]). They are given as they are read, so an `Err` can
    /// come after some of them. It is one where `deadline` passes before the last. Draws a temp file as
    /// [`Journal::follow`] does.
    ///
    /// "Every" holds across a journal rotation. With a `cursor`, systemd 255.0 can skip the first, as
    /// [`Journal::follow`] says.
    fn read_after(
        &self,
        scope: Scope,
        matches: &[Match],
        cursor: Option<&Cursor>,
        deadline: Deadline,
        draws: &mut Reservation,
    ) -> Result<Box<dyn Entries>>;

    /// Where the journal ends now: the cursor of its newest entry, in every journal the reader may
    /// open ([`Scope::Output`]); `None` for a journal with no entry. What is written after the call is
    /// after the cursor.
    fn tail(&self) -> Result<Option<Cursor>>;

    /// Waits until journald has stored everything sent to it before the call (`journalctl --sync`).
    fn sync(&self) -> Result<()>;
}

/// The entries of one query, as they are read. Dropping it ends the `journalctl` behind it.
pub(super) trait Entries: Send {
    /// The next entry, `None` once the query has no more. `Err` where the read failed, which is not
    /// the end of the entries.
    fn next(&mut self) -> Result<Option<Entry>>;
}

/// The entries of a query that does not end on its own.
pub(super) trait Follower: Entries {
    /// What ends this follower from any thread: after it, `next` gives what was already read and
    /// then `None`. Where a rotation may have cut short what was read, it gives `None` at once: a
    /// [`Journal::read_after`] after the last entry given (from where the follower started, with none)
    /// has it all. Idempotent.
    fn stop(&self) -> Stop;
}

/// See [`Follower::stop`].
pub(super) type Stop = Arc<dyn Fn() + Send + Sync>;

// Terminal entries ====================================================================================================

/// How a run ended, as its terminal entry says.
#[derive(Debug)]
pub(super) enum Ending {
    /// The run's process exited: how, or the failure to read how.
    Exit(Result<Exit>),
    /// The unit failed (`UNIT_RESULT`) and no exit entry of a process came before it. That is not
    /// proof that no process ran (one that outlives SIGKILL, or an exit entry journald dropped, ends
    /// the same way): the run's exit is not established.
    NoExit { result: String },
}

/// Reads how a run ended from an entry with the `MESSAGE_ID` it is listed under in [`TERMINAL`]; `None`
/// for one that has that id and does not say it.
type Decode = fn(&Entry) -> Option<Ending>;

/// The entries that can say how a run ended, by `MESSAGE_ID`.
const TERMINAL: [(&str, Decode); 3] = [
    (MAIN_PROCESS_EXITED, main_process_ending),
    (DEACTIVATED, |_| Some(Ending::Exit(Ok(Exit::Code(0))))),
    (FAILED_WITH_RESULT, |entry| {
        Some(Ending::NoExit {
            result: entry.get("UNIT_RESULT").unwrap_or("unknown").to_string(),
        })
    }),
];

/// One match per `MESSAGE_ID` that [`ending_of`] reads: together, every entry that can say how a run ended.
pub(super) fn terminal_matches() -> impl Iterator<Item = Match> {
    TERMINAL.iter().map(|(id, _)| Match::new("MESSAGE_ID", *id))
}

/// How the run an entry belongs to ended, when `entry` is the entry that says so: `None` for any
/// other entry. A run's terminal entry is the first of these for its invocation: "Main process
/// exited" and "Deactivated successfully" come before "Failed with result" for a run that had a
/// process (knowledge base: "A oneshot whose process fails in its child still logs Main process
/// exited"), so a "Failed with result" first is a run with no recorded exit ([`Ending::NoExit`]).
/// `Exit(Err)` is an entry that says a run ended and not how, since a status that is not a number, or
/// an `EXIT_CODE` that is none of `exited`, `killed` and `dumped`, is not read as a code or a signal.
///
/// "Main process exited" carries the exit status (`exited`) or the signal (`killed`, and `dumped` for
/// one that dumped a core); "Deactivated successfully" is exit status 0, which has no entry of its
/// own. "Control process exited" (`ExecStartPre=` and the others) has the same `MESSAGE_ID` and
/// fields, and is told apart by `COMMAND`, which is `ExecStart` for the main process; a manager that
/// does not write it is read as before. goetia's units have no control process.
pub(super) fn ending_of(entry: &Entry) -> Option<Ending> {
    let id = entry.get("MESSAGE_ID")?;
    let (_, decode) = TERMINAL.iter().find(|(terminal, _)| *terminal == id)?;
    decode(entry)
}

fn main_process_ending(entry: &Entry) -> Option<Ending> {
    matches!(entry.get("COMMAND"), None | Some("ExecStart")).then(|| Ending::Exit(main_process_exit(entry)))
}

fn main_process_exit(entry: &Entry) -> Result<Exit> {
    let status = entry
        .get("EXIT_STATUS")
        .and_then(|status| status.parse::<i32>().ok())
        .ok_or_else(|| lacks("an exit status"))?;
    match entry.get("EXIT_CODE") {
        Some("exited") => Ok(Exit::Code(status)),
        Some("killed" | "dumped") => Ok(Exit::Signal(status)),
        _ => Err(lacks("an exit code of `exited`, `killed` or `dumped`")),
    }
}

// last_run ============================================================================================================

/// What the journal says of a task's most recent run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LastRun {
    /// When it started: `None` when the journal holds no run.
    pub started: Option<SystemTime>,
    /// Its `INVOCATION_ID`, which the unit's own `InvocationID` is while the run is the unit's current one.
    pub invocation: Option<String>,
    /// Whether a terminal entry of it is in the journal, whatever it says: the run has ended.
    pub ended: bool,
    /// How it ended: `None` while it runs, when it ended with no entry to say so, and when its first
    /// terminal entry is "Failed with result" with no process exit before it: it has a start and no
    /// result.
    pub exit: Option<Exit>,
}

/// The most recent run of `unit`, from one walk newest first over every entry the manager wrote about
/// it, across the unit's whole life in the journal.
///
/// The newest "Starting" entry is the newest run; its terminal entry is the earliest of its own
/// `INVOCATION_ID` that the walk met on the way (the walk is newest first, so the last it met), so an
/// older run's terminal entry is never taken for it, nor a "Failed with result" for the exit before
/// it. The walk stops at that run's Starting entry: the older entries it left are never read, and
/// dropping them ends the `journalctl`.
pub(super) fn last_run(journal: &dyn Journal, unit: &str) -> Result<LastRun> {
    let mut entries = journal.newest_first(&[Match::new("UNIT", unit)])?;
    let mut ended: Vec<(Option<String>, Ending)> = Vec::new();
    while let Some(entry) = entries.next()? {
        if entry.get("MESSAGE_ID") == Some(STARTING) {
            let invocation = entry.get("INVOCATION_ID");
            let ending = ended
                .into_iter()
                .rev()
                .find(|(of, _)| invocation.is_some() && of.as_deref() == invocation)
                .map(|(_, ending)| ending);
            let ended = ending.is_some();
            let exit = match ending {
                Some(Ending::Exit(exit)) => Some(exit?),
                Some(Ending::NoExit { .. }) | None => None,
            };
            return Ok(LastRun {
                started: Some(entry.realtime()?),
                invocation: invocation.map(str::to_string),
                ended,
                exit,
            });
        }
        if let Some(ending) = ending_of(&entry) {
            ended.push((entry.get("INVOCATION_ID").map(str::to_string), ending));
        }
    }
    Ok(LastRun {
        started: None,
        invocation: None,
        ended: false,
        exit: None,
    })
}

#[cfg(test)]
#[path = "journal_tests.rs"]
mod journal_tests;
