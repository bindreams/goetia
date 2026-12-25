use std::io;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use super::*;
use crate::manager::Budget;

fn std_thread(name: &str, f: Box<dyn FnOnce() + Send>) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name(name.to_string()).spawn(f)
}

#[skuld::test]
fn a_handed_share_is_served_on_the_parked_thread() {
    let (served, seen) = mpsc::channel();
    let (standby, thread) = Standby::with("standby-test", std_thread, move |share: u32| {
        served.send(share).unwrap()
    })
    .expect("a thread");

    standby.hand(7).expect("the thread is parked");
    thread.join().expect("the thread ended cleanly");

    assert_eq!(seen.try_recv(), Ok(7));
}

#[skuld::test]
fn a_standby_dropped_unhanded_ends_its_thread_without_serving() {
    let (served, seen) = mpsc::channel();
    let (standby, thread) = Standby::with("standby-test", std_thread, move |share: u32| {
        served.send(share).unwrap()
    })
    .expect("a thread");

    drop(standby);
    thread.join().expect("the thread ended cleanly");

    assert_eq!(seen.try_recv(), Err(mpsc::TryRecvError::Disconnected));
}

#[skuld::test]
fn a_refused_thread_is_the_makers_error_and_serves_nothing() {
    let refused = Standby::<u32>::with(
        "standby-test",
        |_, _| Err(io::Error::other("no thread")),
        |_| panic!("served"),
    )
    .expect_err("the maker refused");

    assert_eq!(refused.to_string(), "no thread");
}

/// The item is served on a thread of its own, not the caller's, and the call reports success.
#[skuld::test]
fn run_now_serves_the_item_on_a_thread_other_than_the_callers() {
    let (served, seen) = mpsc::channel();
    let caller = thread::current().id();

    Standby::run_now("standby-test", 7, move |item: u32| {
        served.send((item, thread::current().id())).unwrap()
    })
    .expect("a thread was to be had");

    let (item, on) = seen.recv().expect("the item was served");
    assert_eq!(item, 7);
    assert_ne!(on, caller, "the item was served on the caller's thread");
}

/// With no thread to be had the item comes back, unserved: the caller decides what to give up.
#[skuld::test]
fn an_item_is_handed_back_when_no_thread_can_serve_it() {
    let _no_thread = test_hook::threads(0);

    let back = Standby::run_now("standby-test", 7, |_| panic!("no thread was made to run this"));

    assert_eq!(back, Err(7));
}

// within ==============================================================================================================

const WHAT: &str = "the file was read";

/// A read that does not answer, as an open on a network share that is gone, is given up at the deadline. The test ends
/// it.
#[skuld::test]
fn a_read_that_does_not_answer_is_left_at_the_deadline() {
    let (release, held) = mpsc::channel::<()>();
    let deadline = Budget::Bounded(Duration::from_millis(50)).start();

    let ended = within(deadline, WHAT, move || {
        _ = held.recv();
        Ok(())
    });

    assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::TimedOut);
    drop(release);
}

#[skuld::test]
fn a_read_is_not_begun_after_the_deadline() {
    let ended = within(Budget::Immediate.start(), WHAT, || -> io::Result<()> { panic!("read") });

    assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::TimedOut);
}

/// With no bound the caller waits itself, so the read needs no thread.
#[skuld::test]
fn a_read_within_its_time_gives_its_answer() {
    let hour = Budget::Bounded(Duration::from_secs(3600));
    for budget in [hour, Budget::Unbounded] {
        assert_eq!(within(budget.start(), WHAT, || Ok(7)).unwrap(), 7, "{budget:?}");
        let refused = within(budget.start(), WHAT, || {
            Err::<(), _>(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(
            refused.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied,
            "{budget:?}"
        );
    }

    let _none = test_hook::threads(0);
    assert_eq!(within(Budget::Unbounded.start(), WHAT, || Ok(7)).unwrap(), 7);
    let refused = within(hour.start(), WHAT, || Ok(7)).unwrap_err();
    assert!(refused.to_string().contains("no thread may be made"), "{refused}");
}

#[skuld::test]
fn a_read_that_dies_is_an_error() {
    let ended = within(
        Budget::Bounded(Duration::from_secs(3600)).start(),
        WHAT,
        || -> io::Result<()> { std::panic::resume_unwind(Box::new(())) },
    );

    assert!(ended.unwrap_err().to_string().contains("without an answer"));
}
