//! The real journal: `journalctl`, run once per query, with the environment every `systemctl` of
//! goetia's gets (no `SYSTEMD_*` of the caller's).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{Cursor, Entries, Entry, Follower, Journal, Match, Scope, Stop};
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

    /// [`Journalctl::query`] for a read that ends, asked until the journal's [`Listing`] held still
    /// while `journalctl` opened the files, with no cap. It lists the files and then opens each by
    /// name, so one that journald renames in between is left out, which the exit status need not say.
    /// It writes nothing before it has opened them all, so the listings compared are one before it and
    /// one at its first output or end.
    fn read(&self, arguments: Vec<String>, mut stderr: File) -> Result<Lines> {
        loop {
            let before = journal_files(&self.directories)?;
            let diagnostics = stderr
                .try_clone()
                .map_err(|e| Error::os("make a file for `journalctl`'s diagnostics", e))?;
            let mut lines = self.query(arguments.clone(), false, diagnostics)?;
            lines.wait_for_output()?;
            if journal_files(&self.directories)? == before {
                return Ok(lines);
            }
            // Ends this `journalctl`, so the next one has the diagnostics file to itself.
            drop(lines);
            stderr
                .set_len(0)
                .and_then(|()| stderr.rewind())
                .map_err(|e| Error::os("empty the file of `journalctl`'s diagnostics", e))?;
        }
    }

    /// `journalctl` with `arguments`, its output piped and read by the caller and its diagnostics
    /// written to `stderr`. `follows`: the query does not end on its own.
    fn query(&self, arguments: Vec<String>, follows: bool, stderr: File) -> Result<Lines> {
        let argv: Vec<&str> = self.program.iter().chain(&arguments).map(String::as_str).collect();
        let command = argv.join(" ");
        let spawn_failed = |e: cosca::error::Error| Error::spawn(command.clone(), e);
        let diagnostics = stderr
            .try_clone()
            .map_err(|e| Error::os("make a file for `journalctl`'s diagnostics", e))?;
        let mut cmd = bounded::command(argv[0], &argv[1..]).map_err(spawn_failed)?;
        environment(&mut cmd);
        cmd.stdout(cosca::Stdio::pipe_out()).map_err(spawn_failed)?;
        cmd.stderr(cosca::Stdio::from_file(diagnostics)).map_err(spawn_failed)?;
        let mut child = cmd.spawn().map_err(spawn_failed)?;
        let Some(stdout) = child.stdout() else {
            return Err(Error::spawn(
                command,
                std::io::Error::other("the child has no stdout pipe"),
            ));
        };
        Ok(Lines {
            lines: BufReader::new(stdout),
            child: Arc::new(child),
            stderr,
            command,
            follows,
            stopped: Arc::default(),
            ended: false,
        })
    }
}

/// What [`journal_files`] found, compared whole.
#[derive(Default, PartialEq)]
struct Listing {
    /// The paths of the journal's files (`*.journal`, `*.journal~`).
    files: BTreeSet<PathBuf>,
    /// The paths that could not be listed, each with why.
    unlisted: BTreeMap<PathBuf, io::ErrorKind>,
}

impl Listing {
    /// The paths in `directory`; none where it cannot be listed, which is kept in `unlisted`.
    fn paths_in(&mut self, directory: &Path) -> Result<Vec<PathBuf>> {
        let listed: io::Result<Vec<PathBuf>> = std::fs::read_dir(directory)
            .and_then(|entries| entries.map(|entry| entry.map(|entry| entry.path())).collect());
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
/// A path that cannot be listed is not an error, since `journalctl` reads what it can and says so
/// itself when that leaves it nothing. One hole is accepted: a directory that fails alike at both
/// listings, with `EIO` say, hides its names even if `journalctl` listed it in between. On such a disk
/// `journalctl` leaves out what it cannot read and still exits 0, so no read there is promised whole.
fn journal_files(directories: &[PathBuf]) -> Result<Listing> {
    let is_journal = |path: &PathBuf| {
        let name = path.as_os_str().as_encoded_bytes();
        name.ends_with(b".journal") || name.ends_with(b".journal~")
    };
    let mut listing = Listing::default();
    for directory in directories {
        for path in listing.paths_in(directory)? {
            if is_journal(&path) {
                listing.files.insert(path);
                continue;
            }
            let below = listing.paths_in(&path)?;
            listing.files.extend(below.into_iter().filter(is_journal));
        }
    }
    Ok(listing)
}

/// The kind a path that could not be listed is kept with. A process or system out of files or memory
/// is instead the error, given back: it says nothing about the path. Kept, it would have a read asked
/// for ever where only the listing after `journalctl`'s start ran out, and unchecked where both did.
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
        Ok(Box::new(self.read(
            arguments(Scope::Manager, &options(&["-r"]), matches),
            diagnostics()?,
        )?))
    }

    fn follow(
        &self,
        scope: Scope,
        matches: &[Match],
        after: Option<&Cursor>,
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
        let mut lines = self.read(arguments(scope, &chosen, matches), drawn(draws)?)?;
        let mut all = Vec::new();
        while let Some(entry) = lines.next()? {
            all.push(entry);
        }
        Ok(all)
    }

    fn tail(&self) -> Result<Option<Cursor>> {
        // Before any request: a failure here sends nothing, so it draws on no reservation.
        let mut lines = self.read(arguments(Scope::Output, &options(&["-n", "1"]), &[]), diagnostics()?)?;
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

/// The lines `journalctl -o json` writes, one entry each.
struct Lines {
    lines: BufReader<cosca::PipeReader>,
    /// Dropped with this (and with every [`Stop`] made of it), which ends the `journalctl` if it
    /// still runs.
    child: Arc<cosca::Child>,
    /// What the child wrote on stderr, which is only read for the error of a failed exit.
    stderr: File,
    command: String,
    /// The query does not end on its own: its output ending is a failure unless it was stopped.
    follows: bool,
    /// Set before the child is killed by a [`Stop`], so its end is the end that was asked for.
    stopped: Arc<AtomicBool>,
    ended: bool,
}

impl Entries for Lines {
    fn next(&mut self) -> Result<Option<Entry>> {
        if self.ended {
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
        let stopped = Arc::clone(&self.stopped);
        let child = Arc::clone(&self.child);
        Arc::new(move || {
            stopped.store(true, Ordering::SeqCst);
            // A child that cannot be signalled has exited: it is ours, held by its pidfd.
            _ = child.kill();
        })
    }
}

impl Lines {
    /// Waits until the child has written something or its output is at its end. Takes nothing from the
    /// entries.
    fn wait_for_output(&mut self) -> Result<()> {
        loop {
            match self.lines.fill_buf() {
                Ok(_) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::os("read from `journalctl`", e)),
            }
        }
    }

    /// The output is at its end: it was stopped, or `journalctl` ended `Ok`, or failed with what it
    /// said.
    fn finish(&mut self) -> Result<Option<Entry>> {
        let status = self.child.wait().map_err(|e| Error::spawn(self.command.clone(), e))?;
        if self.stopped.load(Ordering::SeqCst) {
            return Ok(None);
        }
        if status.success() {
            if self.follows {
                return Err(Error::os(
                    "follow the journal",
                    std::io::Error::other(format!("`{}` ended on its own", self.command)),
                ));
            }
            return Ok(None);
        }
        let mut said = Vec::new();
        // The child has exited, so what it wrote is whole.
        let read = self.stderr.rewind().and_then(|()| self.stderr.read_to_end(&mut said));
        if let Err(e) = read {
            return Err(Error::Both {
                first: Box::new(Error::command(self.command.clone(), status, b"")),
                then: Box::new(Error::os("read `journalctl`'s diagnostics", e)),
            });
        }
        Err(Error::command(self.command.clone(), status, &said))
    }
}
