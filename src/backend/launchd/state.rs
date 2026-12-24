//! Pure classification of launchd's live-state vocabulary: the part of `status` that needs no root,
//! no real launchd, and no macOS. Not `#[cfg]`-gated, so it compiles and its tests run everywhere,
//! unlike `manager`.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::path::PathBuf;

use crate::backend::launchd::refuse::{run_ended_unfollowed, run_unfollowed, run_vanished, stranded_hold};
use crate::error::{Error, LaunchEnd};
use crate::manager::{Exit, State};
use crate::spec::{Id, Restart};

/// Classifies one `launchctl print` body into the `(State, pid)` pair `status`/`list` report.
///
/// Between `bootstrap` and the job's binary running, the `state = ` line reads `xpcproxy` or
/// `trampoline` with the job's `pid` attached. That is a job that is starting, not one that is not
/// running, so with a pid it is `Running`: launchd's side of the start is done, and the exec that
/// follows is the user process's.
pub(crate) fn classify(print_body: &str) -> (State, Option<u32>) {
    let pid = has_process(print_body);
    let state = match find_field(print_body, "state").map(str::trim) {
        Some("running") => State::Running,
        Some("xpcproxy") | Some("trampoline") if pid.is_some() => State::Running,
        Some("not running") | Some("exited") => State::Stopped,
        // Everything else is `Unknown` rather than a guess: `spawn scheduled` (decided to start,
        // not yet forked, no pid), `xpcproxy`/`trampoline` without a pid (never observed, so not
        // taken for a start), any `state` a future macOS introduces, and no `state` line at all.
        //
        // One of three places a `State::Starting` would be produced if goetia grows one (routed
        // post-0.1.0): also `map_state` in `src/backend/scm/manager.rs` and `status_from_unit` in
        // `src/backend/systemd/manager/systemctl.rs`.
        _ => State::Unknown,
    };
    (state, pid)
}

/// [`classify`] for a task's job, which a run starts and ends rather than keeps running: `exited` and
/// `not running` are [`State::Idle`], and `spawn scheduled` is [`State::Running`] with no pid, a start
/// launchd has accepted and not yet forked (`kickstart` returns before the fork), so a `run` straight
/// after a `start` is refused as running and a `stop` does not take it for an idle task.
pub(crate) fn classify_task(print_body: &str) -> (State, Option<u32>) {
    match classify(print_body) {
        (State::Stopped, pid) => (State::Idle, pid),
        (State::Unknown, pid) if spawn_scheduled(print_body) => (State::Running, pid),
        other => other,
    }
}

/// Whether one `launchctl print` body shows a start launchd has accepted and not yet forked
/// (`state = spawn scheduled`, no pid).
pub(crate) fn spawn_scheduled(print_body: &str) -> bool {
    find_field(print_body, "state").map(str::trim) == Some("spawn scheduled")
}

/// How a process ended, from the `wait(2)` status a kqueue `NOTE_EXITSTATUS` event carries: the exit
/// code (its second byte) for a process that exited, else the signal (its low seven bits; bit 7 says a
/// core was dumped) that killed it.
pub(crate) fn exit_of(raw_status: i32) -> Exit {
    match raw_status & 0x7f {
        0 => Exit::Code((raw_status >> 8) & 0xff),
        signal => Exit::Signal(signal),
    }
}

/// The job's pid in one `launchctl print` body, if it holds a process: from `xpcproxy` or
/// `trampoline` on, whatever the `state`. `None` for a job with no `pid` line, `spawn scheduled`
/// included.
pub(crate) fn has_process(print_body: &str) -> Option<u32> {
    find_field(print_body, "pid").and_then(|s| s.trim().parse().ok())
}

/// How the job's last run ended, from one `launchctl print` body: `last exit code = N` is
/// [`Exit::Code`], where a code with a name has it after a colon (`78: EX_CONFIG`), and
/// `last terminating signal = Terminated: 15` (the signal's name, a colon, its number) is
/// [`Exit::Signal`]. `None` before the first exit (`last exit code = (never exited)`), and
/// for a body with neither line. `print` has one of the two lines at a time, and while a run is in
/// flight (a `pid` line) it holds the run before's.
pub(crate) fn last_result(print_body: &str) -> Option<Exit> {
    if let Some(code) = find_field(print_body, "last exit code") {
        return code.split(':').next()?.trim().parse().ok().map(Exit::Code);
    }
    let signal = find_field(print_body, "last terminating signal")?;
    signal.rsplit(':').next()?.trim().parse().ok().map(Exit::Signal)
}

/// What launchd waits for before it starts a job again: it puts a job it cannot start in its penalty box, and
/// takes it out once the thing it names is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PenaltyBox {
    /// A file at this path that it can execute.
    Program(PathBuf),
    /// An account of this name.
    Account(String),
    /// Nothing `print` says in words goetia knows.
    Unexplained,
}

impl PenaltyBox {
    /// Why the job does not start, where it is known.
    pub(crate) fn launch_end(self) -> Option<LaunchEnd> {
        match self {
            PenaltyBox::Program(path) => Some(LaunchEnd::AwaitsProgram { path }),
            PenaltyBox::Account(name) => Some(LaunchEnd::AwaitsAccount { name }),
            PenaltyBox::Unexplained => None,
        }
    }
}

/// What `launchctl print` shows of a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrintedJob {
    /// launchd does not have it.
    Absent,
    /// Its `bootout` has returned, and launchd is still taking it down ([`tearing_down`]).
    TearingDown,
    /// It has this process.
    Process(u32),
    /// It has no process, and launchd starts none until something changes.
    HeldBack(PenaltyBox),
    /// It has no process. `stopped` is whether `print` says so outright ([`State::Stopped`]), so that no start of
    /// it is under way.
    NoProcess { stopped: bool },
}

/// Reads one `launchctl print` body, or `None` for a job launchd says it does not have.
///
/// A job can show a process and the penalty box at once. The process is what it has: the box is of a launch before.
pub(crate) fn printed_job(print_body: Option<&str>) -> PrintedJob {
    let Some(body) = print_body else {
        return PrintedJob::Absent;
    };
    if tearing_down(body) {
        return PrintedJob::TearingDown;
    }
    match classify(body) {
        (_, Some(pid)) => PrintedJob::Process(pid),
        _ if in_penalty_box(body) => PrintedJob::HeldBack(penalty_box(body)),
        (state, None) => PrintedJob::NoProcess {
            stopped: state == State::Stopped,
        },
    }
}

fn in_penalty_box(print_body: &str) -> bool {
    find_field(print_body, "properties").is_some_and(|all| all.split(" | ").any(|one| one.trim() == "penalty box"))
}

/// What the box is for, from the event launchd waits for: `"Executable" => "<path>"` or `"UserName" => "<name>"`.
fn penalty_box(print_body: &str) -> PenaltyBox {
    lines_of(print_body)
        .filter(|(block, _)| *block == Some("event triggers"))
        .find_map(|(_, line)| {
            let (key, value) = line.trim_start().split_once(" => ")?;
            let value = value.strip_prefix('"')?.strip_suffix('"')?;
            match key {
                "\"Executable\"" => Some(PenaltyBox::Program(PathBuf::from(value))),
                "\"UserName\"" => Some(PenaltyBox::Account(value.to_string())),
                _ => None,
            }
        })
        .unwrap_or(PenaltyBox::Unexplained)
}

/// What a launch was last seen to be, before it was gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LastSeen {
    /// Not at all: it was gone before a read showed it to be the job's launch.
    Never,
    /// `xpcproxy`, which exited without an exec, with its `wait(2)` status where the watch kept one: the
    /// job's program did not run.
    BeforeExec { status: Option<i32> },
    /// Past its exec: the job's program ran.
    AfterExec,
}

/// What the reads of a pid launchd gave for a job showed: that it is not the job's launch, that it is gone, or
/// how it stands after its exec.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Then {
    /// `launchctl procinfo` did not name the pid as the job's launch: it is another process's. Nothing
    /// else was read of it.
    Stranger,
    /// No process at a read, or one the watch showed had exited after it, or one that exited before
    /// its first exec: with its `wait(2)` status where the watch kept one.
    Gone { status: Option<i32>, last_seen: LastSeen },
    /// Alive after its exec, `stopped` or not.
    Process { stopped: bool },
}

/// What `run` makes of the launch `kickstart -p` named.
#[derive(Debug)]
pub(crate) enum Launch {
    /// An older launch that is over: it started at or before our `debug` returned and is gone. Another pass
    /// is made.
    Ended,
    /// Stopped, and started after our `debug`: the launch that `debug` held for this run.
    Held,
    /// Stopped, and started before our `debug` returned: an older launch that took a hold, which is
    /// resumed and waited for.
    TookHold,
    /// Not stopped, and started before our `debug` returned: a run already in flight (a scheduled one),
    /// which is waited for.
    InFlight,
}

/// The end of a `run` whose launch has no start time: the pid `kickstart -p` named was gone when it was
/// registered, or at the read of its start. Whose launch it was is not known, so it is in doubt, in the
/// stranded hold ([`run_vanished`]). [`launch_of`] ends with it for a pid `launchctl procinfo` does not
/// name; `run` ends with it for the other two.
pub(crate) fn launch_unknown(id: &Id, pid: u32) -> Error {
    stranded_hold(id, run_vanished(id, pid))
}

/// The [`Launch`] of the pid `kickstart -p` named for a run of `id`, or the end of the run: `started` is its
/// start time and `then` what the reads showed after it. `ta` is the time read after the `launchctl debug`
/// process was reaped (both in `mach_absolute_time` units): a start after `ta` began after `debug`; one at
/// or before it began before `debug` returned.
///
/// | reads | the launch is | result |
/// | --- | --- | --- |
/// | [`Then::Stranger`] | not known: this run's, or a scheduled run's | ends: [`launch_unknown`] |
/// | gone, started after `ta` | ours, which ended before goetia could follow it | ends: [`run_ended_unfollowed`] |
/// | running, started after `ta` | ours, our `kickstart`'s, with no hold | ends: [`run_unfollowed`] |
/// | gone, started at or before `ta` | an older one, that is over | [`Launch::Ended`] |
/// | stopped, started after `ta` | the one `debug` held | [`Launch::Held`] |
/// | stopped, started at or before `ta` | an older one that took a hold | [`Launch::TookHold`] |
/// | running, started at or before `ta` | a run in flight | [`Launch::InFlight`] |
pub(crate) fn launch_of(started: u64, then: Then, ta: u64, id: &Id, pid: u32) -> Result<Launch, Error> {
    let ours = started > ta;
    match (then, ours) {
        (Then::Stranger, _) => Err(launch_unknown(id, pid)),
        (Then::Process { stopped: true }, true) => Ok(Launch::Held),
        (Then::Process { stopped: true }, false) => Ok(Launch::TookHold),
        (Then::Process { stopped: false }, false) => Ok(Launch::InFlight),
        (Then::Process { stopped: false }, true) => Err(run_unfollowed(id, pid)),
        (Then::Gone { .. }, false) => Ok(Launch::Ended),
        (Then::Gone { status, .. }, true) => Err(run_ended_unfollowed(id, status)),
    }
}

/// Whether one `launchctl print` body shows a job whose `bootout` has returned and whose process has
/// not exited: `state = SIGTERMed` (measured on macOS CI, 2026-11-09). Apple does not guarantee the
/// format, so any other `state`, one this does not recognise included, is a loaded job.
pub(crate) fn tearing_down(print_body: &str) -> bool {
    find_field(print_body, "state").map(str::trim) == Some("SIGTERMed")
}

/// What a `launchctl print` must show before goetia ends the `kickstart` an expiry left running.
/// Ended before launchd has the request, the start is lost, so only a reading that cannot be an
/// older instance of the job counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Evidence {
    /// `spawn scheduled`: a start queued. Where a `running` could be an older instance, which would
    /// not hold this request: after a read that did not say outright that the job has no process.
    Queued,
    /// A start queued, or the job running (`pid` attached from `xpcproxy` on): after a read that said the job is
    /// stopped or not loaded, where a `running` is a fork after it.
    QueuedOrRunning,
}

impl Evidence {
    /// Whether one `launchctl print` body shows it. Any other reading, an unrecognised or missing
    /// `state` included, is no evidence that launchd has the request.
    pub(crate) fn shown_by(self, print_body: &str) -> bool {
        let queued = spawn_scheduled(print_body);
        match self {
            Evidence::Queued => queued,
            Evidence::QueuedOrRunning => queued || classify(print_body).0 == State::Running,
        }
    }
}

/// Which `print` a start decides from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrintRead {
    /// The first since the start began, or since it loaded the job again.
    First,
    /// The one after a launch that is over, which was last seen so. [`LastSeen::Never`] is also a `kickstart`
    /// that named no launch.
    After(LastSeen),
}

/// The last thing a start has asked launchd for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LastRequest {
    Nothing,
    /// A `bootstrap`. launchd starts an `on-failure` or `always` job by itself then (`RunAtLoad`).
    Load,
    Kickstart,
}

/// What a start does next.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StartStep {
    /// Boots the job out, loads it again and reads it as [`PrintRead::First`].
    Reload,
    /// Sends a `kickstart`, which this evidence allows to end at the deadline.
    Kick(Evidence),
    /// Follows this launch to its program's exec, and goes on as [`followed`] says.
    Follow(u32),
    /// Reads the job once `print` has the end of the launch `pid`, as [`PrintRead::After`].
    Record {
        pid: u32,
        last_seen: LastSeen,
    },
    Done(StartVerdict),
}

/// How a start ends.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StartVerdict {
    /// The job's program ran.
    Started,
    /// launchd has the request, and the start does not wait for more.
    Requested,
    NotStarted(LaunchEnd),
    /// Neither is known.
    Unconfirmed,
}

/// What a start does after it followed the launch `pid`.
pub(crate) fn followed(pid: u32, then: Then) -> StartStep {
    match then {
        Then::Process { .. } => StartStep::Done(StartVerdict::Started),
        Then::Gone { last_seen, .. } => StartStep::Record { pid, last_seen },
        Then::Stranger => {
            let last_seen = LastSeen::Never;
            StartStep::Record { pid, last_seen }
        }
    }
}

/// What a start does after a `print` that shows `job`. `asked` is what it has asked for so far, and `waits` whether
/// its budget lets it wait. The first row that fits is the step:
///
/// | read | job | asked | | step |
/// | --- | --- | --- | --- | --- |
/// | after [`AfterExec`](LastSeen::AfterExec) | any | something | | started |
/// | any | going away, or absent | nothing | | reload |
/// | any | going away | something | | unconfirmed |
/// | any | held back | nothing | | reload |
/// | any | held back | something | does not wait | requested |
/// | any | held back for its program or account | something | waits | not started: launchd waits for it |
/// | any | held back, unexplained | something | waits | unconfirmed |
/// | first | a process | any | waits | follow it |
/// | first | a process | any | does not wait | requested |
/// | any | no process | nothing | waits, `always` | reload |
/// | first | no process | a load | does not wait, `on-failure` or `always` | requested |
/// | first | no process, or absent | not a `kickstart` | | kick |
/// | after [`BeforeExec`](LastSeen::BeforeExec) | any | something | | not started: the launch ended before its exec |
/// | after any | any | not a `kickstart` | | kick |
/// | after any | any | a `kickstart` | | unconfirmed |
///
/// - A launch that ended before the start asked for anything is no answer to it.
/// - An `always` job that has no process is one launchd is not keeping alive as it was asked to, or is throttling.
///   A reload ends either.
/// - A reload needs that nothing was asked and leaves a load, and a kick leaves a `kickstart`, so a start ends.
pub(crate) fn start_step(
    read: PrintRead,
    job: PrintedJob,
    asked: LastRequest,
    restart: Restart,
    waits: bool,
) -> StartStep {
    use StartStep::{Done, Follow, Kick, Reload};
    use StartVerdict::{NotStarted, Requested, Started, Unconfirmed};
    let nothing_asked = asked == LastRequest::Nothing;
    let evidence = match &job {
        PrintedJob::NoProcess { stopped: true } | PrintedJob::Absent => Evidence::QueuedOrRunning,
        _ => Evidence::Queued,
    };
    match (read, job) {
        (PrintRead::After(LastSeen::AfterExec), _) if !nothing_asked => Done(Started),
        (_, PrintedJob::TearingDown | PrintedJob::Absent | PrintedJob::HeldBack(_)) if nothing_asked => Reload,
        (_, PrintedJob::TearingDown) => Done(Unconfirmed),
        (_, PrintedJob::HeldBack(_)) if !waits => Done(Requested),
        (_, PrintedJob::HeldBack(held)) => Done(held.launch_end().map_or(Unconfirmed, NotStarted)),
        (PrintRead::First, PrintedJob::Process(pid)) if waits => Follow(pid),
        (PrintRead::First, PrintedJob::Process(_)) => Done(Requested),
        (_, PrintedJob::NoProcess { .. }) if nothing_asked && waits && restart == Restart::Always => Reload,
        (PrintRead::First, PrintedJob::NoProcess { .. })
            if asked == LastRequest::Load && !waits && restart != Restart::Never =>
        {
            Done(Requested)
        }
        (PrintRead::After(LastSeen::BeforeExec { status }), _) if !nothing_asked => {
            Done(NotStarted(LaunchEnd::BeforeExec {
                status: status.map(exit_of),
            }))
        }
        _ if asked != LastRequest::Kickstart => Kick(evidence),
        _ => Done(Unconfirmed),
    }
}

/// The value on the job's own first `key = value` line of a `launchctl print` body, one that is in no block
/// ([`lines_of`]).
pub(crate) fn find_field<'a>(print_body: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key} = ");
    lines_of(print_body)
        .filter(|(block, _)| block.is_none())
        .find_map(|(_, line)| line.strip_prefix(prefix.as_str()))
}

/// The lines of a `launchctl print` body, each with the block it is in: a block runs from `\t<name> = {` to the next
/// `\t}`, and a line in none is a field of the job, given without its tab. A block's lines are given as they are,
/// at any indent: one of the command's arguments can hold line feeds, and what follows one is the command's text.
fn lines_of(print_body: &str) -> impl Iterator<Item = (Option<&str>, &str)> {
    let mut block = None;
    print_body.lines().filter_map(move |line| {
        if block.is_some() {
            if line == "\t}" {
                block = None;
                return None;
            }
            return Some((block, line));
        }
        let field = line.strip_prefix('\t')?;
        block = field.strip_suffix(" = {");
        block.is_none().then_some((None, field))
    })
}

/// `kickstart -p`'s stdout: the bare decimal pid and a newline, nothing else. `None` unless the
/// whole `<digits>\n` line is present.
///
/// The newline is the point: a capture cut mid-write would turn `"4766\n"` into `"47"`, which
/// parses as a different pid, possibly live and someone else's. The caller in `manager` reads a pid
/// only from a capture that reached EOF, so neither rule alone stands between a truncated read and a
/// confident answer.
pub(crate) fn kickstart_pid(stdout: &str) -> Option<u32> {
    let digits = stdout.strip_suffix('\n')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Digits too large for a `u32` are not a pid either.
    digits.parse().ok()
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod state_tests;
