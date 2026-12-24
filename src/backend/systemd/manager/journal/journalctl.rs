//! The real journal: `journalctl`, run once per query, with the environment every `systemctl` of
//! goetia's gets (no `SYSTEMD_*` of the caller's).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Read as _, Seek as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::DirEntryExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

use super::{Cursor, Entries, Entry, Follower, Journal, Match, RotationCheck, Scope, Stop};
use crate::backend::bounded::{self, Finished, Reservation, Role};
use crate::backend::client::{Client as _, ClientError, Real, Wait};
use crate::backend::systemd::manager::systemctl::environment;
use crate::error::{Error, Result};
use crate::manager::Budget;
use crate::manager::budget::Deadline;

/// What every query passes: all of every field (`-a`), as JSON, with no pager.
const COMMON: [&str; 4] = ["-a", "-o", "json", "--no-pager"];

/// Where journald keeps its files: volatile and persistent storage.
const DIRECTORIES: [&str; 2] = ["/run/log/journal", "/var/log/journal"];

pub(in crate::backend::systemd::manager) struct Journalctl {
    program: Vec<String>,
    /// Where the journal's files are, which `program` reads.
    directories: Vec<PathBuf>,
    /// Runs `journalctl --sync`.
    client: Real,
}

impl Journalctl {
    pub(in crate::backend::systemd::manager) fn native() -> Journalctl {
        Journalctl::of(
            vec!["journalctl".to_string()],
            DIRECTORIES.iter().map(PathBuf::from).collect(),
        )
    }

    /// The journal as `program` answers it, with the arguments of a query after `program`'s own, from
    /// the files in `directories`.
    pub(in crate::backend::systemd::manager) fn of(program: Vec<String>, directories: Vec<PathBuf>) -> Journalctl {
        debug_assert!(!program.is_empty(), "a program to run");
        let client = Real::new(program.clone(), environment);
        Journalctl {
            program,
            directories,
            client,
        }
    }

    /// A `journalctl` with `arguments`, started, its output read by the caller and its diagnostics written to
    /// `stderr`. Nothing of it is waited for past `deadline`.
    fn query(&self, arguments: Arguments, kind: QueryKind, deadline: Deadline, stderr: File) -> Result<Lines> {
        let query = Query {
            program: self.program.clone(),
            arguments,
            directories: self.directories.clone(),
            deadline,
            stderr,
        };
        let Started { before, child, stdout } = query.start()?;
        Ok(Lines {
            query,
            running: Arc::new(Mutex::new(Running { child, stopped: false })),
            lines: stdout,
            before,
            checked: Checked::Nothing,
            kind,
            ended: false,
        })
    }
}

/// Whether a query ends on its own.
#[derive(Clone, Copy, PartialEq, Eq)]
enum QueryKind {
    /// It ends once it has given what the journal holds.
    Read,
    /// It ends only when stopped.
    Follow(RotationCheck),
}

struct Arguments {
    options: Vec<String>,
    /// The entry it reads after (`--after-cursor`).
    after: Option<Cursor>,
    matches: Vec<String>,
}

impl Arguments {
    fn to_vec(&self) -> Vec<String> {
        let after = self
            .after
            .iter()
            .map(|cursor| format!("--after-cursor={}", cursor.as_str()));
        self.options
            .iter()
            .cloned()
            .chain(after)
            .chain(self.matches.iter().cloned())
            .collect()
    }
}

/// What it takes to run one query's `journalctl`, as often as it has to be asked.
struct Query {
    program: Vec<String>,
    arguments: Arguments,
    /// Where the journal's files are.
    directories: Vec<PathBuf>,
    /// How long the query is waited for, however often it is asked. Once it has passed, the query is not asked and its
    /// output is not read.
    deadline: Deadline,
    /// What the `journalctl` wrote on stderr, which is only read for the error of a failed exit.
    stderr: File,
}

/// A `journalctl` that [`Query::start`] started.
struct Started {
    /// The journal's files just before.
    before: Listing,
    child: Arc<cosca::Child>,
    stdout: BufReader<cosca::PipeReader>,
}

/// What a pipe holds: one read takes all that is waiting.
const PIPE_SIZE: usize = 64 * 1024;

impl Query {
    fn argv(&self) -> Vec<String> {
        self.program.iter().cloned().chain(self.arguments.to_vec()).collect()
    }

    fn command(&self) -> String {
        self.argv().join(" ")
    }

    fn start(&self) -> Result<Started> {
        if self.deadline.expired() {
            return Err(ran_out());
        }
        let spawn_failed = |e: cosca::error::Error| Error::spawn(self.command(), e);
        let before = journal_files(&self.directories)?;
        let argv = self.argv();
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let diagnostics = self
            .stderr
            .try_clone()
            .map_err(|e| Error::os("make a file for `journalctl`'s diagnostics", e))?;
        let mut cmd = bounded::command(argv[0], &argv[1..]).map_err(spawn_failed)?;
        environment(&mut cmd);
        cmd.stdout(cosca::Stdio::pipe_out()).map_err(spawn_failed)?;
        cmd.stderr(cosca::Stdio::from_file(diagnostics)).map_err(spawn_failed)?;
        let mut child = cmd.spawn().map_err(spawn_failed)?;
        let Some(stdout) = child.stdout() else {
            return Err(Error::spawn(
                self.command(),
                std::io::Error::other("the child has no stdout pipe"),
            ));
        };
        Ok(Started {
            before,
            child: Arc::new(child),
            stdout: BufReader::with_capacity(PIPE_SIZE, stdout),
        })
    }
}

/// What [`journal_files`] found, compared whole.
#[derive(Default, PartialEq)]
struct Listing {
    /// The journal's files (`*.journal`, `*.journal~`), each with its inode number: journald rewrites an
    /// archived file under the same name.
    files: BTreeMap<PathBuf, u64>,
    /// The paths that could not be listed, each with why.
    unlisted: BTreeMap<PathBuf, io::ErrorKind>,
}

impl Listing {
    /// The paths in `directory`, each with its inode number; none where it cannot be listed, which is kept
    /// in `unlisted`.
    fn paths_in(&mut self, directory: &Path) -> Result<Vec<(PathBuf, u64)>> {
        let listed: io::Result<Vec<(PathBuf, u64)>> = std::fs::read_dir(directory).and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| (entry.path(), entry.ino())))
                .collect()
        });
        match listed {
            Ok(paths) => Ok(paths),
            Err(e) => {
                let kind = unlisted_kind(e).map_err(|e| Error::os_at("list the journal's files", directory, e))?;
                self.unlisted.insert(directory.to_path_buf(), kind);
                Ok(Vec::new())
            }
        }
    }
}

/// The journal's files in `directories` and one directory below each. That is more than `journalctl`
/// opens, on purpose: an extra name costs a repeat and a missing one costs lines.
///
/// A path that cannot be listed is not an error: `journalctl` reads what it can. A directory failing
/// alike at both listings (`EIO`, say) hides its names even if `journalctl` listed it in between; no read
/// on such a disk is promised whole.
fn journal_files(directories: &[PathBuf]) -> Result<Listing> {
    let is_journal = |path: &PathBuf| {
        let name = path.as_os_str().as_encoded_bytes();
        name.ends_with(b".journal") || name.ends_with(b".journal~")
    };
    let mut listing = Listing::default();
    for directory in directories {
        for (path, inode) in listing.paths_in(directory)? {
            if is_journal(&path) {
                listing.files.insert(path, inode);
                continue;
            }
            let below = listing.paths_in(&path)?;
            listing
                .files
                .extend(below.into_iter().filter(|(path, _)| is_journal(path)));
        }
    }
    Ok(listing)
}

/// The kind to record for an unlistable path. Running out of files or memory says nothing about the path
/// and is returned as the error: recorded, it would repeat a read for ever if only the second listing ran
/// out, and hide changes if both did.
pub(super) fn unlisted_kind(error: io::Error) -> io::Result<io::ErrorKind> {
    match error.raw_os_error() {
        Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM) => Err(error),
        _ => Ok(error.kind()),
    }
}

/// The deadline passed before `journalctl` was done, or before it was asked.
fn ran_out() -> Error {
    Error::os(
        "read the journal",
        io::Error::new(io::ErrorKind::TimedOut, "the wait ran out before `journalctl` was done"),
    )
}

/// A temp file for a `journalctl`'s diagnostics, made by the caller.
fn diagnostics() -> Result<File> {
    tempfile::tempfile().map_err(|e| Error::os("make a file for `journalctl`'s diagnostics", e))
}

/// The file a followed query's diagnostics go to, drawn from `draws`.
fn drawn(draws: &mut Reservation) -> Result<File> {
    draws
        .file()
        .map_err(|e| Error::os("make a file for `journalctl`'s diagnostics", e))
}

/// What the manager's entries are all written by: PID 1, the one writer of them a unit cannot be.
/// `journalctl -u` carries the same match; a bare `UNIT=` does not, and a unit's own process can write
/// an entry with any `MESSAGE_ID` and `UNIT`.
const FROM_PID_1: &str = "_PID=1";

/// The arguments of a query; the one place the scope is spelled.
fn arguments(scope: Scope, options: &[&str], after: Option<&Cursor>, matches: &[Match]) -> Arguments {
    let manager = scope == Scope::Manager;
    Arguments {
        options: COMMON
            .iter()
            .copied()
            .chain(manager.then_some("--system"))
            .chain(options.iter().copied())
            // Job numbers restart with each boot.
            .chain(matches.iter().any(|m| m.is("JOB_ID")).then_some("-b"))
            .map(str::to_string)
            .collect(),
        after: after.cloned(),
        matches: matches
            .iter()
            .map(Match::argument)
            .chain(manager.then(|| FROM_PID_1.to_string()))
            .collect(),
    }
}

impl Journal for Journalctl {
    fn newest_first(&self, matches: &[Match]) -> Result<Box<dyn Entries>> {
        // The newest-first read is `status`'s, which draws on no reservation.
        Ok(Box::new(self.query(
            arguments(Scope::Manager, &["-r"], None, matches),
            QueryKind::Read,
            Budget::Unbounded.start(),
            diagnostics()?,
        )?))
    }

    fn follow(
        &self,
        scope: Scope,
        matches: &[Match],
        after: Option<&Cursor>,
        check: RotationCheck,
        _deadline: Deadline,
        draws: &mut Reservation,
    ) -> Result<Box<dyn Follower>> {
        Ok(Box::new(self.query(
            arguments(scope, &["-f", "-n", "all"], after, matches),
            QueryKind::Follow(check),
            Budget::Unbounded.start(),
            drawn(draws)?,
        )?))
    }

    fn read_after(
        &self,
        scope: Scope,
        matches: &[Match],
        cursor: Option<&Cursor>,
        deadline: Deadline,
        draws: &mut Reservation,
    ) -> Result<Box<dyn Entries>> {
        Ok(Box::new(self.query(
            arguments(scope, &[], cursor, matches),
            QueryKind::Read,
            deadline,
            drawn(draws)?,
        )?))
    }

    fn tail(&self, matches: &[Match], deadline: Deadline) -> Result<Option<Cursor>> {
        // Before any request: a failure here sends nothing, so it draws on no reservation.
        let mut lines = self.query(
            arguments(Scope::Output, &["-n", "1"], None, matches),
            QueryKind::Read,
            deadline,
            diagnostics()?,
        )?;
        lines.next()?.map(|entry| entry.cursor()).transpose()
    }

    fn sync(&self, deadline: Deadline) -> Result<()> {
        if deadline.expired() {
            return Err(ran_out());
        }
        let wait = match deadline.at() {
            None => Wait::ToCompletion,
            Some(_) => Wait::Bounded {
                role: Role::UncountedQuery,
                deadline,
            },
        };
        let command = format!("{} --sync", self.program.join(" "));
        let finished = self
            .client
            .run(&["--sync"], wait, &mut Reservation::default())
            .map_err(|error| {
                let (ClientError::NotRun(source)
                | ClientError::MayHaveRun(source)
                | ClientError::Lost { error: source, .. }) = error;
                Error::spawn(command.clone(), source)
            })?;
        match finished {
            Finished::Exited { status, .. } if status.success() => Ok(()),
            Finished::Exited { status, capture } => Err(Error::command(command, status, &capture.stderr)),
            Finished::Expired => Err(ran_out()),
            Finished::Left(_) => unreachable!("only a request is left running"),
        }
    }
}

/// The `journalctl` of a query that runs now, shared with each [`Stop`] made of the query.
struct Running {
    /// Dropped with the [`Lines`] and every [`Stop`] of it, which ends the `journalctl` if it still runs.
    child: Arc<cosca::Child>,
    /// Set by a [`Stop`] before it kills the child, so its end is the end that was asked for. No other
    /// child is started once it is set.
    stopped: bool,
}

/// How much of what was read from the `journalctl` that runs now needs no further listing of the files.
#[derive(Clone, Copy)]
enum Checked {
    Nothing,
    /// The first bytes of the buffer, this many: what had been read when the files were last listed.
    Buffered(usize),
    Everything,
}

/// The lines `journalctl -o json` writes, one entry each.
///
/// `journalctl` lists the journal's files, then opens each by name, and leaves out one journald renames or
/// replaces in between, possibly with exit 0. A follower opens it later, and still skips the entries in it
/// that are older than one it has already read. It writes nothing before it has opened every file (and,
/// following, set its watches and listed them again), so the first line, or the end of an output with none,
/// is kept only if the [`Listing`] is the same as before the query. Otherwise the query is asked again,
/// with no cap. That is from the source of systemd 255, 255.4 and 259.
///
/// A follower goes on opening files as journald rotates them, and can leave one out in the same way, so
/// under [`RotationCheck::Throughout`] this holds for every line: one is given only if the files, listed
/// after it was read, are still those before the query. It rests on the kernel: a listing waits for a
/// rename in progress in its directory, so one made after `journalctl` found the old file gone has the new
/// one. The query is asked again after the last entry given.
struct Lines {
    query: Query,
    running: Arc<Mutex<Running>>,
    /// The output of the `journalctl` that runs now.
    lines: BufReader<cosca::PipeReader>,
    /// The journal's files before that `journalctl` was started.
    before: Listing,
    checked: Checked,
    kind: QueryKind,
    ended: bool,
}

impl Entries for Lines {
    fn next(&mut self) -> Result<Option<Entry>> {
        if self.ended {
            return Ok(None);
        }
        let line = self.next_line();
        // Output that did not pass the check is never handed out, whatever kept it from passing.
        self.ended = !matches!(line, Ok(Some(_)));
        let Some(line) = line? else {
            return Ok(None);
        };
        let entry = Entry::parse(&line)?;
        if self.kind == QueryKind::Follow(RotationCheck::Throughout) {
            self.query.arguments.after = Some(entry.cursor()?);
        }
        Ok(Some(entry))
    }
}

impl Follower for Lines {
    fn stop(&self) -> Stop {
        let running = Arc::clone(&self.running);
        Arc::new(move || {
            let mut running = running.lock().unwrap();
            running.stopped = true;
            // It fails only where `pidfd_send_signal` is refused, a call goetia requires, and not for a child
            // that has exited.
            _ = running.child.kill();
        })
    }
}

impl Lines {
    /// The next whole line that passed the check, or `None` at the end: the output's own, or a [`Stop`]'s,
    /// which leaves out what did not pass.
    fn next_line(&mut self) -> Result<Option<Vec<u8>>> {
        let mut line = Vec::new();
        loop {
            let buffered = self.fill()?;
            let at_the_end = buffered.is_empty();
            let end = buffered
                .iter()
                .position(|byte| *byte == b'\n')
                .map(|newline| newline + 1);
            if end.is_none() && !at_the_end {
                self.take_into(&mut line, self.lines.buffer().len());
                continue;
            }
            if !self.is_checked(end) {
                if at_the_end && self.running.lock().unwrap().stopped {
                    return Ok(None);
                }
                if journal_files(&self.query.directories)? != self.before {
                    if !self.restart()? {
                        return Ok(None);
                    }
                    line.clear();
                    continue;
                }
                self.checked = match self.kind {
                    QueryKind::Follow(RotationCheck::Throughout) => Checked::Buffered(self.lines.buffer().len()),
                    QueryKind::Follow(RotationCheck::AtStart) | QueryKind::Read => Checked::Everything,
                };
            }
            let Some(end) = end else {
                // A line the child did not finish (it was killed mid-write) is no entry: the exit status
                // says whether that was a failure.
                self.finish()?;
                return Ok(None);
            };
            self.take_into(&mut line, end);
            return Ok(Some(line));
        }
    }

    /// Whether the line that ends at `end` in the buffer needs no listing. The output's end (`None`) needs
    /// one only where no line has passed: nothing is given there.
    fn is_checked(&self, end: Option<usize>) -> bool {
        match self.checked {
            Checked::Nothing => false,
            Checked::Buffered(bytes) => end.is_none_or(|end| end <= bytes),
            Checked::Everything => true,
        }
    }

    /// Moves the first `bytes` of the buffer to the end of `line`.
    fn take_into(&mut self, line: &mut Vec<u8>, bytes: usize) {
        line.extend_from_slice(&self.lines.buffer()[..bytes]);
        self.lines.consume(bytes);
        if let Checked::Buffered(checked) = &mut self.checked {
            // The start of a line can be taken before the listing that is made once its end is read.
            *checked = checked.saturating_sub(bytes);
        }
    }

    /// What was read and not yet taken, waiting for output where there is none; empty at its end.
    fn fill(&mut self) -> Result<&[u8]> {
        if self.lines.buffer().is_empty() {
            self.wait_for_output()?;
        }
        while let Err(e) = self.lines.fill_buf() {
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(Error::os("read from `journalctl`", e));
            }
        }
        Ok(self.lines.buffer())
    }

    /// Waits until the `journalctl` has written something, or has closed its output. `Err` where the query's deadline
    /// passes first, or has passed, whatever there is to read by then.
    fn wait_for_output(&self) -> Result<()> {
        let mut output = [PollFd::new(self.lines.get_ref().as_fd(), PollFlags::POLLIN)];
        let mut failed = None;
        let woken = self.query.deadline.sleep_until_woken(|millis| {
            // One poll takes fewer milliseconds than a deadline can have left; the rest is slept in the next.
            let timeout = millis.map_or(PollTimeout::NONE, |millis| {
                PollTimeout::try_from(millis).unwrap_or(PollTimeout::MAX)
            });
            match poll(&mut output, timeout) {
                Ok(ready) => ready > 0,
                Err(Errno::EINTR) => false,
                Err(e) => {
                    failed = Some(e);
                    true
                }
            }
        });
        match failed {
            Some(e) => Err(Error::os("wait for `journalctl`'s output", io::Error::from(e))),
            None if woken => Ok(()),
            None => Err(ran_out()),
        }
    }

    /// Ends the `journalctl` that runs and starts another in its place, unchecked, or `false` where a
    /// [`Stop`] came first.
    fn restart(&mut self) -> Result<bool> {
        let old = self.child();
        // The next one has the diagnostics file to itself.
        old.kill()
            .and_then(|()| old.wait())
            .map_err(|e| Error::spawn(self.query.command(), e))?;
        let stderr = &mut self.query.stderr;
        stderr
            .set_len(0)
            .and_then(|()| stderr.rewind())
            .map_err(|e| Error::os("empty the file of `journalctl`'s diagnostics", e))?;
        // Held over the start, so a `Stop` kills the new child or keeps it from being started.
        let mut running = self.running.lock().unwrap();
        if running.stopped {
            return Ok(false);
        }
        let Started { before, child, stdout } = self.query.start()?;
        running.child = child;
        self.lines = stdout;
        self.before = before;
        self.checked = Checked::Nothing;
        Ok(true)
    }

    /// The `journalctl` that runs now, for a wait that must not hold the lock a [`Stop`] takes.
    fn child(&self) -> Arc<cosca::Child> {
        Arc::clone(&self.running.lock().unwrap().child)
    }

    /// The output is at its end: it was stopped, or `journalctl` ended `Ok`, or failed with what it
    /// said.
    fn finish(&mut self) -> Result<()> {
        let command = self.query.command();
        let child = self.child();
        let ended = match self.query.deadline.at() {
            None => child.wait().map(Some),
            Some(at) => child.wait_deadline(at),
        };
        let Some(status) = ended.map_err(|e| Error::spawn(command.clone(), e))? else {
            return Err(ran_out());
        };
        if self.running.lock().unwrap().stopped {
            return Ok(());
        }
        if status.success() {
            if self.kind != QueryKind::Read {
                return Err(Error::os(
                    "follow the journal",
                    std::io::Error::other(format!("`{command}` ended on its own")),
                ));
            }
            return Ok(());
        }
        let mut said = Vec::new();
        // The child has exited, so what it wrote is whole.
        let stderr = &mut self.query.stderr;
        let read = stderr.rewind().and_then(|()| stderr.read_to_end(&mut said));
        if let Err(e) = read {
            return Err(Error::Both {
                first: Box::new(Error::command(command, status, b"")),
                then: Box::new(Error::os("read `journalctl`'s diagnostics", e)),
            });
        }
        Err(Error::command(command, status, &said))
    }
}
