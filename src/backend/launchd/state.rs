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
/// for a body with neither line. `print` has one line for an end: one of these two, or `last exit reason`, which this
/// does not read. While a run is in flight (a `pid` line) it holds the run before's.
pub(crate) fn last_result(print_body: &str) -> Option<Exit> {
    if let Some(code) = find_field(print_body, "last exit code") {
        return code.split(':').next()?.trim().parse().ok().map(Exit::Code);
    }
    let signal = find_field(print_body, "last terminating signal")?;
    signal.rsplit(':').next()?.trim().parse().ok().map(Exit::Signal)
}

/// What was missing when launchd last tried to start a job: it puts a job it cannot start in its penalty box, with
/// the event that takes it out. Creating a missing program is such an event, and `chmod +x` is not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PenaltyBox {
    /// A file at this path that launchd can execute.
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
            PenaltyBox::Program(path) => Some(LaunchEnd::CannotExecute { path }),
            PenaltyBox::Account(name) => Some(LaunchEnd::NoAccount { name }),
            PenaltyBox::Unexplained => None,
        }
    }
}

/// What launchd launches for a job, as `launchctl print` shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Launched {
    pub(crate) program: Option<PathBuf>,
    /// `None` for a job with no `cwd` of its own.
    pub(crate) cwd: Option<PathBuf>,
}

impl Launched {
    fn read(print_body: &str) -> Launched {
        let path = |key| find_field(print_body, key).map(PathBuf::from);
        Launched {
            program: path("program"),
            cwd: path("working directory"),
        }
    }
}

/// How a launch ended, in the one line that `launchctl print` has for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum End {
    Exit(Exit),
    /// Neither a code nor a signal, in launchd's words: the `last exit reason`, or a `last exit code` that is no
    /// number, such as `(abandoned)`.
    Other(String),
}

impl End {
    /// `None` for a job that has never exited.
    fn read(print_body: &str) -> Option<End> {
        if let Some(exit) = last_result(print_body) {
            return Some(End::Exit(exit));
        }
        if let Some(reason) = find_field(print_body, "last exit reason") {
            return Some(End::Other(reason.trim().to_string()));
        }
        let words = find_field(print_body, "last exit code")?.trim();
        (words != "(never exited)").then(|| End::Other(words.to_string()))
    }

    /// What a start makes of a launch of `launched` that ended so.
    fn verdict(&self, launched: &Launched) -> StartVerdict {
        match self {
            End::Exit(Exit::Code(CANNOT_RUN)) => StartVerdict::ExitCode78(launched.clone()),
            End::Exit(_) => StartVerdict::Started,
            End::Other(words) if words == OS_REASON_DYLD => StartVerdict::Started,
            End::Other(words) => StartVerdict::OtherEnd(words.clone()),
        }
    }
}

/// What `launchctl print` shows of a job's launches that are over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Past {
    /// How many there are: `runs`, which counts a launch from its start, less the one that a process is of. `None` for
    /// a body without `runs`.
    pub(crate) launches: Option<u32>,
    /// How the last of them ended.
    pub(crate) ended: Option<End>,
    pub(crate) launched: Launched,
}

impl Past {
    fn read(print_body: &str) -> Past {
        let runs = find_field(print_body, "runs").and_then(|s| s.trim().parse::<u32>().ok());
        let in_flight = u32::from(has_process(print_body).is_some());
        Past {
            launches: runs.map(|runs| runs.saturating_sub(in_flight)),
            ended: End::read(print_body),
            launched: Launched::read(print_body),
        }
    }

    /// Whether the last of them ended after the start had `asked` for that, or after its first read if it has asked for
    /// nothing. `false` if either count is unknown (a body without `runs`).
    fn is_since(&self, asked: LastRequest) -> bool {
        let before = match asked {
            LastRequest::Nothing { past } => past,
            LastRequest::Load | LastRequest::Kickstart => Some(0),
        };
        matches!((self.launches, before), (Some(launches), Some(before)) if launches > before)
    }
}

/// What `launchctl print` shows of a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrintedJob {
    /// launchd does not have it.
    Absent,
    /// Its `bootout` has returned, and launchd is still taking it down ([`tearing_down`]).
    TearingDown,
    /// It runs the program (`state = running`).
    Running,
    /// It has a process that does not run the program yet: launchd starts `xpcproxy`, which execs it.
    Launching { past: Past },
    /// It has no process, and launchd starts none until something changes. The last launch of `past` is the one that
    /// put it there.
    HeldBack { by: PenaltyBox, past: Past },
    /// It has no process. `stopped` is whether `print` says outright that it has none ([`State::Stopped`]), so that no
    /// start of it is under way.
    NoProcess { past: Past, stopped: bool },
}

impl PrintedJob {
    /// Its launches that are over, where the start has a use for them.
    pub(crate) fn past(&self) -> Option<&Past> {
        match self {
            PrintedJob::Launching { past } | PrintedJob::HeldBack { past, .. } | PrintedJob::NoProcess { past, .. } => {
                Some(past)
            }
            PrintedJob::Absent | PrintedJob::TearingDown | PrintedJob::Running => None,
        }
    }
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
    if find_field(body, "state").map(str::trim) == Some("running") {
        return PrintedJob::Running;
    }
    match classify(body) {
        (_, Some(_)) => PrintedJob::Launching { past: Past::read(body) },
        _ if in_penalty_box(body) => PrintedJob::HeldBack {
            by: penalty_box(body),
            past: Past::read(body),
        },
        (state, None) => PrintedJob::NoProcess {
            past: Past::read(body),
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

/// What the reads of the process `kickstart -p` named showed once its start time was read: that it is
/// not the job's launch, that it is gone, or how it stands after its exec.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Then {
    /// `launchctl procinfo` did not name the pid as the job's launch: it is another process's. Nothing
    /// else was read of it.
    Stranger,
    /// No process at a later read, or one the watch showed had exited after it, or one that exited before
    /// its first exec: with its `wait(2)` status where the watch kept one.
    Gone(Option<i32>),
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
        (Then::Gone(_), false) => Ok(Launch::Ended),
        (Then::Gone(status), true) => Err(run_ended_unfollowed(id, status)),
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
    /// stopped, where a `running` is a fork after it.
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

/// The last thing a start has asked launchd for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LastRequest {
    /// Nothing yet. `past` launches were over at the start's first read, where `print` says so: one that ends after
    /// that is an answer to this start.
    Nothing {
        past: Option<u32>,
    },
    /// A `bootstrap`, which empties the job's history: an end that `print` shows from here on is of a launch since.
    /// launchd starts an `on-failure` or `always` job by itself then (`RunAtLoad`).
    Load,
    Kickstart,
}

/// What a start does next.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StartStep {
    /// Boots the job out and loads it again.
    Reload,
    /// Sends a `kickstart`, which this evidence allows to end at the deadline.
    Kick(Evidence),
    /// Waits for launchd to show more.
    ReadAgain,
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
    /// Neither is known: this was launched, and ended with [`CANNOT_RUN`].
    ExitCode78(Launched),
    /// Neither is known: launchd says that the launch ended with this, which may be before the program's exec or
    /// after it.
    OtherEnd(String),
    /// Neither is known: the job is in the penalty box, for a reason goetia does not know.
    HeldBack,
    /// Neither is known: the job, which the start found loaded or loaded, is not loaded any more or is going away. The
    /// start does not load it again.
    Unloaded,
}

/// How a launch ends that could not run the program, for a missing interpreter or `cwd` among others: `xpcproxy`
/// exits with `EX_CONFIG`. A program can exit with it too.
const CANNOT_RUN: i32 = 78;

/// The one reason that shows the exec succeeded: dyld runs after the exec, so it fails there too, for a missing library
/// for example.
const OS_REASON_DYLD: &str = "OS_REASON_DYLD";

/// What a start that waits does after a `print` that shows `job`. `asked` is what it has asked for so far. The first
/// row that fits is the step:
///
/// | job | nothing asked | loaded by this start |
/// | --- | --- | --- |
/// | runs its program | started | started |
/// | a new end by a signal, or by a code other than [`CANNOT_RUN`] | started | started |
/// | the new end [`CANNOT_RUN`] | exit code 78 | exit code 78 |
/// | a new end by [`OS_REASON_DYLD`] | started | started |
/// | any other new end without a code or signal | other end | other end |
/// | newly held back for its program or account | not started, with that reason | the same |
/// | newly held back, unexplained | held back | held back |
/// | going away, or absent | unloaded | unloaded |
/// | held back before | reload | as above |
/// | no process, and `print` says it is stopped | reload | `never`: kick once. Otherwise read again |
/// | no process otherwise | read again | the same |
/// | a process before its exec | read again | read again |
///
/// - **A new end** is of a launch that ended after the start's first read, or after its load, which sets `runs` to 0:
///   `runs` dates an end ([`Past`]), and `print` shows one until the next launch has ended. A count that another
///   command's load has set back dates nothing.
/// - **A job that is not stopped is left alone.** launchd holds a start of it, so a `bootout` could end the daemon that
///   launchd has just launched. A state goetia does not know is taken for that too.
/// - **A stopped job is loaded again**: launchd plans no launch of it, so the `bootout` cannot cut one short.
/// - A reload needs that nothing was asked and leaves a load, and a kick needs a load and leaves a `kickstart`: each
///   is made at most once.
pub(crate) fn start_step(job: PrintedJob, asked: LastRequest, restart: Restart) -> StartStep {
    use StartStep::{Done, Kick, ReadAgain, Reload};
    use StartVerdict::{HeldBack, NotStarted, Started, Unloaded};
    let evidence = evidence_after(&job);
    let past = job.past();
    let is_since = past.is_some_and(|past| past.is_since(asked));
    if let (true, PrintedJob::Launching { .. } | PrintedJob::NoProcess { .. }) = (is_since, &job)
        && let Some(past) = past
        && let Some(end) = past.ended.as_ref()
    {
        return Done(end.verdict(&past.launched));
    }
    match (asked, job) {
        (_, PrintedJob::Running) => Done(Started),
        (LastRequest::Nothing { .. }, PrintedJob::HeldBack { .. }) if !is_since => Reload,
        (_, PrintedJob::HeldBack { by, .. }) => Done(by.launch_end().map_or(HeldBack, NotStarted)),
        (_, PrintedJob::TearingDown | PrintedJob::Absent) => Done(Unloaded),
        (LastRequest::Nothing { .. }, PrintedJob::NoProcess { stopped: true, .. }) => Reload,
        (LastRequest::Load, PrintedJob::NoProcess { .. }) if restart == Restart::Never => Kick(evidence),
        (_, PrintedJob::Launching { .. } | PrintedJob::NoProcess { .. }) => ReadAgain,
    }
}

/// [`start_step`] of a start that does not wait (`--timeout 0`): it is done once launchd has a request, its own or
/// the one a load makes, and it loads a job again only where launchd holds it back, as a `kickstart` could start nothing
/// there. A job that is gone is unloaded here too.
pub(crate) fn request_step(job: PrintedJob, asked: LastRequest, restart: Restart) -> StartStep {
    use StartStep::{Done, Kick, Reload};
    use StartVerdict::{Requested, Unloaded};
    let evidence = evidence_after(&job);
    match (asked, job) {
        (LastRequest::Kickstart, _) | (_, PrintedJob::Running | PrintedJob::Launching { .. }) => Done(Requested),
        (_, PrintedJob::TearingDown | PrintedJob::Absent) => Done(Unloaded),
        (LastRequest::Nothing { .. }, PrintedJob::HeldBack { .. }) => Reload,
        (LastRequest::Load, PrintedJob::HeldBack { .. }) => Done(Requested),
        (LastRequest::Load, PrintedJob::NoProcess { .. }) if restart != Restart::Never => Done(Requested),
        (_, PrintedJob::NoProcess { .. }) => Kick(evidence),
    }
}

/// What ends a `kickstart` sent after a read that showed `job`.
fn evidence_after(job: &PrintedJob) -> Evidence {
    match job {
        PrintedJob::NoProcess { stopped: true, .. } => Evidence::QueuedOrRunning,
        _ => Evidence::Queued,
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
/// `\t}`, and a line in none is a field of the job, given without its tab. A manifest's strings hold no control
/// character, so each is on one line of its block, and `\t}` always ends the block.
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
