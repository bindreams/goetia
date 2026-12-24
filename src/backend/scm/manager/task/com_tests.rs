//! The real Task Scheduler behind [`Com`]. Every test that registers real tasks is in the `scm` group
//! and runs on CI; they hold the machine-wide install lock, as every verb that registers or removes a
//! task does: the tests of one binary run as separate processes, and the folder `\Goetia` is created
//! and removed with its tasks. The tests that take no group (`unless_gone`, `unless_ended`,
//! `steady`, `started_pid`) touch nothing.

use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, SCHED_E_TASK_NOT_RUNNING, WIN32_ERROR};
use windows::Win32::System::TaskScheduler::{TASK_STATE_READY, TASK_STATE_RUNNING};

use super::*;
use crate::backend::scm::manager::task::cleanup::remove_task;
use crate::backend::scm::shim::lock::InstallLock;
use crate::error::Error;
use crate::spec::Id;
use crate::testing::groups::{Group, scm_group};

const FOREIGN_FOLDER: &str = r"\GoetiaForeignFolder";

/// An absolute program for a spec, which a task spec requires.
const PING: &str = r"C:\Windows\System32\ping.exe";

/// The task XML of an action that runs `ping.exe` for `count` echoes, as SYSTEM.
fn xml(count: u32, description: &str, data: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>{description}</Description></RegistrationInfo>
  <Principals><Principal id="Author"><UserId>S-1-5-18</UserId><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings><Enabled>true</Enabled></Settings>
  <Actions Context="Author"><Exec><Command>ping.exe</Command><Arguments>-n {count} 127.0.0.1</Arguments></Exec></Actions>
  <Data>{data}</Data>
</Task>"#
    )
}

fn system() -> Principal {
    Principal::Service("SYSTEM".to_owned())
}

/// A task of the test's, removed when the guard drops, and at the start in case an earlier run left
/// it. The guard exists before the task does.
struct TaskGuard(Id);

impl TaskGuard {
    fn new(id: &str) -> (Self, TaskPath) {
        let id = Id::try_from(id).unwrap();
        remove_task(&id);
        let path = TaskPath::of(&id);
        (Self(id), path)
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        remove_task(&self.0);
    }
}

/// A task registered outside `\Goetia`, removed on drop; its folder goes with it.
struct ForeignGuard(String);

impl ForeignGuard {
    fn new(name: &str) -> Self {
        let guard = Self(format!(r"{FOREIGN_FOLDER}\{name}"));
        let _ = Com.delete_at(&guard.0);
        guard
    }
}

impl Drop for ForeignGuard {
    fn drop(&mut self) {
        let _ = Com.delete_at(&self.0);
    }
}

/// Ends every instance of `path` on drop, so a failing assert leaves no process running.
struct StopGuard<'a>(&'a TaskPath);

impl Drop for StopGuard<'_> {
    fn drop(&mut self) {
        for instance in Com.instances(self.0).unwrap_or_default() {
            let _ = Com.stop(self.0, &instance.id);
        }
    }
}

/// Whether the folder `path` exists.
fn folder_exists(path: &str) -> bool {
    let session = Session::open().unwrap();
    session.folder(path).is_ok()
}

#[skuld::test]
fn a_task_registers_reads_back_and_deletes(#[fixture(scm_group)] _group: &Group) {
    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-roundtrip");

    assert!(Com.get(&path).unwrap().is_none());
    let registered = Com
        .register(&path, &xml(1, "the first", "the data"), &system(), None, false)
        .unwrap();
    assert_eq!(registered, Registration::Created);

    let read = Com.get(&path).unwrap().expect("the task is registered");
    assert!(read.xml.contains("ping.exe"), "{}", read.xml);
    assert_eq!(read.data, "the data");
    assert!(Com.names().unwrap().contains(&"goetia-com-roundtrip".to_owned()));
    assert_eq!(Com.instances(&path).unwrap(), vec![]);
    // M1: a task that never ran has no last run, and one with no trigger has no next run.
    let info = Com.info(&path).unwrap();
    assert_eq!((info.last_run, info.next_run), (None, None), "{info:?}");

    assert!(Com.delete(&path).unwrap());
    assert!(!Com.delete(&path).unwrap());
    assert!(Com.get(&path).unwrap().is_none());
}

#[skuld::test]
fn an_update_replaces_the_registered_task(#[fixture(scm_group)] _group: &Group) {
    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-update");
    Com.register(&path, &xml(1, "the first", "one"), &system(), None, false)
        .unwrap();

    let updated = Com
        .register(&path, &xml(2, "the second", "two"), &system(), None, true)
        .unwrap();

    assert_eq!(updated, Registration::Created);
    let read = Com.get(&path).unwrap().unwrap();
    assert_eq!(read.data, "two");
    assert!(read.xml.contains("-n 2 "), "{}", read.xml);
}

// M10: a create of an existing path and an update of a missing one are the two codes `Raced` stands for.
#[skuld::test]
fn register_of_an_existing_path_is_raced_and_update_of_a_missing_one_is_raced(#[fixture(scm_group)] _group: &Group) {
    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-raced");
    let (_other, other_path) = TaskGuard::new("goetia-com-raced-other");
    let text = xml(1, "raced", "");

    // The folder does not exist yet.
    assert_eq!(
        Com.register(&path, &text, &system(), None, true).unwrap(),
        Registration::Raced
    );
    assert!(!folder_exists(TASK_FOLDER), "an update creates no folder");

    assert_eq!(
        Com.register(&path, &text, &system(), None, false).unwrap(),
        Registration::Created
    );
    assert_eq!(
        Com.register(&path, &text, &system(), None, false).unwrap(),
        Registration::Raced
    );

    // The folder exists, the task does not.
    assert_eq!(
        Com.register(&other_path, &text, &system(), None, true).unwrap(),
        Registration::Raced
    );
    assert!(Com.get(&other_path).unwrap().is_none());
}

#[skuld::test]
fn names_lists_only_the_goetia_folder(#[fixture(scm_group)] _group: &Group) {
    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-names");
    let foreign = ForeignGuard::new("goetia-com-foreign");
    assert_eq!(Com.names().unwrap(), Vec::<String>::new());
    Com.register(&path, &xml(1, "ours", ""), &system(), None, false)
        .unwrap();
    Com.register_at(&foreign.0, &xml(1, "not ours", ""), &system(), None, false)
        .unwrap();

    assert_eq!(Com.names().unwrap(), vec!["goetia-com-names".to_owned()]);
}

// M10: Task Scheduler leaves a folder when its last task goes; `delete` asks to remove the folder after
// every delete, and the folder refuses (`ERROR_DIR_NOT_EMPTY`) while a task is in it.
#[skuld::test]
fn a_delete_leaves_the_folder_while_a_task_is_in_it_and_removes_it_after_the_last(
    #[fixture(scm_group)] _group: &Group,
) {
    let _lock = InstallLock::acquire().unwrap();
    let (_first_guard, first) = TaskGuard::new("goetia-com-last-1");
    let (_second_guard, second) = TaskGuard::new("goetia-com-last-2");
    let text = xml(1, "last", "");
    Com.register(&first, &text, &system(), None, false).unwrap();
    Com.register(&second, &text, &system(), None, false).unwrap();

    assert!(Com.delete(&first).unwrap());
    assert!(folder_exists(TASK_FOLDER), "a task is left in it");
    assert!(Com.delete(&second).unwrap());

    assert!(!folder_exists(TASK_FOLDER));
    assert_eq!(Com.names().unwrap(), Vec::<String>::new());
}

#[skuld::test]
fn a_delete_of_a_missing_task_removes_the_empty_folder_it_leaves_behind(#[fixture(scm_group)] _group: &Group) {
    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-leftover");
    Session::open().unwrap().ensure_folder(TASK_FOLDER).unwrap();

    assert!(!Com.delete(&path).unwrap());

    assert!(!folder_exists(TASK_FOLDER));
}

#[skuld::test]
fn a_run_is_listed_and_a_stop_ends_it(#[fixture(scm_group)] _group: &Group) {
    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-run");
    let _stop = StopGuard(&path);
    // A run of an hour, ended by the stop.
    Com.register(&path, &xml(3600, "runs", ""), &system(), None, false)
        .unwrap();

    let started = Com.run(&path).unwrap().unwrap();

    let listed = Com.instances(&path).unwrap();
    assert!(
        listed.iter().any(|i| i.id == started.id),
        "{listed:?} lacks {started:?}"
    );
    // Held while the instance is listed (Decision 12); the run is over when its process has exited, not
    // when the listing drops, which it may do late.
    let pid = started.pid.expect("a listed run has a process");
    let process = cosca::Process::open_pid(pid)
        .expect("open the run's process")
        .expect("the run's process exists while it is listed");

    Com.stop(&path, &started.id).unwrap();

    process.wait().expect("wait for the run's process");
}

/// Disables `path` on drop, which ends a queued run: a run that began as the guards end the one before it would outlive
/// the test.
struct DisableGuard<'a>(&'a TaskPath);

impl Drop for DisableGuard<'_> {
    fn drop(&mut self) {
        let _ = Com.set_enabled(self.0, false);
    }
}

/// Registers a task of an hour whose starts queue behind the run that is alive, and starts that run: from here on a
/// start is queued until it ends.
fn begin_the_run_others_queue_behind(path: &TaskPath) -> Started {
    let queues = xml(3600, "runs", "").replace(
        "<Enabled>",
        "<MultipleInstancesPolicy>Queue</MultipleInstancesPolicy><Enabled>",
    );
    Com.register(path, &queues, &system(), None, false).unwrap();
    Com.run(path).unwrap().unwrap()
}

#[skuld::test]
fn a_run_queued_by_task_scheduler_is_waited_for_and_named(#[fixture(scm_group)] _group: &Group) {
    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-queued-runs");
    let _stop = StopGuard(&path);
    let _disable = DisableGuard(&path);
    let first = begin_the_run_others_queue_behind(&path);

    let second = Com
        .request_run(&path, |instance| {
            // SAFETY: a call on a live interface.
            assert_eq!(unsafe { instance.State() }.unwrap(), TASK_STATE_QUEUED);
            Com.stop(&path, &first.id).unwrap();
            started(instance)
        })
        .unwrap()
        .unwrap();

    assert_ne!(second.id, first.id);
    let listed = Com.instances(&path).unwrap();
    assert!(
        listed.iter().any(|i| i.id == second.id && Some(i.pid) == second.pid),
        "{listed:?} lacks {second:?}"
    );
}

#[skuld::test]
fn a_queued_run_that_a_disable_ends_is_named_and_has_no_pid(#[fixture(scm_group)] _group: &Group) {
    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-queued-ends");
    let _stop = StopGuard(&path);
    let _disable = DisableGuard(&path);
    let first = begin_the_run_others_queue_behind(&path);

    let second = Com
        .request_run(&path, |instance| {
            // SAFETY: a call on a live interface.
            assert_eq!(unsafe { instance.State() }.unwrap(), TASK_STATE_QUEUED);
            Com.set_enabled(&path, false).unwrap();
            started(instance)
        })
        .unwrap()
        .unwrap();

    assert_ne!(second.id, first.id);
    assert_eq!(second.pid, None);
}

/// The run before it is alive for an hour, so a start that waited for its own run would not return.
#[skuld::test]
fn a_start_returns_while_its_run_is_queued(#[fixture(scm_group)] _group: &Group) {
    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-queued-start");
    let _stop = StopGuard(&path);
    let _disable = DisableGuard(&path);
    let first = begin_the_run_others_queue_behind(&path);

    Com.start(&path).unwrap();

    let listed = Com.instances(&path).unwrap();
    assert_eq!(listed.iter().map(|i| i.id).collect::<Vec<_>>(), [first.id]);
}

fn error_of(code: WIN32_ERROR) -> windows::core::Error {
    windows::core::Error::from(HRESULT::from_win32(code.0))
}

#[skuld::test]
fn a_task_that_went_since_it_was_counted_is_skipped() {
    for gone in [error_of(ERROR_FILE_NOT_FOUND), error_of(ERROR_PATH_NOT_FOUND)] {
        let code = gone.code();
        assert!(matches!(unless_gone::<u32>(Err(gone)), Ok(None)), "{code:?}");
    }
    assert!(matches!(unless_gone(Ok(7_u32)), Ok(Some(7))));
}

// `get`'s read of a task it found: a "not found" from it says the task went after the lookup, the
// lookup's own answer, so it is `None`; any other failure is the read's.
#[skuld::test]
fn a_task_that_went_during_get_s_read_is_none_and_any_other_failure_is_not() {
    let read = Registered {
        xml: "<Task/>".to_owned(),
        data: "d".to_owned(),
        enabled: Some(true),
    };

    assert_eq!(unless_gone(Ok(read.clone())).unwrap(), Some(read));
    assert_eq!(
        unless_gone::<Registered>(Err(error_of(ERROR_FILE_NOT_FOUND))).unwrap(),
        None
    );
    assert!(unless_gone::<Registered>(Err(error_of(ERROR_ACCESS_DENIED))).is_err());
}

#[skuld::test]
fn a_task_read_that_fails_for_another_reason_fails() {
    let failed = unless_gone::<u32>(Err(error_of(ERROR_ACCESS_DENIED))).unwrap_err();

    assert_eq!(failed.code(), HRESULT::from_win32(ERROR_ACCESS_DENIED.0));
    // An instance's code is not a task's.
    let ended = windows::core::Error::from(SCHED_E_TASK_NOT_RUNNING);
    assert!(unless_gone::<u32>(Err(ended)).is_err());
}

#[skuld::test]
fn an_instance_whose_pid_read_says_it_ended_is_skipped() {
    let ended = windows::core::Error::from(SCHED_E_TASK_NOT_RUNNING);

    assert!(matches!(unless_ended::<u32>(Err(ended)), Ok(None)));
    assert!(matches!(unless_ended(Ok(7_u32)), Ok(Some(7))));
}

#[skuld::test]
fn a_listed_instance_is_its_guid_and_its_process() {
    let found = instance_of("{001AFF10-2030-4050-6070-8090A0B0C0D0}", 4242).unwrap();

    assert_eq!(found.pid, 4242);
    assert_eq!(found.id.hex(), "001aff102030405060708090a0b0c0d0");
}

// L1: a listed instance always had a process; a pid of 0 is a read that failed, never a run that is
// alive.
#[skuld::test]
fn a_listed_instance_with_a_pid_of_zero_is_a_failed_read() {
    let failed = instance_of("{001AFF10-2030-4050-6070-8090A0B0C0D0}", 0);

    assert!(matches!(failed, Err(Error::Os { .. })), "{failed:?}");
}

#[skuld::test]
fn a_listed_instance_with_no_guid_is_a_failed_read() {
    let failed = instance_of("not a guid", 4242);

    assert!(matches!(failed, Err(Error::Os { .. })), "{failed:?}");
}

/// What [`steady`] makes of `reads`, one for each read, and how many of them it did not ask for.
fn steady_over(reads: Vec<windows::core::Result<TaskInfo>>) -> (windows::core::Result<TaskInfo>, usize) {
    let mut reads = reads.into_iter();
    let info = steady(|| reads.next().expect("a stated read"));
    (info, reads.count())
}

/// What a task says after a run that exited with 31.
fn ended() -> TaskInfo {
    TaskInfo {
        last_run: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(2_000)),
        state: TASK_STATE_READY,
        last_result: 31,
        next_run: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(3_000)),
    }
}

/// What a task says for a moment as such a run ends.
fn ending() -> TaskInfo {
    TaskInfo {
        state: TASK_STATE_RUNNING,
        last_result: 0,
        ..ended()
    }
}

/// The first read is of two moments; the second and the third agree.
#[skuld::test]
fn a_task_that_changes_while_it_is_read_is_read_again_until_two_reads_agree() {
    let torn = [
        (
            "the last run",
            TaskInfo {
                last_run: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_999)),
                ..ended()
            },
        ),
        (
            "the state",
            TaskInfo {
                state: TASK_STATE_RUNNING,
                ..ended()
            },
        ),
        (
            "the result",
            TaskInfo {
                last_result: 0,
                ..ended()
            },
        ),
    ];
    for (changed, first) in torn {
        let (info, unread) = steady_over(vec![Ok(first), Ok(ended()), Ok(ended())]);

        assert_eq!((info.unwrap(), unread), (ended(), 0), "{changed} changed");
    }
}

/// Task Scheduler draws the next run of a trigger with a random delay anew on every read.
#[skuld::test]
fn a_next_run_that_differs_between_two_reads_is_no_change_and_the_newer_one_is_given() {
    let later = TaskInfo {
        next_run: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(3_001)),
        ..ended()
    };

    let (info, unread) = steady_over(vec![Ok(ended()), Ok(later.clone())]);

    assert_eq!((info.unwrap(), unread), (later, 0));
}

/// A run in flight is an answer: nothing waits for it to end.
#[skuld::test]
fn a_task_that_does_not_change_is_read_twice() {
    let (info, unread) = steady_over(vec![Ok(ending()), Ok(ending())]);

    assert_eq!((info.unwrap(), unread), (ending(), 0));
}

/// Only two reads in a row are of one moment.
#[skuld::test]
fn a_read_that_equals_one_before_the_last_is_not_the_answer() {
    let (info, unread) = steady_over(vec![Ok(ending()), Ok(ended()), Ok(ending()), Ok(ending())]);

    assert_eq!((info.unwrap(), unread), (ending(), 0));
}

#[skuld::test]
fn a_read_of_the_runs_that_fails_fails() {
    let denied = || error_of(ERROR_ACCESS_DENIED);

    for reads in [vec![Err(denied())], vec![Ok(ended()), Err(denied())]] {
        let (info, unread) = steady_over(reads);

        assert_eq!((info.unwrap_err().code(), unread), (denied().code(), 0));
    }
}

fn not_running() -> windows::core::Error {
    windows::core::Error::from(SCHED_E_TASK_NOT_RUNNING)
}

/// What [`started_pid`] makes of an instance that gives these `states`, one for each read of it, whose refreshes
/// answer `refreshes`, and whose pid reads as `pid` once it is read. A read with no stated answer fails the test, and
/// so does a stated state or refresh that was not read.
fn started_from(
    states: Vec<windows::core::Result<TASK_STATE>>,
    refreshes: Vec<windows::core::Result<()>>,
    pid: Option<windows::core::Result<u32>>,
) -> windows::core::Result<Option<u32>> {
    let (mut states, mut refreshes) = (states.into_iter(), refreshes.into_iter());
    let started = started_pid(
        || states.next().expect("a stated state"),
        || refreshes.next().expect("a stated refresh"),
        || pid.expect("a stated pid"),
    );
    assert_eq!(
        (states.count(), refreshes.count()),
        (0, 0),
        "answers that were not read"
    );
    started
}

// M7: a `Run` that started nothing (an action that cannot start) returns a GUID and no process: a pid of
// 0, or a read that says the instance is not running.
#[skuld::test]
fn a_run_that_started_nothing_has_no_pid() {
    let running = || vec![Ok(TASK_STATE_RUNNING)];

    assert_eq!(started_from(running(), vec![], Some(Ok(0))).unwrap(), None);
    assert_eq!(started_from(running(), vec![], Some(Err(not_running()))).unwrap(), None);
    assert_eq!(started_from(vec![Err(not_running())], vec![], None).unwrap(), None);
    assert_eq!(started_from(running(), vec![], Some(Ok(4242))).unwrap(), Some(4242));
}

#[skuld::test]
fn a_run_that_was_queued_when_run_returned_has_the_pid_it_began_with() {
    let states = vec![Ok(TASK_STATE_QUEUED), Ok(TASK_STATE_QUEUED), Ok(TASK_STATE_RUNNING)];

    let started = started_from(states, vec![Ok(()), Ok(())], Some(Ok(4242)));

    assert_eq!(started.unwrap(), Some(4242));
}

#[skuld::test]
fn a_queued_run_that_never_began_or_has_ended_has_no_pid() {
    let started = started_from(vec![Ok(TASK_STATE_QUEUED)], vec![Err(not_running())], None);

    assert_eq!(started.unwrap(), None);
}

#[skuld::test]
fn a_read_of_the_started_instance_that_fails_for_another_reason_fails() {
    let denied = || error_of(ERROR_ACCESS_DENIED);

    for failed in [
        started_from(vec![Err(denied())], vec![], None),
        started_from(vec![Ok(TASK_STATE_QUEUED)], vec![Err(denied())], None),
        started_from(vec![Ok(TASK_STATE_RUNNING)], vec![], Some(Err(denied()))),
    ] {
        assert_eq!(failed.unwrap_err().code(), denied().code());
    }
}

#[skuld::test]
fn an_instance_pid_read_that_fails_for_another_reason_fails() {
    for other in [error_of(ERROR_ACCESS_DENIED), error_of(ERROR_FILE_NOT_FOUND)] {
        let code = other.code();
        let failed = unless_ended::<u32>(Err(other)).unwrap_err();
        assert_eq!(failed.code(), code);
    }
}

#[skuld::test]
fn only_the_lookup_decides_that_a_task_is_missing(#[fixture(scm_group)] _group: &Group) {
    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-lookup");
    let (_absent_guard, absent) = TaskGuard::new("goetia-com-lookup-absent");
    Com.register(&path, &xml(1, "found", ""), &system(), None, false)
        .unwrap();
    let session = Session::open().unwrap();

    // A "not found" from what is done to a task that was found is that operation's error.
    let found = session.with_task(path.as_str(), "operate on", |_| {
        Err::<(), _>(error_of(ERROR_FILE_NOT_FOUND))
    });
    assert!(matches!(found, Err(Error::Os { .. })), "{found:?}");

    // A task that is not there is `None`, and nothing is done to it.
    let done = std::cell::Cell::new(false);
    let missing = session.with_task(absent.as_str(), "operate on", |_| {
        done.set(true);
        Ok(())
    });
    assert!(matches!(missing, Ok(None)), "{missing:?}");
    assert!(!done.get());
}

/// What a task registers the principal of: the SID the XML names, as the account `RegisterTask` is given
/// (goetia's `Principal::Service` holds it that way). If Task Scheduler took only the names, the
/// account would be one, and the SID would stay in the XML.
#[skuld::test]
fn a_well_known_account_registers_by_its_sid(#[fixture(scm_group)] _group: &Group) {
    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-sid");

    for sid in ["S-1-5-18", "S-1-5-19", "S-1-5-20"] {
        let text = xml(1, sid, "").replace("<UserId>S-1-5-18</UserId>", &format!("<UserId>{sid}</UserId>"));
        let who = Principal::Service(sid.to_owned());

        let first = Com.register(&path, &text, &who, None, false).unwrap_or_else(|e| {
            panic!("create as {sid}: {}", e.report());
        });
        assert_eq!(first, Registration::Created, "{sid}");
        let update = Com.register(&path, &text, &who, None, true).unwrap_or_else(|e| {
            panic!("update as {sid}: {}", e.report());
        });
        assert_eq!(update, Registration::Created, "{sid}");
        let read = Com.get(&path).unwrap().expect("the task is registered");
        assert!(
            read.xml.contains(sid),
            "the principal reads back as {sid}: {}",
            read.xml
        );

        assert!(Com.delete(&path).unwrap());
    }
}

/// A trigger goetia did not write, taken out by `without_triggers`: the task is updated in place, and reads
/// back with no trigger, disarmed. The triggers put back by `with_triggers` read back armed.
#[skuld::test]
fn a_hand_added_trigger_taken_out_by_without_triggers_updates_and_reads_back_disarmed(
    #[fixture(scm_group)] _group: &Group,
) {
    use crate::backend::scm::task_xml::TaskXml;

    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-logon");
    let with =
        |triggers: &str| xml(1, "logon", "").replace("<Actions", &format!("<Triggers>{triggers}</Triggers><Actions"));
    let triggers = [
        "<LogonTrigger></LogonTrigger>",
        "<LogonTrigger><UserId>S-1-5-18</UserId><Delay>PT1M</Delay></LogonTrigger>",
        "<BootTrigger><Delay>PT1M</Delay></BootTrigger>",
    ];

    for trigger in triggers {
        Com.register(&path, &with(trigger), &system(), None, false)
            .unwrap_or_else(|e| panic!("{trigger}: {}", e.report()));
        let armed = Com.get(&path).unwrap().expect("the task is registered");
        assert!(TaskXml::armed(&armed.xml), "{trigger}: {}", armed.xml);

        let disarmed = TaskXml::without_triggers(&armed.xml).unwrap();
        Com.register(&path, &disarmed, &system(), None, true)
            .unwrap_or_else(|e| panic!("{trigger}: updated as {disarmed}: {}", e.report()));

        let read = Com.get(&path).unwrap().expect("the task is registered");
        assert!(
            !TaskXml::armed(&read.xml),
            "{trigger}: reads back disarmed: {}",
            read.xml
        );

        // The empty `<Triggers />` a removal leaves is filled in place.
        let spec = crate::testing::task("goetia-com-logon", vec![PING.to_owned()], Some("*/5 * * * *"));
        let rearmed = TaskXml::with_triggers(&read.xml, &spec).unwrap();
        Com.register(&path, &rearmed, &system(), None, true)
            .unwrap_or_else(|e| panic!("{trigger}: re-armed as {rearmed}: {}", e.report()));
        let again = Com.get(&path).unwrap().expect("the task is registered");
        assert!(TaskXml::armed(&again.xml), "{trigger}: reads back armed: {}", again.xml);
        assert!(Com.delete(&path).unwrap());
    }
}

/// The task's own flag, which an uninstall clears first: no registration, the XML says it, and the triggers'
/// flags are what they were. A task that is not there is not installed.
#[skuld::test]
fn the_tasks_own_flag_is_set_without_a_registration(#[fixture(scm_group)] _group: &Group) {
    use crate::backend::scm::task_xml::TaskXml;

    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-enabled");
    let (_absent_guard, absent) = TaskGuard::new("goetia-com-enabled-absent");
    let triggers = "<Triggers><CalendarTrigger><StartBoundary>2030-01-01T03:30:00</StartBoundary>\
                    <Enabled>true</Enabled><ScheduleByDay><DaysInterval>1</DaysInterval></ScheduleByDay>\
                    </CalendarTrigger></Triggers><Actions";
    let text = xml(1, "enabled", "").replace("<Actions", triggers);
    Com.register(&path, &text, &system(), None, false).unwrap();
    assert!(TaskXml::armed(&Com.get(&path).unwrap().unwrap().xml));

    Com.set_enabled(&path, false).unwrap();
    let off = Com.get(&path).unwrap().unwrap().xml;
    assert!(off.contains("<Enabled>false</Enabled>"), "{off}");
    assert!(!TaskXml::armed(&off), "{off}");
    assert_eq!(
        off.matches("<Enabled>false</Enabled>").count(),
        1,
        "only the task's own flag is false, not the trigger's: {off}"
    );
    // A task that is not enabled is refused a `Run`, with the code the message for it is made of.
    let refused = Com.run(&path).unwrap_err();
    assert!(
        crate::backend::scm::manager::task::api::com_code(&refused)
            == Some(windows::Win32::Foundation::SCHED_E_TASK_DISABLED),
        "{refused:?}"
    );
    assert!(refused.to_string().contains("did not finish"), "{refused}");

    Com.set_enabled(&path, true).unwrap();
    assert!(TaskXml::armed(&Com.get(&path).unwrap().unwrap().xml));

    let missing = Com.set_enabled(&absent, false);
    assert!(matches!(missing, Err(Error::NotInstalled { .. })), "{missing:?}");
}

#[skuld::test]
fn a_query_of_a_missing_task_is_not_installed(#[fixture(scm_group)] _group: &Group) {
    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-missing");

    for result in [
        Com.instances(&path).map(drop),
        Com.info(&path).map(drop),
        Com.start(&path),
        Com.run(&path).map(drop),
    ] {
        assert!(matches!(result, Err(Error::NotInstalled { .. })), "{result:?}");
    }
}

/// `task_run_times` of a disarmed task leaves the stored XML as it found it, and a task with no schedule has
/// no run times and is not written at all.
#[skuld::test]
fn the_run_times_of_a_disarmed_task_restore_its_stored_xml(#[fixture(scm_group)] _group: &Group) {
    use crate::backend::scm::task_xml::TaskXml;
    use crate::spec::DaemonSpec;
    use std::time::{Duration, SystemTime};

    let _lock = InstallLock::acquire().unwrap();
    let (_guard, path) = TaskGuard::new("goetia-com-run-times");
    let host = crate::shim::HostCommand {
        exe: "ping.exe".into(),
        args: Vec::new(),
    };
    let (from, to) = (SystemTime::now(), SystemTime::now() + Duration::from_secs(3 * 3600));

    for (schedule, listed) in [(Some("*/5 * * * *"), true), (None, false)] {
        let spec: DaemonSpec = crate::testing::task("goetia-com-run-times", vec![PING.to_owned()], schedule);
        let text = TaskXml::new(&spec, host.clone()).unwrap().to_xml(
            &system(),
            false,
            &crate::backend::scm::test_support::task_token(),
        );
        Com.register(&path, &text, &system(), None, false)
            .unwrap_or_else(|e| panic!("{schedule:?}: {}", e.report()));
        let before = Com.get(&path).unwrap().expect("the task is registered");
        assert!(!TaskXml::has_triggers(&before.xml), "{schedule:?}: {}", before.xml);

        let times = crate::testing::task_run_times(&Id::try_from("goetia-com-run-times").unwrap(), from, to)
            .unwrap_or_else(|e| panic!("{schedule:?}: {}", e.report()));
        assert_eq!(!times.is_empty(), listed, "{schedule:?}: {times:?}");

        let after = Com.get(&path).unwrap().expect("the task is registered");
        assert!(!TaskXml::has_triggers(&after.xml), "{schedule:?}: {}", after.xml);
        assert_eq!(
            TaskXml::parse(&after.xml, &after.data).unwrap().to_string(),
            TaskXml::parse(&before.xml, &before.data).unwrap().to_string(),
            "{schedule:?}: the stored definition is as it was"
        );
        assert!(Com.delete(&path).unwrap());
    }
}
