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
    let stands = stands("x", false, || panic!("the state was read"));

    assert!(stands.expect("a service nothing deleted"));
}

#[skuld::test]
fn a_marked_service_is_gone_once_it_is_stopped_and_refuses_an_install_until_then() {
    for state in ALL_STATES {
        let answer = stands("x", true, || Ok(state));

        match state {
            ServiceState::Stopped => assert!(!answer.expect("a stopped service is no failure")),
            _ => assert!(
                matches!(
                    &answer,
                    Err(Error::MarkedForDeletion { id, kept_by: RecordHolder::Service }) if id == "x"
                ),
                "{state:?}: {answer:?}"
            ),
        }
    }
}

#[skuld::test]
fn a_marked_service_whose_state_cannot_be_read_is_neither_there_nor_gone() {
    let answer = stands("x", true, || Err(Error::blob("unreadable")));

    assert!(matches!(answer, Err(Error::Blob { .. })), "{answer:?}");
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
