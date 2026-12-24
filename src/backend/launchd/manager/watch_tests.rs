//! The watch over real child processes, each held alive by an open stdin until the test lets it go.
//! Nothing here needs root, launchd or a file outside the process.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::Duration;

use super::super::interrupts::interrupts_tests::{Blocking, Receiver, StandIn, ignore, mark_thread, send_to_process};
use super::*;

/// A child that exits `code` once its stdin closes: alive, and so watchable, until the test says. The
/// stop tests use it as the run a task's job has.
pub(in crate::backend::launchd::manager) struct Held {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl Held {
    pub(in crate::backend::launchd::manager) fn new(code: i32) -> Held {
        Held::running(&format!("read _; exit {code}"))
    }

    /// A child that ends itself with `signal` once its stdin closes.
    pub(in crate::backend::launchd::manager) fn signalled(signal: i32) -> Held {
        Held::running(&format!("read _; kill -{signal} $$"))
    }

    /// A child that, once its stdin closes, execs a program that exits `code`.
    pub(in crate::backend::launchd::manager) fn execing(code: i32) -> Held {
        Held::running(&format!("read _; exec /bin/sh -c 'exit {code}'"))
    }

    /// The child, stopped as a held launch is: its state reads stopped from when this returns until it is
    /// continued (`finish` continues it).
    pub(in crate::backend::launchd::manager) fn stopped(self) -> Held {
        let pid = self.child.id() as libc::pid_t;
        // SAFETY: `pid` is this process's own live child; `kill` and `waitpid` take plain integers and
        // `waitpid` a valid place for the status.
        unsafe {
            assert_eq!(libc::kill(pid, libc::SIGSTOP), 0, "stop the child");
            let mut status = 0;
            assert_eq!(
                libc::waitpid(pid, &mut status, libc::WUNTRACED),
                pid,
                "wait for the stop"
            );
            assert!(libc::WIFSTOPPED(status), "the child stopped");
        }
        self
    }

    /// Answers the child's first `read` with a line and leaves its stdin open: a script that reads again
    /// (a program it execs) goes on blocking until `release`.
    pub(in crate::backend::launchd::manager) fn advance(&mut self) {
        let stdin = self.stdin.as_mut().expect("the child's stdin is open");
        stdin.write_all(b"\n").expect("write a line to the child");
        stdin.flush().expect("flush the child's stdin");
    }

    /// Closes the child's stdin, so that it goes on and ends, and returns without waiting for it.
    pub(in crate::backend::launchd::manager) fn release(&mut self) {
        drop(self.stdin.take());
    }

    /// [`Self::release`], then waits for the child to have exited and leaves it unreaped: a zombie, until
    /// `finish` or the drop reaps it.
    pub(in crate::backend::launchd::manager) fn exit_unreaped(&mut self) {
        self.release();
        // SAFETY: an all-zero `siginfo_t` is a valid place for `waitid` to fill, and the pid is this
        // process's own child. `WNOWAIT` leaves the child waitable.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let waited = libc::waitid(
                libc::P_PID,
                self.child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            );
            assert_eq!(waited, 0, "wait for the child to exit");
        }
    }

    /// A child that runs [`xpcproxy_in`]`(dir)`, as the process of a launch runs launchd's until it execs, with
    /// the one argument `argument`, which for a launch is its job's label. It is a copy of `/bin/bash` that runs
    /// `script`, from a file of the argument's name in `dir`, which must outlive it. Not `/bin/sh`, which on macOS
    /// is a stub that execs the selected shell, so the process would stop being `xpcproxy` at once. The copy is
    /// signed again: macOS kills one that has the signature of the system's.
    pub(in crate::backend::launchd::manager) fn at_xpcproxy(dir: &Path, argument: &str, script: &str) -> Held {
        let copy = xpcproxy_in(dir);
        std::fs::copy("/bin/bash", &copy).expect("copy /bin/bash");
        let signed = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&copy)
            .output()
            .expect("run codesign");
        assert!(signed.status.success(), "sign the copy: {signed:?}");
        std::fs::write(dir.join(argument), format!("echo up; {script}")).expect("write the script");
        Held::spawned(Command::new(&copy).arg0("xpcproxy").arg(argument).current_dir(dir))
    }

    /// A child that ignores SIGTERM, as a run that does not answer it: it ends of SIGKILL, or of its stdin
    /// closing.
    pub(in crate::backend::launchd::manager) fn ignoring_sigterm() -> Held {
        Held::spawned(Command::new("/bin/sh").args(["-c", "trap '' TERM; echo up; read _; exit 0"]))
    }

    fn running(script: &str) -> Held {
        Held::spawned(Command::new("/bin/sh").args(["-c", &format!("echo up; {script}")]))
    }

    /// Spawns `command`, whose script says `up` first, and returns once it has: the exec that started the
    /// child is then over. Without this its event can reach a registration made right after the spawn
    /// returns (seen on macOS CI), and a test that waits for the child's own exec would race it.
    fn spawned(command: &mut Command) -> Held {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn the child");
        let mut said = String::new();
        BufReader::new(child.stdout.take().expect("the child's stdout"))
            .read_line(&mut said)
            .expect("read the child's first line");
        assert_eq!(said, "up\n", "the child's first line");
        let stdin = child.stdin.take();
        Held { child, stdin }
    }

    pub(in crate::backend::launchd::manager) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Continues the child (a no-op for one that is not stopped), lets it go and reaps it, so its exit has
    /// happened (and its event been queued) when this returns. Its exit code.
    pub(in crate::backend::launchd::manager) fn finish(&mut self) -> Option<i32> {
        self.reap().code()
    }

    /// [`Self::finish`], with the whole status: a signal that ended the child is in it.
    pub(in crate::backend::launchd::manager) fn reap(&mut self) -> std::process::ExitStatus {
        if self.stdin.take().is_some() {
            // SAFETY: `kill` takes plain integers; the child is this process's own and not yet reaped, as
            // its stdin is still held.
            unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGCONT) };
        }
        self.child.wait().expect("wait for the child")
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        drop(self.stdin.take());
        // Cleanup never panics: a child that is gone already is what is wanted.
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

/// The program of [`Held::at_xpcproxy`] in `dir`, as the kernel names it: with no symlink in it.
pub(in crate::backend::launchd::manager) fn xpcproxy_in(dir: &Path) -> PathBuf {
    dir.canonicalize().expect("the directory").join("xpcproxy")
}

/// How long a test waits for an exit event that is due before it calls the event lost: the failure bound
/// of an external event, surfaced as a test failure. A passing test never waits for it.
fn failure_bound() -> Deadline {
    Budget::Bounded(Duration::from_secs(60)).start()
}

fn watch() -> Watch {
    Watch::new().expect("a kqueue")
}

/// `pid` registered on `watch`, which must be alive.
fn registered(watch: &Watch, pid: u32) -> Registered {
    match watch.add(pid).expect("add") {
        Added::Watching(registered) => registered,
        Added::Gone => panic!("process {pid} is gone, and it was held alive"),
    }
}

/// The `wait(2)` status of the exit `registered` waits for, which must have one; `None` iff `deadline`
/// expired first.
fn status_of(registered: Registered, deadline: Deadline) -> Option<i32> {
    registered
        .wait(deadline)
        .expect("wait")
        .map(|exited| exited.status.expect("a status"))
}

/// What ends the wait of `registered` for its first exec, under no bound.
fn first_exec(registered: &Registered) -> Woke {
    registered
        .first_exec(Budget::Unbounded.start())
        .expect("first_exec")
        .expect("a wait under no bound never expires")
}

/// How many events `queue` holds now, which it gives up: a poll that blocks for none.
fn poll(queue: &Kqueue) -> usize {
    let now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    queue.kevent(&[], &mut [blank(); 8], Some(now)).expect("poll the queue")
}

/// [`poll`] of the queue `registered` is on.
pub(in crate::backend::launchd::manager) fn pending(registered: &Registered) -> usize {
    poll(&registered.shared.queue)
}

/// A child that exits while nobody is waiting still has its status reported: the event is held by the
/// queue from the moment of the registration, which is made while the child lives.
#[skuld::test]
fn watch_reports_a_childs_exit_status_after_it_ended_quickly() {
    let watch = watch();
    let mut child = Held::new(3);
    let registered = registered(&watch, child.pid());

    assert_eq!(child.finish(), Some(3));

    assert_eq!(status_of(registered, failure_bound()), Some(3 << 8));
}

#[skuld::test]
fn one_kqueue_serves_two_pids_in_turn() {
    let watch = watch();
    for code in [3, 5] {
        let mut child = Held::new(code);
        let registered = registered(&watch, child.pid());
        child.finish();
        assert_eq!(status_of(registered, failure_bound()), Some(code << 8));
    }
}

/// A signalled process reports the signal in the status.
#[skuld::test]
fn a_killed_child_reports_its_signal() {
    let watch = watch();
    let mut child = Held::new(0);
    let registered = registered(&watch, child.pid());
    child.child.kill().expect("kill the child");
    child.child.wait().expect("reap it");

    let status = status_of(registered, failure_bound()).expect("an exit");

    assert_eq!(
        crate::backend::launchd::state::exit_of(status),
        crate::manager::Exit::Signal(9)
    );
}

/// An exit the kernel reported without a status is an exit: the wait answers it, with no status.
#[skuld::test]
fn an_exit_without_a_status_is_answered_with_none() {
    let _unreported = test_hook::statuses(0);
    let watch = watch();
    let mut child = Held::new(0);
    let registered = registered(&watch, child.pid());
    child.finish();

    let exited = registered.wait(failure_bound()).expect("wait").expect("an exit");

    assert_eq!(exited.status, None);
}

#[skuld::test]
fn a_gone_pid_is_gone() {
    let mut child = Command::new("/usr/bin/true").spawn().expect("spawn true");
    let pid = child.id();
    child.wait().expect("reap it");

    assert!(matches!(watch().add(pid).expect("add"), Added::Gone));
}

#[skuld::test]
fn wait_with_an_expired_deadline_is_none() {
    let watch = watch();
    let child = Held::new(0);
    let registered = registered(&watch, child.pid());

    assert_eq!(status_of(registered, Budget::Immediate.start()), None);
}

/// An exit that is already queued is reported past a deadline that has expired, as a poll.
#[skuld::test]
fn an_exit_already_queued_is_reported_under_an_expired_deadline() {
    let watch = watch();
    let mut child = Held::new(2);
    let registered = registered(&watch, child.pid());
    child.finish();

    assert_eq!(status_of(registered, Budget::Immediate.start()), Some(2 << 8));
}

#[skuld::test]
fn a_watch_that_cannot_be_made_is_an_error() {
    let _none = test_hook::queues(0);

    let e = Watch::new().err().expect("no kqueue may be made");

    assert!(e.to_string().contains("kqueue"), "{e}");
}

// A registration that is not waited on ================================================================================

/// A registration dropped after its pid exited, with the exit never read, leaves no event: a later
/// registration of a reused pid number would otherwise be handed this process's exit.
#[skuld::test]
fn a_registration_dropped_after_its_pid_exited_leaves_nothing_queued() {
    let watch = watch();
    let mut child = Held::new(4);
    let registration = registered(&watch, child.pid());
    child.finish();

    drop(registration);

    assert_eq!(
        poll(&watch.shared.queue),
        0,
        "the dropped registration took its event with it"
    );
}

/// A registration dropped while its pid is alive is deleted: the exit that follows is no event.
#[skuld::test]
fn a_registration_dropped_before_its_pid_exits_queues_nothing_when_it_does() {
    let watch = watch();
    let mut child = Held::new(0);
    let registration = registered(&watch, child.pid());
    drop(registration);

    child.finish();

    assert_eq!(poll(&watch.shared.queue), 0);
}

/// A registration's drop removes only its own pid's events: another registration's exit, read while
/// draining, is kept for it, and its wait still reports that exit.
#[skuld::test]
fn dropping_a_registration_keeps_a_siblings_exit_for_it() {
    let watch = watch();
    let (mut first, mut second) = (Held::new(3), Held::new(5));
    let dropped = registered(&watch, first.pid());
    let sibling = registered(&watch, second.pid());
    first.finish();
    second.finish();

    drop(dropped);

    assert_eq!(poll(&watch.shared.queue), 0, "the drain read everything the queue held");
    assert_eq!(status_of(sibling, failure_bound()), Some(5 << 8));
}

/// A wait for one pid takes that pid's exit and keeps another's, which was read first, for its own wait.
#[skuld::test]
fn a_wait_keeps_the_exits_it_reads_for_other_pids() {
    let watch = watch();
    let (mut first, mut second) = (Held::new(3), Held::new(5));
    let one = registered(&watch, first.pid());
    let other = registered(&watch, second.pid());
    first.finish();
    second.finish();

    assert_eq!(status_of(other, failure_bound()), Some(5 << 8));
    assert_eq!(status_of(one, failure_bound()), Some(3 << 8));
}

/// What deleting a registration answers, measured: where its event fired and was not read, it is still
/// registered (and its event goes with it); where the event was read, a registration of an exit is
/// gone (`ENOENT`). `Drop` does not depend on either.
#[skuld::test]
fn deleting_a_registration_whose_exit_fired_answers_as_measured() {
    let watch = watch();

    let mut unread = Held::new(0);
    let registration = registered(&watch, unread.pid());
    unread.finish();
    let answer = registration.delete();
    assert_eq!(answer, Ok(()), "a fired knote whose event is unread");
    assert_eq!(pending(&registration), 0, "its event goes with it");

    let mut read = Held::new(0);
    let registration = registered(&watch, read.pid());
    read.finish();
    assert_eq!(pending(&registration), 1, "the event, read");
    let answer = registration.delete();
    assert_eq!(answer, Err(Errno::ENOENT), "a fired knote whose event was read");
}

// A launch's registration =============================================================================================

/// An interruptible watch, which holds the window an interrupt is recorded in. The stand-in takes the
/// signals that are re-raised when the window closes, and the turn that keeps another test's dispositions
/// out of this.
fn interruptible() -> (StandIn, Watch) {
    let stand_in = StandIn::install();
    let watch = Watch::new_interruptible(&Deferred::begin().expect("begin the window")).expect("a kqueue");
    (stand_in, watch)
}

/// `pid` registered as a launch, which must be alive.
pub(in crate::backend::launchd::manager) fn launched(watch: &Watch, pid: u32) -> Registered {
    match watch.add_launch(pid).expect("add_launch") {
        Added::Watching(registered) => registered,
        Added::Gone => panic!("process {pid} is gone, and it was held alive"),
    }
}

fn raise_interrupt() {
    // SAFETY: `raise` takes a valid signal number, and the window's handler is in place.
    assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0, "raise SIGINT");
}

/// The first exec of a launch's pid is reported, and its exit is kept for the wait that follows: exec and
/// exit both happened before anything asked.
#[skuld::test]
fn a_launch_reports_its_first_exec_and_keeps_its_exit() {
    let (_stand_in, watch) = interruptible();
    let mut child = Held::execing(3);
    let registered = launched(&watch, child.pid());
    child.finish();

    assert!(matches!(first_exec(&registered), Woke::Exec));

    assert!(
        matches!(registered.exit().expect("exit"), Woke::Exited(Some(status)) if status == 3 << 8),
        "the exit was kept"
    );
}

#[skuld::test]
fn a_wait_for_an_exec_that_does_not_come_ends_at_its_deadline() {
    let watch = watch();
    let child = Held::new(0);
    let registered = launched(&watch, child.pid());

    let woke = registered.first_exec(Budget::Immediate.start()).expect("first_exec");

    assert!(woke.is_none());
}

/// A launch that exits without an exec is reported as its exit.
#[skuld::test]
fn a_launch_that_exits_without_an_exec_is_its_exit() {
    let (_stand_in, watch) = interruptible();
    let mut child = Held::new(2);
    let registered = launched(&watch, child.pid());
    child.finish();

    assert!(matches!(first_exec(&registered), Woke::Exited(Some(status)) if status == 2 << 8));
}

/// A registration made for a launch is still a registration of one pid, deleted on drop: the exec and the
/// exit that follow queue nothing.
#[skuld::test]
fn a_launch_registration_dropped_early_queues_nothing() {
    let (_stand_in, watch) = interruptible();
    let mut child = Held::execing(0);
    drop(launched(&watch, child.pid()));

    child.finish();

    assert_eq!(poll(&watch.shared.queue), 0);
}

/// An interrupt recorded before the wait is seen before it blocks, whatever the pid does: neither wait
/// returns the pid's state, and the pid is still alive.
#[skuld::test]
fn an_interrupt_recorded_before_a_wait_ends_it_before_it_blocks() {
    let (_stand_in, watch) = interruptible();
    let child = Held::new(0);
    let registered = launched(&watch, child.pid());
    raise_interrupt();

    assert!(matches!(first_exec(&registered), Woke::Interrupted(_)));
    assert!(matches!(registered.exit().expect("exit"), Woke::Interrupted(_)));
}

/// An interrupt wins over an exec or an exit that another read kept: a wait that reports the pid's state
/// while an interrupt is known would have `run` resume or follow a launch after it. The poll reads and keeps
/// the exec and the exit before the interrupt is recorded, so both are waiting when the wait begins.
#[skuld::test]
fn an_interrupt_wins_over_an_exec_and_an_exit_that_were_kept() {
    let (_stand_in, watch) = interruptible();
    let mut child = Held::execing(3);
    let registered = launched(&watch, child.pid());
    child.finish();
    assert!(
        registered.exit_kept().expect("poll").is_some(),
        "the exec and the exit are kept"
    );
    raise_interrupt();

    assert!(matches!(first_exec(&registered), Woke::Interrupted(_)));
    assert!(matches!(registered.exit().expect("exit"), Woke::Interrupted(_)));
}

/// An interrupt that arrives while the wait blocks wakes it. A second process sends SIGINT to this one
/// once its stdin closes, which a thread does as the wait begins: whether the signal lands before the wait
/// blocks (recorded) or after (the pipe's wake), the wait ends.
#[skuld::test]
fn an_interrupt_during_a_wait_wakes_it() {
    let (_stand_in, watch) = interruptible();
    let child = Held::new(0);
    let registered = launched(&watch, child.pid());
    let mut sender = Held::running("read _; kill -INT $PPID");
    let sending = std::thread::spawn(move || sender.finish());

    let woke = registered.exit().expect("exit");

    assert!(matches!(woke, Woke::Interrupted(_)));
    sending.join().expect("the sender's thread");
}

/// A signal the opening thread blocks is the window's all the same: the handler is a process-wide one, and a
/// signal sent to the process goes to a thread that does not block it. Sent to such a thread, it is recorded
/// there and ends the wait of this one. (The receiver is made before anything is blocked, as a thread
/// inherits its starter's mask.)
#[skuld::test]
fn a_signal_blocked_on_the_opening_thread_but_delivered_to_another_ends_a_wait_as_interrupted() {
    let receiver = Receiver::start();
    let stand_in = StandIn::install();
    let blocking = Blocking::signal(libc::SIGTERM);
    let window = Deferred::begin().expect("begin the window");
    let watch = Watch::new_interruptible(&window).expect("a kqueue");
    let child = Held::new(0);
    let registered = launched(&watch, child.pid());

    receiver.send(libc::SIGTERM);
    let woke = registered.exit().expect("exit");

    let Woke::Interrupted(interrupts) = woke else {
        panic!("the wait ended by the child's exit, which is alive");
    };
    assert_eq!(interrupts.to_string(), "SIGTERM");
    assert_eq!(stand_in.seen(), 0, "held back, not delivered to the earlier handler");

    // The last holder is dropped while this thread still blocks the signal, so that the window closes on a
    // thread that cannot take it. With a plain `raise` the signal would stay pending here until the block
    // lifts, and be delivered to this thread then, which is marked.
    let _marked = mark_thread();
    drop(watch);
    drop(window);
    drop(blocking);
    // Sent to the process, it is delivered to another thread, asynchronously, so it is awaited, under no
    // bound; one held pending here was delivered as the block lifted, and is counted already.
    while stand_in.seen() == 0 {
        std::thread::yield_now();
    }
    assert!(stand_in.saw(libc::SIGTERM), "re-raised to the earlier handler");
    assert!(
        !stand_in.ran_on_marked(),
        "the signal was held by the thread that closed the window"
    );
}

/// A signal that was ignored before the window is none of its interrupts: its handler never runs, so it
/// neither wakes the wait nor ends it. The wait ends with the child's exit, with the signal sent to the
/// process while it blocks or before.
#[skuld::test]
fn an_ignored_signal_neither_wakes_nor_interrupts_a_wait() {
    let stand_in = StandIn::install();
    ignore(libc::SIGHUP);
    let window = Deferred::begin().expect("begin the window");
    let watch = Watch::new_interruptible(&window).expect("a kqueue");
    let mut child = Held::new(0);
    let registered = launched(&watch, child.pid());
    let ending = std::thread::spawn(move || {
        send_to_process(libc::SIGHUP);
        child.finish()
    });

    let woke = registered.exit().expect("exit");

    assert!(matches!(woke, Woke::Exited(Some(0))), "the child's own exit ended it");
    assert_eq!(ending.join().expect("the child's thread"), Some(0));
    assert_eq!(stand_in.seen(), 0);
}

/// Whether `queue` has an event for the wake `fd`: a poll that blocks for none, which takes the event.
fn woken_by(queue: &Kqueue, fd: std::os::fd::RawFd) -> bool {
    let now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    let mut events = [blank(); 8];
    let n = queue.kevent(&[], &mut events, Some(now)).expect("poll the queue");
    events[..n]
        .iter()
        .any(|event| event.filter() == Ok(EventFilter::EVFILT_READ) && event.ident() == fd as usize)
}

/// A recorded interrupt is an event on every queue that has the window's wake registered, the ones made
/// before it and the ones made after: nothing drains the pipe, and each queue has its own event.
#[skuld::test]
fn a_recorded_interrupt_is_an_event_of_every_queue_of_the_window() {
    let _stand_in = StandIn::install();
    let window = Deferred::begin().expect("begin the window");
    let first = Watch::new_interruptible(&window).expect("a first kqueue");
    let second = Watch::new_interruptible(&window).expect("a second kqueue");
    assert!(!woken_by(&first.shared.queue, window.wake()), "nothing recorded yet");

    raise_interrupt();
    let third = Watch::new_interruptible(&window).expect("a third kqueue");

    for (name, watch) in [("first", &first), ("second", &second), ("third", &third)] {
        assert!(woken_by(&watch.shared.queue, window.wake()), "the {name} queue");
    }
}

/// A launch's registration that has left the window does not hold it open: with the watch gone, the
/// signals are the earlier handler's again, though the registration is alive.
#[skuld::test]
fn a_registration_that_left_the_window_does_not_keep_it_open() {
    let (stand_in, watch) = interruptible();
    let child = Held::new(0);
    let registered = launched(&watch, child.pid()).leave_window();

    drop(watch);

    stand_in.assert_back();
    drop(registered);
}

/// A launch's registration holds the window, as its watch does: with the watch dropped, an interrupt is
/// still recorded and not delivered to the earlier handler.
#[skuld::test]
fn a_launch_registration_holds_the_window_of_its_watch() {
    let (stand_in, watch) = interruptible();
    let child = Held::new(0);
    let registered = launched(&watch, child.pid());
    drop(watch);

    raise_interrupt();

    assert_eq!(stand_in.seen(), 0, "held back, not delivered to the earlier handler");
    assert!(matches!(registered.exit().expect("exit"), Woke::Interrupted(_)));
}

/// A watch reads the record of its own window, and a watch that is not interruptible has none.
#[skuld::test]
fn a_watch_reads_the_record_of_its_window() {
    let (_stand_in, watch) = interruptible();
    assert_eq!(watch.recorded(), None);

    raise_interrupt();

    assert_eq!(watch.recorded().expect("recorded").to_string(), "SIGINT");
    assert_eq!(Watch::new().expect("a kqueue").recorded(), None, "no window, no record");
}

/// The exit the poll found is reported with its status, without taking it: a wait after it still reports
/// it, and so does a second poll.
#[skuld::test]
fn exit_kept_reports_an_exit_and_its_status_without_taking_it() {
    let watch = watch();
    let mut child = Held::new(3);
    let registered = registered(&watch, child.pid());

    assert!(registered.exit_kept().expect("poll").is_none());
    child.finish();
    let exit = registered.exit_kept().expect("poll").expect("the exit");
    assert_eq!(exit.status, Some(3 << 8));
    assert!(registered.exit_kept().expect("poll again").is_some(), "not taken");

    assert_eq!(status_of(registered, failure_bound()), Some(3 << 8));
}

/// A poll for the exit keeps the exec it reads for the wait for the exec.
#[skuld::test]
fn a_poll_keeps_the_exec_for_the_wait_for_it() {
    let (_stand_in, watch) = interruptible();
    let mut child = Held::execing(3);
    let registered = launched(&watch, child.pid());
    child.finish();

    assert!(registered.exit_kept().expect("poll").is_some());

    assert!(matches!(first_exec(&registered), Woke::Exec));
}
