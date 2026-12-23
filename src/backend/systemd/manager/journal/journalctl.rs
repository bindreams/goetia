//! The real journal: `journalctl`, run once per query, with the environment every `systemctl` of
//! goetia's gets (no `SYSTEMD_*` of the caller's).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Read as _, Seek as _};
use std::os::unix::fs::DirEntryExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::{Cursor, Entries, Entry, Follower, Journal, Match, RotationCheck, Scope, Stop};
use crate::backend::bounded::{self, Finished, Reservation};
use crate::backend::client::{Client as _, ClientError, Real, Wait};
use crate::backend::systemd::manager::systemctl::environment;
use crate::error::{Error, Result};

/// What every query passes: all of every field (`-a`), as JSON, with no pager.
const COMMON: [&str; 4] = ["-a", "-o", "json", "--no-pager"];

/// Where journald keeps its files: volatile and persistent storage.
const DIRECTORIES: [&str; 2] = ["/run/log/journal", "/var/log/journal"];

pub(in crate::backend::systemd::manager) struct Journalctl {
    program: Vec<String>,
    /// Where the journal's files are, which `program` reads.
    directories: Vec<PathBuf>,
    /// Runs `journalctl --sync` to completion.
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
    /// `stderr`. `follows`: the query does not end on its own.
    fn query(&self, arguments: Vec<String>, follows: bool, stderr: File) -> Result<Lines> {
        let query = Query {
            argv: self.program.iter().cloned().chain(arguments).collect(),
            directories: self.directories.clone(),
            stderr,
        };
        let Started { before, child, stdout } = query.start()?;
        Ok(Lines {
            query,
            running: Arc::new(Mutex::new(Running { child, stopped: false })),
            lines: stdout,
            unchecked: Some(before),
            follows,
            ended: false,
        })
    }
}

/// What it takes to run one query's `journalctl`, as often as it has to be asked.
struct Query {
    argv: Vec<String>,
    /// Where the journal's files are.
    directories: Vec<PathBuf>,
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

impl Query {
    fn command(&self) -> String {
        self.argv.join(" ")
    }

    fn start(&self) -> Result<Started> {
        let spawn_failed = |e: cosca::error::Error| Error::spawn(self.command(), e);
        let before = journal_files(&self.directories)?;
        let argv: Vec<&str> = self.argv.iter().map(String::as_str).collect();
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
            stdout: BufReader::new(stdout),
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

/// `COMMON`, then `--system` for the [`Scope::Manager`] (the one place the scope is spelled), then
/// `options`, then `matches`, then [`FROM_PID_1`] for the [`Scope::Manager`].
fn arguments(scope: Scope, options: &[String], matches: &[Match]) -> Vec<String> {
    let manager = scope == Scope::Manager;
    COMMON
        .iter()
        .map(|argument| argument.to_string())
        .chain(manager.then(|| "--system".to_string()))
        .chain(options.iter().cloned())
        .chain(matches.iter().map(Match::argument))
        .chain(manager.then(|| FROM_PID_1.to_string()))
        .collect()
}

fn options(of: &[&str]) -> Vec<String> {
    of.iter().map(|option| option.to_string()).collect()
}

impl Journal for Journalctl {
    fn newest_first(&self, matches: &[Match]) -> Result<Box<dyn Entries>> {
        // The newest-first read is `status`'s, which draws on no reservation.
        Ok(Box::new(self.query(
            arguments(Scope::Manager, &options(&["-r"]), matches),
            false,
            diagnostics()?,
        )?))
    }

    fn follow(
        &self,
        scope: Scope,
        matches: &[Match],
        after: Option<&Cursor>,
        _check: RotationCheck,
        draws: &mut Reservation,
    ) -> Result<Box<dyn Follower>> {
        let mut chosen = options(&["-f", "-n", "all"]);
        // Job numbers restart with each boot.
        if matches.iter().any(|m| m.is("JOB_ID")) {
            chosen.push("-b".to_string());
        }
        if let Some(cursor) = after {
            chosen.push(format!("--after-cursor={}", cursor.as_str()));
        }
        Ok(Box::new(self.query(
            arguments(scope, &chosen, matches),
            true,
            drawn(draws)?,
        )?))
    }

    fn read_after(
        &self,
        scope: Scope,
        matches: &[Match],
        cursor: Option<&Cursor>,
        draws: &mut Reservation,
    ) -> Result<Vec<Entry>> {
        let mut chosen = Vec::new();
        // Job numbers restart with each boot.
        if matches.iter().any(|m| m.is("JOB_ID")) {
            chosen.push("-b".to_string());
        }
        if let Some(cursor) = cursor {
            chosen.push(format!("--after-cursor={}", cursor.as_str()));
        }
        let mut lines = self.query(arguments(scope, &chosen, matches), false, drawn(draws)?)?;
        let mut all = Vec::new();
        while let Some(entry) = lines.next()? {
            all.push(entry);
        }
        Ok(all)
    }

    fn tail(&self) -> Result<Option<Cursor>> {
        // Before any request: a failure here sends nothing, so it draws on no reservation.
        let mut lines = self.query(
            arguments(Scope::Output, &options(&["-n", "1"]), &[]),
            false,
            diagnostics()?,
        )?;
        lines.next()?.map(|entry| entry.cursor()).transpose()
    }

    fn sync(&self) -> Result<()> {
        let command = format!("{} --sync", self.program.join(" "));
        let finished = self
            .client
            .run(&["--sync"], Wait::ToCompletion, &mut Reservation::default())
            .map_err(|error| {
                let (ClientError::NotRun(source)
                | ClientError::MayHaveRun(source)
                | ClientError::Lost { error: source, .. }) = error;
                Error::spawn(command.clone(), source)
            })?;
        match finished {
            Finished::Exited { status, .. } if status.success() => Ok(()),
            Finished::Exited { status, capture } => Err(Error::command(command, status, &capture.stderr)),
            Finished::Expired | Finished::Left(_) => unreachable!("a run to completion does not expire"),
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

/// The lines `journalctl -o json` writes, one entry each.
///
/// `journalctl` lists the journal's files, then opens each by name, and leaves out one journald renames or
/// replaces in between, possibly with exit 0. A follower opens it later, and still skips the entries in it
/// that are older than one it has already read. It writes nothing before it has opened every file (and,
/// following, set its watches and listed them again), so [`Lines::check`] asks again, with no cap, until
/// the [`Listing`] is the same before the query and at its first output or end. That is from the source of
/// systemd 255, 255.4 and 259.
struct Lines {
    query: Query,
    running: Arc<Mutex<Running>>,
    /// The output of the `journalctl` that runs now.
    lines: BufReader<cosca::PipeReader>,
    /// The journal's files before that `journalctl` was started, until its output has passed the check.
    unchecked: Option<Listing>,
    /// The query does not end on its own: its output ending is a failure unless it was stopped.
    follows: bool,
    ended: bool,
}

impl Entries for Lines {
    fn next(&mut self) -> Result<Option<Entry>> {
        if self.ended {
            return Ok(None);
        }
        let checked = self.check();
        // Output that did not pass is never handed out, whatever kept it from passing.
        self.ended = !matches!(checked, Ok(true));
        if !checked? {
            return Ok(None);
        }
        let mut line = Vec::new();
        self.lines
            .read_until(b'\n', &mut line)
            .map_err(|e| Error::os("read from `journalctl`", e))?;
        // A line the child did not finish (it was killed mid-write) is no entry: the exit status
        // below says whether that was a failure.
        if line.ends_with(b"\n") {
            return Entry::parse(&line).map(Some);
        }
        self.ended = true;
        self.finish()
    }
}

impl Follower for Lines {
    fn stop(&self) -> Stop {
        let running = Arc::clone(&self.running);
        Arc::new(move || {
            let mut running = running.lock().unwrap();
            running.stopped = true;
            // A child that cannot be signalled has exited: it is ours, held by its pidfd.
            _ = running.child.kill();
        })
    }
}

impl Lines {
    /// Asks until the journal's files held still while `journalctl` opened them. `false` where a [`Stop`]
    /// came first and there is nothing to hand out: no output, or output that failed the check.
    fn check(&mut self) -> Result<bool> {
        while let Some(before) = self.unchecked.take() {
            let has_output = self.wait_for_output()?;
            if !has_output && self.running.lock().unwrap().stopped {
                return Ok(false);
            }
            if journal_files(&self.query.directories)? != before && !self.restart()? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Waits until the child has written something (`true`) or its output is at its end. Takes nothing
    /// from the entries.
    fn wait_for_output(&mut self) -> Result<bool> {
        loop {
            match self.lines.fill_buf() {
                Ok(output) => return Ok(!output.is_empty()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::os("read from `journalctl`", e)),
            }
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
        self.unchecked = Some(before);
        Ok(true)
    }

    /// The `journalctl` that runs now, for a wait that must not hold the lock a [`Stop`] takes.
    fn child(&self) -> Arc<cosca::Child> {
        Arc::clone(&self.running.lock().unwrap().child)
    }

    /// The output is at its end: it was stopped, or `journalctl` ended `Ok`, or failed with what it
    /// said.
    fn finish(&mut self) -> Result<Option<Entry>> {
        let command = self.query.command();
        let status = self.child().wait().map_err(|e| Error::spawn(command.clone(), e))?;
        if self.running.lock().unwrap().stopped {
            return Ok(None);
        }
        if status.success() {
            if self.follows {
                return Err(Error::os(
                    "follow the journal",
                    std::io::Error::other(format!("`{command}` ended on its own")),
                ));
            }
            return Ok(None);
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
