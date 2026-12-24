//! A test journal: entries stated newest first, followers that deliver what they are given and then
//! wait to be stopped, and a record of what was asked.
//!
//! What is scripted is delivered whatever the query matched, except an entry made [`Fake::unindexed`]
//! under a field, as journald leaves a stored-twice entry across a file rotation.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

use super::{Cursor, Entries, Entry, Follower, Journal, Match, RotationCheck, Scope, Stop};
use crate::backend::bounded::Reservation;
use crate::error::{Error, Result};
use crate::manager::budget::Deadline;

/// The calls of a journal and of whatever else a test records into it, in the order they happened.
pub(in crate::backend::systemd::manager) type Log = Arc<Mutex<Vec<String>>>;

#[derive(Default)]
struct State {
    asked: Vec<Vec<String>>,
    read: usize,
    /// One per `follow`, consumed in order: `Err` where it does not start.
    follows: VecDeque<Result<Script>>,
    /// One per `read_after`, consumed in order.
    after: VecDeque<Script>,
    followed: Vec<(Vec<String>, Option<String>)>,
    read_after: Vec<(Vec<String>, Option<String>)>,
    /// The scope of every `follow` and `read_after`, in the order they were asked.
    scopes: Vec<(&'static str, Scope)>,
    /// The check of every `follow`, in the order they were asked.
    checks: Vec<RotationCheck>,
    /// The deadline of every `follow` and `read_after`, in the order they were asked.
    deadlines: Vec<Deadline>,
    syncs: usize,
    stops: usize,
    /// The cursor `tail` answers, and how many times it was asked.
    tail: Option<String>,
    tails: usize,
    unindexed: Vec<Unindexed>,
}

/// The entry at `cursor` is in no query that matches on `field`.
struct Unindexed {
    cursor: String,
    field: String,
    /// An entry at `cursor` has passed through a query, delivered or withheld.
    met: bool,
}

/// What one query delivers.
#[derive(Default)]
struct Script {
    entries: Vec<Entry>,
    then: Then,
}

/// What a follower or a read does once it has delivered its entries.
#[derive(Clone, Copy, Default)]
enum Then {
    /// It waits to be stopped.
    Waits,
    /// It ends by itself.
    #[default]
    Ends,
    /// It fails with this error.
    Fails(fn() -> Error),
}

/// Clones share one record, so a test keeps a handle after giving one away.
#[derive(Clone)]
pub(in crate::backend::systemd::manager) struct Fake {
    entries: Vec<Entry>,
    /// Every follow and read fails, before any entry; `tail` still answers.
    unreadable: bool,
    /// `tail` fails.
    tail_fails: bool,
    /// A `newest_first` fails after the entries, and every `read_after` before any.
    then_fails: bool,
    sync_fails: bool,
    state: Arc<Mutex<State>>,
    log: Log,
}

impl Fake {
    pub(in crate::backend::systemd::manager) fn new(entries: Vec<Entry>) -> Fake {
        Fake {
            entries,
            unreadable: false,
            tail_fails: false,
            then_fails: false,
            sync_fails: false,
            state: Arc::default(),
            log: Log::default(),
        }
    }

    /// A journal no query can read (`sync` still works).
    pub(in crate::backend::systemd::manager) fn unreadable() -> Fake {
        Fake {
            unreadable: true,
            ..Fake::new(Vec::new())
        }
    }

    /// A journal whose `tail` fails.
    pub(in crate::backend::systemd::manager) fn tail_fails(mut self) -> Fake {
        self.tail_fails = true;
        self
    }

    /// A journal whose `newest_first` fails once it has given every entry, and whose `read_after` fails
    /// before any ([`Fake::then_reads_then_fails`] is one that fails after some).
    pub(in crate::backend::systemd::manager) fn then_fails(mut self) -> Fake {
        self.then_fails = true;
        self
    }

    /// A journal whose `sync` fails.
    pub(in crate::backend::systemd::manager) fn sync_fails(mut self) -> Fake {
        self.sync_fails = true;
        self
    }

    /// Records `sync`, `follow` and `read_after` into `log`, which a test shares with what else it
    /// orders them against.
    pub(in crate::backend::systemd::manager) fn logging(mut self, log: &Log) -> Fake {
        self.log = Arc::clone(log);
        self
    }

    /// The next `follow` delivers `entries` and then waits to be stopped.
    pub(in crate::backend::systemd::manager) fn follows(self, entries: Vec<Entry>) -> Fake {
        self.script(Ok(Script {
            entries,
            then: Then::Waits,
        }))
    }

    /// The next `follow` delivers `entries` and then ends by itself.
    pub(in crate::backend::systemd::manager) fn follows_then_ends(self, entries: Vec<Entry>) -> Fake {
        self.script(Ok(Script {
            entries,
            then: Then::Ends,
        }))
    }

    /// The next `follow` delivers `entries` and then fails.
    pub(in crate::backend::systemd::manager) fn follows_then_fails(self, entries: Vec<Entry>) -> Fake {
        self.script(Ok(Script {
            entries,
            then: Then::Fails(Fake::unfollowed),
        }))
    }

    /// The next `follow` does not start.
    pub(in crate::backend::systemd::manager) fn follow_fails(self) -> Fake {
        self.script(Err(Fake::unfollowed()))
    }

    /// The entry at `cursor` is in no query that matches on `field`.
    pub(in crate::backend::systemd::manager) fn unindexed(self, cursor: &str, field: &str) -> Fake {
        self.state.lock().unwrap().unindexed.push(Unindexed {
            cursor: cursor.to_string(),
            field: field.to_string(),
            met: false,
        });
        self
    }

    /// Panics unless the cursor of every [`Fake::unindexed`] named a scripted entry that a query
    /// went through. Whether the field withheld it is not asked: the code under test may issue no
    /// query on that field, which is the point of such a test.
    pub(in crate::backend::systemd::manager) fn assert_spent(&self) {
        let state = self.state.lock().unwrap();
        let unmet: Vec<&str> = state
            .unindexed
            .iter()
            .filter(|u| !u.met)
            .map(|u| u.cursor.as_str())
            .collect();
        assert!(unmet.is_empty(), "unindexed cursors that met no entry: {unmet:?}");
    }

    fn script(self, script: Result<Script>) -> Fake {
        self.state.lock().unwrap().follows.push_back(script);
        self
    }

    /// The next `read_after` answers `entries`.
    pub(in crate::backend::systemd::manager) fn then_reads(self, entries: Vec<Entry>) -> Fake {
        self.read_script(Script {
            entries,
            then: Then::Ends,
        })
    }

    /// The next `read_after` delivers `entries` and then fails.
    pub(in crate::backend::systemd::manager) fn then_reads_then_fails(self, entries: Vec<Entry>) -> Fake {
        self.read_script(Script {
            entries,
            then: Then::Fails(Fake::failed),
        })
    }

    fn read_script(self, script: Script) -> Fake {
        self.state.lock().unwrap().after.push_back(script);
        self
    }

    /// The matches of every `newest_first` so far, as `journalctl` takes them.
    pub(in crate::backend::systemd::manager) fn asked(&self) -> Vec<Vec<String>> {
        self.state.lock().unwrap().asked.clone()
    }

    /// How many entries the queries have given.
    pub(in crate::backend::systemd::manager) fn read(&self) -> usize {
        self.state.lock().unwrap().read
    }

    /// The matches and the cursor of every `follow` so far.
    pub(in crate::backend::systemd::manager) fn followed(&self) -> Vec<(Vec<String>, Option<String>)> {
        self.state.lock().unwrap().followed.clone()
    }

    /// The matches and the cursor of every `read_after` so far.
    pub(in crate::backend::systemd::manager) fn read_after_calls(&self) -> Vec<(Vec<String>, Option<String>)> {
        self.state.lock().unwrap().read_after.clone()
    }

    /// The scope of every `follow` and `read_after` so far, in order, each with its name.
    pub(in crate::backend::systemd::manager) fn scopes(&self) -> Vec<(&'static str, Scope)> {
        self.state.lock().unwrap().scopes.clone()
    }

    /// The check of every `follow` so far.
    pub(in crate::backend::systemd::manager) fn checks(&self) -> Vec<RotationCheck> {
        self.state.lock().unwrap().checks.clone()
    }

    /// The deadline of every `follow` and `read_after` so far, in order.
    pub(in crate::backend::systemd::manager) fn deadlines(&self) -> Vec<Deadline> {
        self.state.lock().unwrap().deadlines.clone()
    }

    pub(in crate::backend::systemd::manager) fn syncs(&self) -> usize {
        self.state.lock().unwrap().syncs
    }

    /// The cursor `tail` answers (the journal has none before this).
    pub(in crate::backend::systemd::manager) fn ends_at(self, cursor: &str) -> Fake {
        self.state.lock().unwrap().tail = Some(cursor.to_string());
        self
    }

    /// How many times `tail` was asked.
    pub(in crate::backend::systemd::manager) fn tails(&self) -> usize {
        self.state.lock().unwrap().tails
    }

    /// How many followers have been stopped.
    pub(in crate::backend::systemd::manager) fn stops(&self) -> usize {
        self.state.lock().unwrap().stops
    }

    fn arguments(matches: &[Match]) -> Vec<String> {
        matches.iter().map(Match::argument).collect()
    }

    /// What of `entries` a query that asked for `matches` sees.
    fn seen(&self, entries: Vec<Entry>, matches: &[Match]) -> Vec<Entry> {
        let mut state = self.state.lock().unwrap();
        entries
            .into_iter()
            .filter(|entry| {
                let cursor = entry.get("__CURSOR");
                let mut seen = true;
                for u in &mut state.unindexed {
                    if Some(u.cursor.as_str()) == cursor {
                        u.met = true;
                        seen &= !matches.iter().any(|m| m.is(&u.field));
                    }
                }
                seen
            })
            .collect()
    }

    /// `script`, as a query that asked for `matches` is given it.
    fn live(&self, script: Script, matches: &[Match]) -> Live {
        Live {
            queue: Arc::new(Queue {
                state: Mutex::new((self.seen(script.entries, matches).into(), false)),
                wake: Condvar::new(),
                then: script.then,
            }),
            journal: Arc::clone(&self.state),
        }
    }

    fn failed() -> Error {
        Error::os("read the journal", std::io::Error::other("it failed"))
    }

    fn unread() -> Error {
        Error::os("read the journal", std::io::Error::other("no journal"))
    }

    fn unfollowed() -> Error {
        Error::os("follow the journal", std::io::Error::other("no follower"))
    }

    /// What the real journal draws for each follower and read: a temp file, so that a caller that
    /// counted too few trips the reservation's assertion in every test that drives it.
    fn draw(draws: &mut Reservation) -> Result<()> {
        draws
            .file()
            .map(drop)
            .map_err(|e| Error::os("make a file for `journalctl`'s diagnostics", e))
    }

    fn record(&self, what: String) {
        self.log.lock().unwrap().push(what);
    }
}

impl Journal for Fake {
    fn newest_first(&self, matches: &[Match]) -> Result<Box<dyn Entries>> {
        self.state.lock().unwrap().asked.push(Fake::arguments(matches));
        if self.unreadable {
            return Err(Fake::unread());
        }
        let script = Script {
            entries: self.entries.clone(),
            then: if self.then_fails {
                Then::Fails(Fake::failed)
            } else {
                Then::Ends
            },
        };
        Ok(Box::new(self.live(script, matches)))
    }

    fn follow(
        &self,
        scope: Scope,
        matches: &[Match],
        after: Option<&Cursor>,
        check: RotationCheck,
        deadline: Deadline,
        draws: &mut Reservation,
    ) -> Result<Box<dyn Follower>> {
        Fake::draw(draws)?;
        {
            let mut state = self.state.lock().unwrap();
            state.scopes.push(("follow", scope));
            state.checks.push(check);
            state.deadlines.push(deadline);
        }
        self.record(format!("follow {}", Fake::arguments(matches).join(" ")));
        let script = {
            let mut state = self.state.lock().unwrap();
            state.followed.push((
                Fake::arguments(matches),
                after.map(|cursor| cursor.as_str().to_string()),
            ));
            state.follows.pop_front()
        };
        if self.unreadable {
            return Err(Fake::unread());
        }
        let script = script.expect("an unscripted `follow`")?;
        Ok(Box::new(self.live(script, matches)))
    }

    fn read_after(
        &self,
        scope: Scope,
        matches: &[Match],
        cursor: Option<&Cursor>,
        deadline: Deadline,
        draws: &mut Reservation,
    ) -> Result<Box<dyn Entries>> {
        Fake::draw(draws)?;
        {
            let mut state = self.state.lock().unwrap();
            state.scopes.push(("read_after", scope));
            state.deadlines.push(deadline);
        }
        self.record("read_after".to_string());
        self.state.lock().unwrap().read_after.push((
            Fake::arguments(matches),
            cursor.map(|cursor| cursor.as_str().to_string()),
        ));
        if self.unreadable {
            return Err(Fake::unread());
        }
        if self.then_fails {
            return Err(Fake::failed());
        }
        let script = self.state.lock().unwrap().after.pop_front().unwrap_or_default();
        Ok(Box::new(self.live(script, matches)))
    }

    fn tail(&self, matches: &[Match], _deadline: Deadline) -> Result<Option<Cursor>> {
        self.record(
            ["tail".to_string()]
                .into_iter()
                .chain(Fake::arguments(matches))
                .collect::<Vec<_>>()
                .join(" "),
        );
        let mut state = self.state.lock().unwrap();
        state.tails += 1;
        if self.tail_fails {
            return Err(Fake::unread());
        }
        Ok(state.tail.as_deref().map(Cursor::of))
    }

    fn sync(&self, _deadline: Deadline) -> Result<()> {
        self.record("sync".to_string());
        self.state.lock().unwrap().syncs += 1;
        if self.sync_fails {
            return Err(Error::os("sync the journal", std::io::Error::other("it failed")));
        }
        Ok(())
    }
}

/// The entries a follower or a read has yet to deliver, and whether it was stopped.
struct Queue {
    state: Mutex<(VecDeque<Entry>, bool)>,
    wake: Condvar,
    then: Then,
}

struct Live {
    queue: Arc<Queue>,
    journal: Arc<Mutex<State>>,
}

impl Entries for Live {
    fn next(&mut self) -> Result<Option<Entry>> {
        let mut state = self.queue.state.lock().unwrap();
        loop {
            if let Some(entry) = state.0.pop_front() {
                self.journal.lock().unwrap().read += 1;
                return Ok(Some(entry));
            }
            match self.queue.then {
                Then::Fails(error) => return Err(error()),
                Then::Ends => return Ok(None),
                Then::Waits if state.1 => return Ok(None),
                Then::Waits => state = self.queue.wake.wait(state).unwrap(),
            }
        }
    }
}

impl Follower for Live {
    fn stop(&self) -> Stop {
        let queue = Arc::clone(&self.queue);
        let journal = Arc::clone(&self.journal);
        Arc::new(move || {
            queue.state.lock().unwrap().1 = true;
            queue.wake.notify_all();
            journal.lock().unwrap().stops += 1;
        })
    }
}
