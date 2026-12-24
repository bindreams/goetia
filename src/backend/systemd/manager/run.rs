//! A task's run, followed through the system journal: the run its start request produced, what it
//! wrote and how it ended.
//!
//! The facts it rests on were measured (see the knowledge base). In short:
//!
//! - The start request's job finds the run ([`Job`]): the job's "Starting" entry has the run's
//!   `INVOCATION_ID`. A job that ends with a result and no Starting entry never began a run, and its
//!   entries carry the *previous* run's invocation, which is never used ([`Error::RunNotStarted`]).
//!   A job canceled before it ran writes no entry at all: its end is that the manager no longer holds
//!   it (`systemctl list-jobs`), looked for while the entries are followed; `busctl` cannot hear the
//!   manager's `JobRemoved`, which is sent only to a client that subscribed. A job that ends with
//!   nothing in the journal is indeterminate, since a canceled job and a journal that keeps no manager
//!   messages look the same ([`Error::RequestInDoubt`]).
//! - The exit is the first terminal entry ([`ending_of`]) of that invocation. No other run has its id,
//!   and what else carries it (a later start that was refused) comes after the run's own end. One that
//!   is "Failed with result" with no exit before it is a run whose exit is not established
//!   ([`Error::RunUnrecorded`]).
//! - The exit's query names the `MESSAGE_ID`s of the Starting entry and the terminal ones, and must match
//!   nothing more. A follower can pass over entries in a file journald replaces ([`Journal::follow`]), but
//!   only by going on to a newer entry that its query matches: one that is not terminal would leave the
//!   wait with no end to find. "Failed with result" is the one terminal entry that follows an exit, so when
//!   it comes first the journal is read once more, from its start. The Starting entry is there to be the
//!   follower's first output, which is when its start is checked against a rotation.
//! - Output is the run's stream. A task's `sh` wrapper prints `goetia-run <INVOCATION_ID>` first
//!   (`RUN_MARKER`), and that line and every line of the program share one `_STREAM_ID`, which no
//!   other run's lines carry, and which every stdout line has (`_SYSTEMD_INVOCATION_ID` is missing
//!   from a fast run's lines, so it selects nothing). The unit's stdout lines after where the journal
//!   ended before the request are followed for the marker (PID 1 can journal it before the Starting
//!   entry), and the lines of its stream are the output; the marker is not shown. Nothing bounds the
//!   read at the next run's Starting entry: a run's lines can land after it.
//! - The terminal entry can precede most of a chatty run's output, so once the run has ended the
//!   output's follower is stopped, the journal is synced, and the rest of the unit's lines is read
//!   after the last line of the stream shown. Follower and rest share [`stdout_query`] and must stay
//!   identical: journald can store a line twice across a rotation, indexed under some fields only
//!   (knowledge base: "journald can store a stdout line twice across a journal file rotation"), so a
//!   `_STREAM_ID=` rest would show a copy or not by where the follower stopped. Neither loses a line to
//!   a rotation: the follower is checked throughout ([`RotationCheck`]), so the last line shown has none
//!   missing before it, and the rest is what comes after it. On systemd 255.0 either can skip one,
//!   rotation or not ([`Journal::follow`]).
//! - journald's rate limit can drop the marker, and systemd 255.0 can skip it. Then, and only after
//!   the terminal entry, the sync and one more read of the unit's lines, the run shows a note, and its
//!   exit is still the run's.
//! - A task with a `logs` file writes the marker there too, as the first line of each run. The file
//!   is shown from the length it had before the request, from our marker to the next run's
//!   ([`OutputSource::LogFile`]'s `marker`), so a run a timer starts right after ours is not shown. A
//!   request that joined a run begun before that length was measured has its marker earlier: once the
//!   run has ended the file is searched again from byte 0 for it.

use std::cell::Cell;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};

use super::journal::{
    Cursor, Ending, Entry, Follower, Job, Journal, Match, RotationCheck, STARTING, Scope, Stop, ending_of, lacks,
    terminal_matches,
};
use super::systemctl::{Held, Systemctl};
use super::task::Fragment;
use super::{Systemd, UnitKind, unit_name};
use crate::backend::bounded::Reservation;
use crate::backend::standby::Standby;
use crate::backend::{InstalledService as _, Marker, OutputSource, RUN_MARKER, RunHandle};
use crate::error::{Error, Pieces, Result};
use crate::manager::{Budget, Exit, output};
use crate::message::{Label, Message, notice_styling, write_notice};
use crate::spec::Id;

// begin_run ===========================================================================================================

impl Systemd {
    /// Requests a run of the task `snapshot` is and finds it in the journal.
    ///
    /// In this order: what the run will need once the request is sent is made ([`Spares`]); the
    /// length of the task's `logs` file is measured, if it has one, and the cursor where the journal
    /// ends; the request is sent; and the run is found by the job number the request announced. A
    /// failure before the request is sent is its own error and sends nothing. After it, every failure
    /// is [`Error::RequestInDoubt`] with `reached`, except the determinate [`Error::RunNotStarted`]
    /// where the journal records the start job failing before a run began. A start job that ends with
    /// no entry at all (canceled before it ran, or a journal that keeps no manager messages) is
    /// indeterminate.
    ///
    /// On systemd, `goetia daemon run` finds its run, the run's output and its exit in the system
    /// journal. On a host whose journal does not keep the service manager's messages (journald off,
    /// `Storage=none`, or `MaxLevelStore=` below `info`), `goetia daemon run` cannot follow the run: it
    /// ends with an error saying the outcome is unknown; the run itself may still happen. There,
    /// `status` shows state and next run but not the last run or its result; use `start`.
    pub(super) fn begin_run(&self, snapshot: Fragment, reservation: &mut Held) -> Result<Run> {
        let id = snapshot.id().clone();
        let unit = unit_name(id.as_str(), UnitKind::Service);
        let blob = snapshot.blob().map_err(Error::kept)?;
        let logs = blob.spec.common().logs.clone();
        let mut spares = Spares::make(&id, logs.is_none())?;
        let logs = match logs {
            Some(path) => {
                let offset = output::length_of(&path)?;
                Some((path, offset))
            }
            None => None,
        };
        // Where the journal ends before the request: what the run writes is after it. Its marker is
        // too, though PID 1 can journal it before the Starting entry. A run whose output is in a file
        // has no use for it.
        let output_from = match logs {
            Some(_) => None,
            None => self.journal.tail()?,
        };
        let job = self.systemctl.start_job(id.as_str(), reservation)?;

        let ending = JobEnding {
            draws: &mut spares.start,
            watcher: spares.job,
            systemctl: Arc::clone(&self.systemctl),
        };
        let invocation =
            find_start(self.journal.as_ref(), &id, &unit, job, ending).map_err(|e| after_the_request(&unit, e))?;
        Ok(Run {
            id,
            unit,
            invocation,
            output_from,
            logs,
            draws: spares.exit,
            output: Cell::new(spares.output),
            journal: Arc::clone(&self.journal),
        })
    }
}

// Spares ==============================================================================================================

/// Made by `begin_run` itself, not drawn from `Held`: `Step::Start` reserves nothing for a journal.
/// What a run needs once its request is sent is made before it, since a request whose follow-up could
/// not be made must not be sent: the temp files each `journalctl` writes its diagnostics to, and the
/// threads that end a follower. A `journalctl` child cannot be made ahead and is spawned afterwards, and
/// the journal's files are listed then to check its start (a failure of either is
/// [`Error::RequestInDoubt`]).
struct Spares {
    /// For the follower that finds the run's Starting entry and the read after it.
    start: Reservation,
    /// The thread that ends that follower when the start job is gone.
    job: Standby<JobWatch>,
    /// For the follower that waits for the run's terminal entry and the read after it.
    exit: Reservation,
    /// For a run whose output is in the journal, which is one with no `logs` file.
    output: Option<OutputSpares>,
}

/// What [`JournalOutput::stream`] needs: a temp file for its follower and one for the read after it,
/// and the thread that ends the follower.
struct OutputSpares {
    draws: Reservation,
    watcher: Standby<Watch>,
}

impl Spares {
    /// All or none; a failure is [`Error::Reservation`], which sent nothing.
    fn make(id: &Id, journal_output: bool) -> Result<Spares> {
        let failed = |source| Error::Reservation {
            id: Some(id.to_string()),
            source,
        };
        Ok(Spares {
            start: Reservation::make(0, 2).map_err(failed)?,
            job: Standby::new("goetia run start job", watch_job).map_err(failed)?,
            exit: Reservation::make(0, 2).map_err(failed)?,
            output: if journal_output {
                Some(OutputSpares {
                    draws: Reservation::make(0, 2).map_err(failed)?,
                    watcher: Standby::new("goetia run output", watch).map_err(failed)?,
                })
            } else {
                None
            },
        })
    }
}

/// How often the start job is looked for while the Starting entry has not come. Only the pace of a
/// re-check of the real condition (whether the manager still holds the job): nothing is concluded
/// from a period elapsing.
const JOB_RECHECK: Duration = Duration::from_millis(100);

/// What the thread that watches the start job is handed.
struct JobWatch {
    job: Job,
    systemctl: Arc<Systemctl>,
    /// Closed when the Starting entry or the end of the job has been found.
    found: Receiver<()>,
    stop: Stop,
    /// Sent once, before `stop` is called: the job is gone (`Ok`), or it could not be looked for.
    ended: Sender<Result<()>>,
    /// Closed when the thread holds no more of the follower.
    done: Sender<()>,
}

/// Ends the follower of the job's entries when the manager no longer holds the job, which a job
/// canceled before it ran leaves no journal entry to say, or does nothing when the entries come first.
fn watch_job(share: JobWatch) {
    let JobWatch {
        job,
        systemctl,
        found,
        stop,
        ended,
        done,
    } = share;
    // Only a timeout is a turn to look: anything else is the caller having found what it wanted.
    while let Err(RecvTimeoutError::Timeout) = found.recv_timeout(JOB_RECHECK) {
        match systemctl.job_exists(job) {
            Ok(true) => {}
            gone_or_failed => {
                // A buffered send of the answer, before the follower is told to end.
                _ = ended.send(gone_or_failed.map(drop));
                stop();
                break;
            }
        }
    }
    drop(stop);
    drop(done);
}

/// What the output's watcher thread is handed.
struct Watch {
    /// Closed when the run has ended.
    ended: Receiver<()>,
    /// Closed when the live read is over.
    finished: Receiver<()>,
    stop: Stop,
    /// Closed when the thread holds no more of the follower.
    done: Sender<()>,
}

/// Ends the follower when the run ends, which is the only thing that wakes a read blocked on it, or
/// does nothing when the live read is over first.
fn watch(share: Watch) {
    let Watch {
        ended,
        finished,
        stop,
        done,
    } = share;
    crossbeam_channel::select! {
        recv(ended) -> _ => stop(),
        recv(finished) -> _ => {}
    }
    drop(stop);
    drop(done);
}

/// What [`find_start`] needs to learn that the job ended with no entry of its own.
struct JobEnding<'a> {
    /// For the follower of the job's entries and the read after it.
    draws: &'a mut Reservation,
    watcher: Standby<JobWatch>,
    systemctl: Arc<Systemctl>,
}

/// Why a start job that ended with nothing in the journal is no run that did not happen.
const NO_RECORD: &str = "the start request's job ended with no record of a run in the journal: it was canceled \
     before it ran, or this journal keeps no service-manager messages";

/// What an entry of the start job says: the invocation of the run it began (its Starting entry), or
/// [`Error::RunNotStarted`] for the end of a job that never began one; `None` for any other.
fn started_by(entry: &Entry, id: &Id) -> Result<Option<String>> {
    if entry.get("MESSAGE_ID") == Some(STARTING) {
        let invocation = entry.get("INVOCATION_ID").ok_or_else(|| lacks("an invocation id"))?;
        return Ok(Some(invocation.to_string()));
    }
    if let Some(result) = entry.get("JOB_RESULT") {
        let message = entry
            .bytes("MESSAGE")
            .map(|message| format!(": {}", String::from_utf8_lossy(message)))
            .unwrap_or_default();
        return Err(Error::RunNotStarted {
            id: id.to_string(),
            reason: format!("systemd ended the start job as `{result}`{message}"),
        });
    }
    Ok(None)
}

/// The invocation of the run job `job` of `unit` began, from the first entry of the job that says
/// anything about it: its Starting entry, or the end of a job that never began a run.
///
/// A job canceled before it ran (by a `stop`, say) writes neither: its end is that the manager no
/// longer holds it. The watcher thread looks for that while the entries are followed, and ends the
/// follower when it is gone; the journal is then synced and read once more, since entries written
/// before the job ended may not be stored yet, and a job with none after that was canceled.
fn find_start(journal: &dyn Journal, id: &Id, unit: &str, job: Job, ending: JobEnding<'_>) -> Result<String> {
    let JobEnding {
        draws,
        watcher,
        systemctl,
    } = ending;
    let mut follower = job.follow(journal, unit, Budget::Unbounded.start(), draws)?;
    let (found, searching) = crossbeam_channel::bounded::<()>(0);
    let (ended, job_ended) = crossbeam_channel::bounded::<Result<()>>(1);
    let (done, watcher_done) = crossbeam_channel::bounded::<()>(0);
    // Nothing but the watcher can end the follower of a job that wrote nothing, so with no watcher
    // there is no read.
    if watcher
        .hand(JobWatch {
            job,
            systemctl,
            found: searching,
            stop: follower.stop(),
            ended,
            done,
        })
        .is_err()
    {
        return Err(Error::os(
            "follow the start job",
            std::io::Error::other("the thread that looks for the job's end is gone"),
        ));
    }

    let first = first_of_the_job(follower.as_mut(), id);
    drop(found);
    // Nothing is sent: the watcher closes this when it holds no more of the follower, so that the
    // child is gone when the follower is dropped.
    while watcher_done.recv().is_ok() {}
    drop(follower);
    if let Some(started) = first? {
        return Ok(started);
    }
    match job_ended.try_recv() {
        Ok(Ok(())) => {
            journal.sync()?;
            let mut entries = job.read(journal, unit, Budget::Unbounded.start(), draws)?;
            while let Some(entry) = entries.next()? {
                if let Some(started) = started_by(&entry, id)? {
                    return Ok(started);
                }
            }
            // Not `RunNotStarted`: a job canceled before it ran and a journal that keeps no manager
            // messages look the same, and only the first is a run that did not happen.
            Err(Error::RequestInDoubt {
                request: format!("systemctl start {unit}"),
                reached: true,
                note: Some(NO_RECORD.to_string()),
                source: Box::new(lacks("an entry of the run: the start job ended with none")),
            })
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err(lacks("the Starting entry of the run: the journal ended")),
    }
}

/// The first entry of `follower` that [`started_by`] reads, or `None` when the follower ends first.
fn first_of_the_job(follower: &mut dyn Follower, id: &Id) -> Result<Option<String>> {
    while let Some(entry) = follower.next()? {
        if let Some(started) = started_by(&entry, id)? {
            return Ok(Some(started));
        }
    }
    Ok(None)
}

/// `e`, a failure to follow the run after the request was sent: the request reached the manager, and
/// the run may have happened.
fn after_the_request(unit: &str, e: Error) -> Error {
    match e {
        e @ (Error::RunNotStarted { .. } | Error::RequestInDoubt { .. }) => e,
        e => Error::RequestInDoubt {
            request: format!("systemctl start {unit}"),
            reached: true,
            note: Some("its run could not be followed in the journal".to_string()),
            source: Box::new(e),
        },
    }
}

// Run =================================================================================================================

/// A run of a task that [`Systemd::begin_run`] found.
pub(crate) struct Run {
    id: Id,
    unit: String,
    /// The run's `INVOCATION_ID`, from its Starting entry.
    invocation: String,
    /// Where the journal ended before the request: the run's output is after it. `None` for a journal
    /// that had no entry.
    output_from: Option<Cursor>,
    /// The task's `logs` file and its length before the request, where it has one.
    logs: Option<(PathBuf, u64)>,
    /// What the wait draws.
    draws: Reservation,
    /// What the output draws, handed to it by [`RunHandle::output`], which is read once.
    output: Cell<Option<OutputSpares>>,
    journal: Arc<dyn Journal>,
}

/// The digits of an `INVOCATION_ID`: a 128-bit id as 32 lowercase hex digits (`sd_id128_to_string`).
const INVOCATION_ID_DIGITS: usize = 32;

/// The marker line the run of `invocation` writes first, which its `sh` wrapper prints.
fn run_marker(invocation: &str) -> Marker {
    Marker {
        prefix: RUN_MARKER,
        line: format!("{RUN_MARKER} {invocation}"),
        id_len: INVOCATION_ID_DIGITS,
        earlier_start_possible: true,
    }
}

impl RunHandle for Run {
    fn output(&self) -> OutputSource {
        match &self.logs {
            Some((path, offset)) => OutputSource::LogFile {
                path: path.clone(),
                offset: *offset,
                marker: Some(run_marker(&self.invocation)),
            },
            None => {
                let OutputSpares { draws, watcher } = self
                    .output
                    .take()
                    .expect("a run whose output is in the journal is asked for it once");
                OutputSource::Journal(JournalOutput {
                    unit: self.unit.clone(),
                    invocation: self.invocation.clone(),
                    cursor: self.output_from.clone(),
                    journal: Arc::clone(&self.journal),
                    draws,
                    watcher,
                })
            }
        }
    }

    /// Follows the manager's entries of the run to its terminal entry, and decodes the exit from it. A
    /// "Failed with result" that comes first has the journal read once more for an exit before it.
    ///
    /// [`Error::RunUnrecorded`] for a terminal entry that does not say how the run ended, for a "Failed
    /// with result" with no exit before it in the journal, and where that read failed. Any other failure
    /// (the follower could not be made, failed or ended) loses track of the run, which may still be going:
    /// it is [`Error::RequestInDoubt`].
    fn wait(mut self) -> Result<Exit> {
        self.exit()
    }
}

impl Run {
    fn exit(&mut self) -> Result<Exit> {
        let query = exit_query(&self.unit, &self.invocation);
        let result = match self.followed_ending(&query)? {
            Ending::Exit(exit) => return self.established(exit),
            Ending::NoExit { result } => result,
        };
        // No sync: the manager sent an exit before the "Failed with result" just read, so it is stored.
        let entries = self
            .journal
            .read_after(Scope::Manager, &query, None, Budget::Unbounded.start(), &mut self.draws);
        let unread = |e| {
            let unread = "the journal could not be read again for the run's exit";
            self.unrecorded(format!("systemd failed the unit as `{result}`, and {unread}"), Some(e))
        };
        let mut entries = entries.map_err(unread)?;
        while let Some(entry) = entries.next().map_err(unread)? {
            match ending_of(&entry) {
                Some(Ending::Exit(exit)) => return self.established(exit),
                Some(Ending::NoExit { .. }) => break,
                None => {}
            }
        }
        Err(self.unrecorded(
            format!("systemd failed the unit as `{result}` and recorded no exit for the run"),
            None,
        ))
    }

    /// The first terminal entry a follower of `query` gives. The follower is dropped when it returns.
    fn followed_ending(&mut self, query: &[Match]) -> Result<Ending> {
        let lost = |e| after_the_request(&self.unit, e);
        let mut follower = self
            .journal
            .follow(
                Scope::Manager,
                query,
                None,
                RotationCheck::AtStart,
                Budget::Unbounded.start(),
                &mut self.draws,
            )
            .map_err(lost)?;
        loop {
            let Some(entry) = follower.next().map_err(lost)? else {
                return Err(lost(lacks("the run's terminal entry: the journal ended")));
            };
            if let Some(ending) = ending_of(&entry) {
                return Ok(ending);
            }
        }
    }

    /// What an exit entry gave: the exit, or [`Error::RunUnrecorded`] where it does not say how the run ended.
    fn established(&self, exit: Result<Exit>) -> Result<Exit> {
        exit.map_err(|e| {
            self.unrecorded(
                "its exit entry in the journal does not say how it ended".to_string(),
                Some(e),
            )
        })
    }

    fn unrecorded(&self, reason: String, source: Option<Error>) -> Error {
        Error::RunUnrecorded {
            id: self.id.to_string(),
            reason,
            source: source.map(Box::new),
        }
    }
}

/// The entries of the run of `invocation` that the wait for its exit reads: its Starting entry and its
/// terminal ones, and no other (see the module doc).
fn exit_query(unit: &str, invocation: &str) -> Vec<Match> {
    [
        Match::new("UNIT", unit),
        Match::new("INVOCATION_ID", invocation),
        Match::new("MESSAGE_ID", STARTING),
    ]
    .into_iter()
    .chain(terminal_matches())
    .collect()
}

// Output ==============================================================================================================

/// What `stream` says when the run's marker never reached the journal: the run's lines cannot be
/// told from another run's, so none is shown. The hints are for the two ways to lose it: `journalctl` of systemd 255.0
/// can skip the line, and journald drops a unit's lines above its rate limit (`RateLimitBurst` per
/// `RateLimitIntervalSec`).
fn no_marker_notice() -> Message {
    Message::said(
        Label::Info,
        "the output of this run is not shown: its marker line is not in the journal",
    )
    .hint("On systemd 255.0, update to 255.1 or newer.")
    .hint(
        "journald drops lines above its rate limit: to lift it for the whole host, set `RateLimitBurst=0` under \
         `[Journal]` in a journald.conf.d drop-in and restart systemd-journald",
    )
}

/// What `stream` says when the live read failed with `e`. `left_open` is whether the line shown last has no end yet.
fn live_read_failed_notice(e: &Error, left_open: bool) -> Message {
    Message::of(
        Label::Info,
        &Pieces::new()
            .text("the output can no longer be shown as it is written (")
            .cause(e)
            .text("). The rest is shown when the run ends, as far as the journal has it"),
    )
    .after_a_line(left_open)
}

/// Where a run's output is in the journal: the lines of the stream its marker line is in, which is
/// found among the unit's stdout lines after where the journal ended before the run was requested.
pub(crate) struct JournalOutput {
    unit: String,
    /// The run's `INVOCATION_ID`, which its marker line names.
    invocation: String,
    /// Where the journal ended before the run was requested: [`Run::output_from`].
    cursor: Option<Cursor>,
    journal: Arc<dyn Journal>,
    draws: Reservation,
    watcher: Standby<Watch>,
}

impl JournalOutput {
    /// Copies the run's output to `out`, and nothing else, until the run has ended, which is when `ended` is closed:
    /// each line of the stream as it is written, then, once the follower is stopped and the journal
    /// synced, the stream's lines it had not yet delivered, as they are read. The marker line is not shown.
    ///
    /// A live read that fails is no failure of the stream: a note on `err` says so at once, and what the journal
    /// still holds of the rest is shown when the run has ended. An answer the follower cannot read counts as
    /// a failed live read, and the read at the end decides; only a marker line with no stream ends the output
    /// at once.
    ///
    /// A marker that neither read finds is no failure either (journald's rate limit dropped it, or systemd
    /// 255.0 skipped it): a note says so ([`no_marker_notice`]). Any other failure ends the stream and is
    /// returned: of the read at the end, or of a write to `out`.
    pub(crate) fn stream(
        self,
        out: &mut dyn Write,
        err: &mut dyn Write,
        ended: &Receiver<()>,
        exit_recorded: &AtomicBool,
    ) -> Result<()> {
        let JournalOutput {
            unit,
            invocation,
            cursor,
            journal,
            mut draws,
            watcher,
        } = self;
        let query = stdout_query(&unit);
        let mut selection = Selection::new(&invocation);
        let follower = journal.follow(
            Scope::Output,
            &query,
            cursor.as_ref(),
            RotationCheck::Throughout,
            Budget::Unbounded.start(),
            &mut draws,
        );
        if let LiveOutcome::ReadFailed(e) = live(&mut selection, follower, watcher, out, ended)? {
            note(err, &live_read_failed_notice(&e, selection.mid_line));
        }
        // Closed, never sent on. Already closed where the live read ended with the run.
        while ended.recv().is_ok() {}
        rest(
            journal.as_ref(),
            &query,
            cursor.as_ref(),
            selection,
            &mut draws,
            out,
            err,
            // Stored before `ended` is closed.
            exit_recorded.load(Ordering::SeqCst),
        )
    }
}

/// `_SYSTEMD_UNIT=<unit> _TRANSPORT=stdout`: the unit's own lines, of every run it has. A run's output
/// is followed and read after by this query alone (see the module doc).
fn stdout_query(unit: &str) -> Vec<Match> {
    vec![Match::new("_SYSTEMD_UNIT", unit), Match::new("_TRANSPORT", "stdout")]
}

/// Which of a unit's stdout lines are one run's: the lines of the stream its marker line is in. A run
/// has one stream, which its marker is the first line of, and no other run's lines are in it.
struct Selection {
    /// The marker line's `MESSAGE`.
    marker: Vec<u8>,
    /// Once the marker is found: its stream, and the cursor of the last entry of that stream seen.
    found: Option<(String, Cursor)>,
    /// What was shown last did not end with a newline.
    mid_line: bool,
}

impl Selection {
    fn new(invocation: &str) -> Selection {
        Selection {
            marker: run_marker(invocation).line.into_bytes(),
            found: None,
            mid_line: false,
        }
    }

    /// Takes the next of the unit's lines, in journal order: writes to `out` what of it is the run's
    /// output. Before the marker nothing is the run's; the marker is the first line with its text and is not
    /// output; after it every line of its stream is, the same text again included. `Err` is a failure of
    /// `out`, or an entry that does not say what goetia needs of it.
    fn show(&mut self, entry: &Entry, out: &mut dyn Write) -> Result<()> {
        match &mut self.found {
            None if entry.bytes("MESSAGE") == Some(self.marker.as_slice()) => {
                let stream = entry
                    .get("_STREAM_ID")
                    .ok_or_else(|| lacks("the stream of the run's marker line"))?;
                self.found = Some((stream.to_string(), entry.cursor()?));
            }
            Some((stream, last)) if entry.get("_STREAM_ID") == Some(stream.as_str()) => {
                *last = entry.cursor()?;
                let line = line_of(entry);
                if !line.is_empty() {
                    output::show(out, &line)?;
                    self.mid_line = !line.ends_with(b"\n");
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// How the live read of a run's output went.
enum LiveOutcome {
    /// The run ended, and the follower was stopped.
    Ended,
    /// The journal could not be followed, from the start or any further.
    ReadFailed(Error),
}

/// Writes each line of the run that `follower`, as [`Journal::follow`] answered, delivers, until `ended`
/// is closed or the follower fails. An answer the follower cannot read is such a failure: a failed live read,
/// after which the read at the end decides. `Err` is a failure of `out`, or a marker line with no stream. The
/// follower's `journalctl` is gone when this returns.
fn live(
    selection: &mut Selection,
    follower: Result<Box<dyn Follower>>,
    watcher: Standby<Watch>,
    out: &mut dyn Write,
    ended: &Receiver<()>,
) -> Result<LiveOutcome> {
    let mut follower = match follower {
        Ok(follower) => follower,
        Err(e) => return Ok(LiveOutcome::ReadFailed(e)),
    };
    // Closed when the live read is over, which releases the thread that waits for the run's end.
    let (finished, watching) = crossbeam_channel::bounded::<()>(0);
    let (done, watcher_done) = crossbeam_channel::bounded::<()>(0);
    // Nothing but the watcher wakes a read blocked on the follower, so with no watcher there is
    // no read.
    if watcher
        .hand(Watch {
            ended: ended.clone(),
            finished: watching,
            stop: follower.stop(),
            done,
        })
        .is_err()
    {
        return Ok(LiveOutcome::ReadFailed(Error::os(
            "follow the run's output",
            std::io::Error::other("the thread that ends the read when the run ends is gone"),
        )));
    }

    let shown = show_followed(selection, follower.as_mut(), out);
    drop(finished);
    // Nothing is sent: the watcher closes this when it holds no more of the follower, so that the
    // child is gone when the follower is dropped on return.
    while watcher_done.recv().is_ok() {}
    shown
}

fn show_followed(selection: &mut Selection, follower: &mut dyn Follower, out: &mut dyn Write) -> Result<LiveOutcome> {
    loop {
        let entry = match follower.next() {
            Ok(Some(entry)) => entry,
            Ok(None) => return Ok(LiveOutcome::Ended),
            Err(e) => return Ok(LiveOutcome::ReadFailed(e)),
        };
        selection.show(&entry, out)?;
    }
}

/// Says `message` on `err`. What came before it is flushed. A failed write is ignored: the run does not depend on it.
fn note(err: &mut dyn Write, message: &Message) {
    let _ = write_notice(err, notice_styling(), message);
}

/// Writes what the run wrote that the follower had not delivered, after the journal is synced: `query`'s
/// lines after the stream's last line shown or, when the follower never met the marker, after `from`,
/// searched for the marker once more. Where neither read met the marker, the note ([`no_marker_notice`]).
fn rest(
    journal: &dyn Journal,
    query: &[Match],
    from: Option<&Cursor>,
    mut selection: Selection,
    draws: &mut Reservation,
    out: &mut dyn Write,
    err: &mut dyn Write,
    exit_recorded: bool,
) -> Result<()> {
    journal.sync()?;
    let after = selection.found.as_ref().map_or(from, |(_, last)| Some(last));
    let mut entries = journal.read_after(Scope::Output, query, after, Budget::Unbounded.start(), draws)?;
    while let Some(entry) = entries.next()? {
        selection.show(&entry, out)?;
    }
    // A wait that found no exit is reported as its own error, not with a note beside it.
    if selection.found.is_none() && exit_recorded {
        note(err, &no_marker_notice());
    }
    Ok(())
}

/// `entry`'s line, as the bytes the journal holds, if it has one, ended as the program ended it: an
/// entry has no newline of its own, and journald says in `_LINE_BREAK` where a line ended otherwise
/// (knowledge base: "journald marks a stdout entry that did not end at a newline"). A last line with
/// no newline (`eof`), a piece of a line cut at `LineMax` (`line-max`) and a line left unterminated
/// when another process wrote next (`pid-change`) end with no byte; a line ended by a NUL byte
/// (`nul`) ends with it; any other entry, with no field or one not known, ends with a newline. An
/// entry with no `MESSAGE` is empty.
fn line_of(entry: &Entry) -> Vec<u8> {
    let Some(message) = entry.bytes("MESSAGE") else {
        return Vec::new();
    };
    let mut line = message.to_vec();
    match entry.get("_LINE_BREAK") {
        Some("eof" | "line-max" | "pid-change") => {}
        Some("nul") => line.push(0),
        _ => line.push(b'\n'),
    }
    line
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod run_tests;
