//! Pure: nothing here asks SCM. The real one is asked by `tests/scm_integration/managed.rs`.

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SERVICE_MARKED_FOR_DELETE};

use super::*;

const ALL_STATES: [ServiceState; 7] = [
    ServiceState::Stopped,
    ServiceState::StartPending,
    ServiceState::StopPending,
    ServiceState::Running,
    ServiceState::ContinuePending,
    ServiceState::PausePending,
    ServiceState::Paused,
];

#[skuld::test]
fn a_service_that_is_not_marked_stands_and_its_state_is_not_read() {
    let record = Record::of(7, false, |_| panic!("the state was read"));

    assert!(
        matches!(
            record,
            Ok(Record::Standing {
                service: 7,
                marked: false
            })
        ),
        "{record:?}"
    );
}

#[skuld::test]
fn a_marked_service_is_dead_once_it_is_stopped() {
    for state in ALL_STATES {
        let record = Record::of(7, true, |_| Ok(state));

        match state {
            ServiceState::Stopped => assert!(matches!(record, Ok(Record::Dead)), "{record:?}"),
            _ => assert!(
                matches!(
                    record,
                    Ok(Record::Standing {
                        service: 7,
                        marked: true
                    })
                ),
                "{state:?}: {record:?}"
            ),
        }
    }
}

#[skuld::test]
fn a_marked_service_whose_state_cannot_be_read_is_neither_there_nor_gone() {
    let record = Record::of(7, true, |_| Err(Error::blob("unreadable")));

    assert!(matches!(record, Err(Error::Blob { .. })), "{record:?}");
}

/// What [`clear_once_gone`] makes of `looks` that find these in turn, and of `again` that gives these; with how often
/// it said that it waits. An answer not stated fails the test, and so does one not used.
fn waited(looks: Vec<Result<Record<()>>>, again: Vec<bool>) -> (Result<bool>, usize) {
    let (mut looks, mut again) = (looks.into_iter(), again.into_iter());
    let mut said = 0;
    let clear = clear_once_gone(
        "x",
        || looks.next().expect("a stated look"),
        || said += 1,
        || again.next().expect("a stated `again`"),
    );
    assert_eq!((looks.count(), again.count()), (0, 0), "answers that were not used");
    (clear, said)
}

const STANDING: Record<()> = Record::Standing {
    service: (),
    marked: false,
};

#[skuld::test]
fn an_id_with_no_service_is_clear_at_once() {
    let (clear, said) = waited(vec![Ok(Record::Absent)], vec![]);

    assert_eq!((clear.expect("nothing failed"), said), (true, 0));
}

/// The id is read again: what was read before the wait may be old.
#[skuld::test]
fn a_dead_service_is_waited_for_and_then_the_id_is_read_again() {
    let looks = vec![Ok(Record::Dead), Ok(Record::Dead), Ok(Record::Absent)];

    let (clear, said) = waited(looks, vec![true, true]);

    assert_eq!((clear.expect("nothing failed"), said), (false, 1));
}

#[skuld::test]
fn a_dead_service_that_stays_until_the_limit_is_an_error() {
    let (clear, said) = waited(vec![Ok(Record::Dead), Ok(Record::Dead)], vec![true, false]);

    assert!(
        matches!(
            &clear,
            Err(Error::MarkedForDeletion { id, kept_by: RecordHolder::Handle }) if id == "x"
        ),
        "{clear:?}"
    );
    assert_eq!(said, 1);
}

#[skuld::test]
fn a_look_that_fails_ends_the_wait() {
    let failed = || Err(Error::blob("unreadable"));

    let (first, _) = waited(vec![failed()], vec![]);
    let (later, _) = waited(vec![Ok(Record::Dead), failed()], vec![true]);

    assert!(matches!(first, Err(Error::Blob { .. })), "{first:?}");
    assert!(matches!(later, Err(Error::Blob { .. })), "{later:?}");
}

#[skuld::test]
fn a_service_that_stands_is_not_waited_for_but_read_again() {
    let (first, said_first) = waited(vec![Ok(STANDING)], vec![]);
    let (later, said_later) = waited(vec![Ok(Record::Dead), Ok(STANDING)], vec![true]);

    assert_eq!((first.expect("nothing failed"), said_first), (false, 0));
    assert_eq!((later.expect("nothing failed"), said_later), (false, 1));
}

#[skuld::test]
fn the_wait_names_the_old_service_and_ignores_a_closed_stderr() {
    let mut out = Vec::new();

    say_waiting("x", &mut out);
    // No room: every write fails.
    say_waiting("x", &mut [0u8; 0].as_mut_slice());

    assert_eq!(
        String::from_utf8(out).expect("text"),
        "waiting for Windows to finish removing the old service `x`\n"
    );
}

fn refused(code: u32) -> windows_service::Result<u32> {
    Err(windows_service::Error::Winapi(std::io::Error::from_raw_os_error(
        code as i32,
    )))
}

/// What [`create_once_gone`] makes of a create that gives these `answers` in turn, and of `again` that gives these;
/// with how often it said that it waits. An answer not stated fails the test, and so does one not used.
fn created(
    answers: Vec<windows_service::Result<u32>>,
    again: Vec<bool>,
) -> (windows_service::Result<Option<u32>>, usize) {
    let (mut answers, mut again) = (answers.into_iter(), again.into_iter());
    let mut said = 0;
    let made = create_once_gone(
        || answers.next().expect("a stated answer"),
        || said += 1,
        || again.next().expect("a stated `again`"),
    );
    assert_eq!((answers.count(), again.count()), (0, 0), "answers that were not used");
    (made, said)
}

#[skuld::test]
fn a_create_that_succeeds_at_once_waits_for_nothing() {
    let (made, said) = created(vec![Ok(7)], vec![]);

    assert_eq!((made.expect("created"), said), (Some(7), 0));
}

#[skuld::test]
fn a_create_is_tried_again_until_the_old_record_is_gone() {
    let marked = || refused(ERROR_SERVICE_MARKED_FOR_DELETE);

    let (made, said) = created(vec![marked(), marked(), Ok(7)], vec![true, true]);

    assert_eq!((made.expect("created"), said), (Some(7), 1));
}

#[skuld::test]
fn a_create_refused_until_the_limit_makes_nothing() {
    let marked = || refused(ERROR_SERVICE_MARKED_FOR_DELETE);

    let (made, said) = created(vec![marked(), marked()], vec![true, false]);

    assert_eq!((made.expect("the limit is no failure of the create"), said), (None, 1));
}

#[skuld::test]
fn any_other_refusal_of_a_create_ends_it_at_once() {
    let denied = || refused(ERROR_ACCESS_DENIED);
    let is_denied = |made| matches!(made, Err(e) if super::super::is_access_denied(&e));

    let (first, _) = created(vec![denied()], vec![]);
    let (later, _) = created(vec![refused(ERROR_SERVICE_MARKED_FOR_DELETE), denied()], vec![true]);

    assert!(is_denied(first));
    assert!(is_denied(later));
}
