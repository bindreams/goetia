//! Pure: nothing here asks SCM.

use std::rc::Rc;

use super::*;
use crate::message::Styling;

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
            ServiceState::Stopped => assert!(matches!(record, Ok(Record::Dead(7))), "{record:?}"),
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

/// Runs [`gate_over`] on scripted `looks`, `writes` and `again`, each of which must be used up exactly. Returns its
/// answer (`None`: `writes` was not asked) and how often it said that it waits.
fn gated(
    looks: Vec<Result<Record<()>>>,
    writes: Option<Result<bool>>,
    again: Vec<bool>,
) -> (Result<Option<bool>>, usize) {
    let (mut looks, mut writes, mut again) = (looks.into_iter(), writes, again.into_iter());
    let mut said = 0;
    let gate = gate_over(
        "x",
        || looks.next().expect("a stated look"),
        || writes.take().expect("a stated `writes`"),
        || said += 1,
        || again.next().expect("a stated `again`"),
    )
    .map(|writes| match writes {
        Writes::Asked(answer) => Some(answer),
        Writes::Unasked(_) => None,
    });
    assert_eq!(
        (looks.count(), writes.is_some(), again.count()),
        (0, false, 0),
        "answers that were not used"
    );
    (gate, said)
}

/// A service that stands, `marked` for deletion or not.
fn standing(marked: bool) -> Result<Record<()>> {
    Ok(Record::Standing { service: (), marked })
}

#[skuld::test]
fn an_id_with_no_service_or_one_that_is_not_marked_is_free_to_go_on_with_and_writes_is_not_asked() {
    for look in [Ok(Record::Absent), standing(false)] {
        let what = format!("{look:?}");

        let (gate, said) = gated(vec![look], None, vec![]);

        assert_eq!((gate.expect("nothing failed"), said), (None, 0), "{what}");
    }
}

#[skuld::test]
fn an_install_that_writes_nothing_does_not_wait_for_a_dead_service() {
    let (gate, said) = gated(vec![Ok(Record::Dead(()))], Some(Ok(false)), vec![]);

    assert_eq!((gate.expect("nothing failed"), said), (Some(false), 0));
}

/// Whatever is at the id then is the install's to judge.
#[skuld::test]
fn an_install_that_writes_waits_until_no_dead_service_is_found() {
    for last in [Ok(Record::Absent), standing(false)] {
        let what = format!("{last:?}");
        let looks = vec![Ok(Record::Dead(())), Ok(Record::Dead(())), Ok(Record::Dead(())), last];

        let (gate, said) = gated(looks, Some(Ok(true)), vec![true, true]);

        assert_eq!((gate.expect("nothing failed"), said), (Some(true), 1), "{what}");
    }
}

/// The record went while `writes` read.
#[skuld::test]
fn a_dead_service_that_is_gone_once_writes_has_answered_is_not_waited_for() {
    let (gate, said) = gated(vec![Ok(Record::Dead(())), Ok(Record::Absent)], Some(Ok(true)), vec![]);

    assert_eq!((gate.expect("nothing failed"), said), (Some(true), 0));
}

/// Goetia's own service that is marked for deletion and runs fails the read `writes` makes.
#[skuld::test]
fn a_failed_writes_is_the_error_and_nothing_is_waited_for() {
    for look in [Ok(Record::Dead(())), standing(true)] {
        let what = format!("{look:?}");

        let (gate, said) = gated(vec![look], Some(Err(Error::blob("refused"))), vec![]);

        assert!(matches!(gate, Err(Error::Blob { .. })), "{what}: {gate:?}");
        assert_eq!(said, 0, "{what}");
    }
}

/// As for a stranger's service, which the install refuses.
#[skuld::test]
fn a_marked_service_that_runs_is_not_waited_for_by_an_install_that_writes_nothing() {
    let (gate, said) = gated(vec![standing(true)], Some(Ok(false)), vec![]);

    assert_eq!((gate.expect("nothing failed"), said), (Some(false), 0));
}

#[skuld::test]
fn a_marked_service_that_stops_before_writes_reads_it_is_waited_for() {
    let looks = vec![standing(true), Ok(Record::Dead(())), Ok(Record::Absent)];

    let (gate, said) = gated(looks, Some(Ok(true)), vec![true]);

    assert_eq!((gate.expect("nothing failed"), said), (Some(true), 1));
}

/// A handle the gate kept would keep the record it waits for.
#[skuld::test]
fn a_marked_service_is_closed_before_writes_is_asked() {
    type Marked = fn(Rc<()>) -> Record<Rc<()>>;
    let marked: [Marked; 2] = [|service| Record::Standing { service, marked: true }, Record::Dead];
    for record in marked {
        let service = Rc::new(());
        let mut looks = vec![Record::Absent, record(Rc::clone(&service))];
        let mut open = None;

        gate_over(
            "x",
            || Ok(looks.pop().expect("a stated look")),
            || {
                open = Some(Rc::strong_count(&service) > 1);
                Ok(true)
            },
            || panic!("it waited"),
            || panic!("it waited"),
        )
        .map(drop)
        .expect("nothing failed");

        assert_eq!(open, Some(false), "{:?}", record(service));
    }
}

/// A handle kept from one look would keep the record that the next looks for.
#[skuld::test]
fn a_dead_service_is_closed_while_it_is_waited_for() {
    let service = Rc::new(());
    let mut looks = 0;
    let mut open = Vec::new();

    gate_over(
        "x",
        || {
            looks += 1;
            Ok(match looks {
                1..=3 => Record::Dead(Rc::clone(&service)),
                _ => Record::Absent,
            })
        },
        || Ok(true),
        || {},
        || {
            open.push(Rc::strong_count(&service) > 1);
            true
        },
    )
    .map(drop)
    .expect("nothing failed");

    assert_eq!(open, [false, false]);
}

#[skuld::test]
fn a_dead_service_that_stays_until_the_limit_is_an_error() {
    let looks = vec![Ok(Record::Dead(())), Ok(Record::Dead(())), Ok(Record::Dead(()))];

    let (gate, said) = gated(looks, Some(Ok(true)), vec![true, false]);

    assert!(
        matches!(
            &gate,
            Err(Error::MarkedForDeletion { id, kept_by: RecordHolder::Handle }) if id == "x"
        ),
        "{gate:?}"
    );
    assert_eq!(said, 1);
}

#[skuld::test]
fn a_look_that_fails_ends_the_wait() {
    let failed = || Err(Error::blob("unreadable"));

    let (first, _) = gated(vec![failed()], None, vec![]);
    let (later, _) = gated(
        vec![Ok(Record::Dead(())), Ok(Record::Dead(())), failed()],
        Some(Ok(true)),
        vec![true],
    );

    assert!(matches!(first, Err(Error::Blob { .. })), "{first:?}");
    assert!(matches!(later, Err(Error::Blob { .. })), "{later:?}");
}

#[skuld::test]
fn the_wait_looks_again_until_its_limit_is_over() {
    assert!(pause(Budget::Unbounded.start()));
    assert!(!pause(Budget::Immediate.start()));
}

#[skuld::test]
fn the_wait_names_the_old_service() {
    assert_eq!(
        waiting_notice("x").compose(Styling::Plain),
        "[INFO] Waiting for Windows to finish removing the old service `x`.\n"
    );
}
