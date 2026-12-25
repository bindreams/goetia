//! A task's `install` and `uninstall` over real files in temporary directories (the directories are
//! injectable) and a scripted `launchctl`: the script is the order, since the fake fails a call that is
//! not the next one scripted, and a call left unmade at `assert_spent`. Nothing here touches the
//! system's own directories or services.

use std::path::PathBuf;

use super::super::State;
use super::super::manager_tests::launchd_over;
use super::super::task::Shown;
use super::super::task::task_tests::{ID, Tree, damaged, marked, plists_of, service_spec, task_spec};
use super::super::{
    INSTALL_CALLS, INSTALL_REQUESTS, TASK_DISABLE_CALLS, TASK_DISABLE_REQUESTS, TASK_ENABLE_CALLS, TASK_ENABLE_REQUESTS,
};
use super::*;
use crate::backend::InstalledService as _;
use crate::backend::Settle as _;
use crate::backend::account::Account;
use crate::backend::bounded;
use crate::backend::client::ClientError;
use crate::backend::client::fake::{Entry, Fake, exited, fail, reply};
use crate::backend::created_dirs::created_dirs_tests::{Layout, give_to_a_stranger};
use crate::backend::launchd::refuse::refuse_tests::with_restart;
use crate::decide::{self, ExternalConfig, Ownership, Recovery};
use crate::error::Hint;
use crate::manager::{RunInFlight, Step};
use crate::spec::{Restart, ServiceSpec, TaskSpec, User};
use crate::testing::elevation::ELEVATED;
use crate::testing::groups::root_dirs;
use crate::testing::service_fields;
use crate::testing::task;

// Fixtures ============================================================================================================

const SCHEDULE: &str = "30 3 * * *";
const LOADED: i32 = 0;
const UNLOADED: i32 = 113;
/// A `print` of a task's job with no process.
const IDLE: &str = "\tstate = not running\n";
/// A `print` of a task's job with a run in flight.
const BUSY: &str = "\tstate = running\n\tpid = 4242\n";
/// A `print` of a job whose `bootout` has returned and whose process has not exited.
const TEARING_DOWN: &str = "\tstate = SIGTERMed\n\tpid = 4242\n";

fn job_label() -> String {
    format!("system/{ID}")
}

fn timer_name() -> String {
    timer_label(ID)
}

fn timer_target() -> String {
    format!("system/{}", timer_name())
}

fn print(target: String, code: i32, body: &str) -> Entry {
    reply(&["print", &target], exited(code, body, ""))
}

fn bootout(target: String) -> Entry {
    reply(&["bootout", &target], exited(0, "", ""))
}

pub(in crate::backend::launchd::manager) fn bootstrap(path: &Path) -> Entry {
    reply(
        &["bootstrap", "system", path.to_str().expect("a UTF-8 path")],
        exited(0, "", ""),
    )
}

/// The file `<stem>.plist` in the enabled or the staging directory of `tree`.
fn at(tree: &Tree, enabled: bool, stem: &str) -> PathBuf {
    tree.dir(enabled).join(format!("{stem}.plist"))
}

fn text_at(tree: &Tree, enabled: bool, stem: &str) -> String {
    std::fs::read_to_string(at(tree, enabled, stem)).expect("the plist is there")
}

fn exists(tree: &Tree, enabled: bool, stem: &str) -> bool {
    at(tree, enabled, stem).exists()
}

/// `spec` installed in the enabled or the staging directory: its job and its timer, if it has one.
fn installed(tree: &Tree, spec: &DaemonSpec, enabled: bool) -> Plists {
    let plists = plists_of(spec);
    tree.put(enabled, ID, &plists.job);
    if let Some(timer) = &plists.timer {
        tree.put(enabled, &timer_name(), timer);
    }
    plists
}

fn command(program: &str) -> DaemonSpec {
    task(ID, vec![program.to_string()], Some(SCHEDULE))
}

fn manager(fake: &Fake) -> Launchd {
    launchd_over(fake.clone())
}

fn reserved(mgr: &Launchd, step: Step) -> Reservation {
    mgr.reserve(&[step], Budget::Unbounded).expect("reserve")
}

/// A `Create` of `spec` over `tree`.
fn create(tree: &Tree, fake: &Fake, spec: &DaemonSpec) -> Result<WriteOutcome> {
    let mgr = manager(fake);
    let desired = mgr.render(spec)?;
    mgr.write_task(
        tree.dirs(),
        spec,
        &desired,
        &Outcome::Create,
        None,
        Scope {
            created: &mut CreatedDirs::default(),
            reservation: &mut reserved(&mgr, Step::Install),
        },
    )
}

/// An `Update` of what `tree` holds to `spec`, as the `Update` `decide` would choose.
fn rewrite(tree: &Tree, fake: &Fake, spec: &DaemonSpec) -> Result<WriteOutcome> {
    rewrite_drawing(tree, fake, spec, &mut reserved(&manager(fake), Step::Install))
}

fn rewrite_drawing(tree: &Tree, fake: &Fake, spec: &DaemonSpec, reservation: &mut Reservation) -> Result<WriteOutcome> {
    rewrite_making(tree, fake, spec, reservation, &mut CreatedDirs::default())
}

/// [`rewrite_drawing`], making the directories the spec names in `created`.
fn rewrite_making(
    tree: &Tree,
    fake: &Fake,
    spec: &DaemonSpec,
    reservation: &mut Reservation,
    created: &mut CreatedDirs,
) -> Result<WriteOutcome> {
    let mgr = manager(fake);
    let snapshot = marked(tree.read());
    let desired = mgr.render(spec)?;
    mgr.write_task(
        tree.dirs(),
        spec,
        &desired,
        &Outcome::Update {
            spec_diff: String::new(),
        },
        Some(&snapshot),
        Scope { created, reservation },
    )
}

/// What `install` of `spec` decides over `tree`, without `--force`.
fn decided(tree: &Tree, spec: &DaemonSpec) -> Outcome {
    let mgr = manager(&Fake::new([]));
    let snapshot = marked(tree.read());
    let blob = snapshot.blob().expect("the job's metadata decodes").clone();
    let ownership = Ownership::Ours {
        regenerated: mgr.regenerate(&blob.spec, &snapshot).unwrap().to_string(),
        on_disk: mgr.installed(&snapshot).unwrap().definition.to_string(),
        blob,
    };
    decide::decide(
        &ownership,
        &mgr.render(spec).unwrap().to_string(),
        spec,
        crate::version(),
        false,
        &ExternalConfig::Absent,
    )
}

fn refused_as_foreign(outcome: Result<WriteOutcome>) -> Recovery {
    match outcome {
        Ok(WriteOutcome::Refused(Outcome::RefuseForeign { recovery })) => recovery,
        other => panic!("expected a refusal of a stranger's file, got {other:?}"),
    }
}

// Create ==============================================================================================================

#[skuld::test]
fn a_task_installs_both_plists_in_staging_job_first() {
    let tree = Tree::new();
    let spec = task_spec(Some(SCHEDULE));
    let fake = Fake::new([print(timer_target(), UNLOADED, ""), print(job_label(), UNLOADED, "")]);

    let done = create(&tree, &fake, &spec).expect("a create");

    assert!(matches!(done, WriteOutcome::Done));
    fake.assert_spent("a create reads both labels and sends nothing else");
    let plists = plists_of(&spec);
    assert_eq!(text_at(&tree, false, ID), plists.job);
    assert_eq!(text_at(&tree, false, &timer_name()), plists.timer.unwrap());
    assert!(!exists(&tree, true, ID) && !exists(&tree, true, &timer_name()));
    let left: Vec<_> = std::fs::read_dir(tree.dir(false)).unwrap().collect();
    assert_eq!(left.len(), 2, "no temporary file is left behind: {left:?}");
}

/// A task with no schedule has no timer, and the timer's label is still asked about: a loaded one
/// would start its job.
#[skuld::test]
fn a_task_with_no_schedule_installs_its_job_alone() {
    let tree = Tree::new();
    let fake = Fake::new([print(timer_target(), UNLOADED, ""), print(job_label(), UNLOADED, "")]);

    create(&tree, &fake, &task_spec(None)).expect("a create");

    fake.assert_spent("both labels are read");
    assert!(exists(&tree, false, ID));
    assert!(!exists(&tree, false, &timer_name()));
}

/// A job or a timer launchd already holds under the task's labels, with no plist of ours, is booted out
/// first, the timer before the job.
#[skuld::test]
fn a_create_boots_out_a_stale_timer_and_job_first() {
    let tree = Tree::new();
    let fake = Fake::new(stale_labels());

    create(&tree, &fake, &task_spec(Some(SCHEDULE))).expect("a create");

    fake.assert_spent("the stale labels are booted out, and waited for");
    assert!(exists(&tree, false, ID) && exists(&tree, false, &timer_name()));
}

/// A `Create`'s longest path: both labels loaded, each booted out and waited for.
fn stale_labels() -> Vec<Entry> {
    vec![
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, ""),
        bootout(job_label()),
        print(job_label(), UNLOADED, ""),
    ]
}

/// Whatever is found at the timer's name after the job was written (a stranger's file, a directory, a
/// timer another install of goetia's wrote), with or without a label booted out first, ends the install as
/// a concurrent change: the job this install wrote stays, and a re-run installs over it.
#[skuld::test]
fn a_create_that_finds_the_timers_name_taken_is_a_concurrent_change_and_the_job_stays() {
    let spec = task_spec(Some(SCHEDULE));
    let created_over = |tree: &Tree, reads: Vec<Entry>, what: &str| {
        let fake = Fake::new(reads);
        let e = create(tree, &fake, &spec).expect_err(what);
        assert!(matches!(e, Error::ConcurrentChange { .. }), "{what}: {e:?}");
        fake.assert_spent(what);
        assert_eq!(text_at(tree, false, ID), plists_of(&spec).job, "{what}: the job stays");
    };
    let unloaded = || vec![print(timer_target(), UNLOADED, ""), print(job_label(), UNLOADED, "")];

    let tree = Tree::new();
    tree.put(false, &timer_name(), "a stranger's file\n");
    created_over(&tree, unloaded(), "a stranger's file");
    assert_eq!(text_at(&tree, false, &timer_name()), "a stranger's file\n");

    let tree = Tree::new();
    std::fs::create_dir(at(&tree, false, &timer_name())).unwrap();
    created_over(&tree, unloaded(), "a directory");

    let tree = Tree::new();
    tree.put(false, &timer_name(), plists_of(&spec).timer.unwrap());
    created_over(&tree, unloaded(), "a timer another install wrote");

    let tree = Tree::new();
    tree.put(false, &timer_name(), "a stranger's file\n");
    created_over(
        &tree,
        vec![
            print(timer_target(), LOADED, ""),
            bootout(timer_target()),
            print(timer_target(), UNLOADED, ""),
            print(job_label(), UNLOADED, ""),
        ],
        "a stranger's file after a label was booted out",
    );
}

/// A job whose timer was not written (a failure after the job) is ours, and an `Update` that writes the
/// timer, never a `Conflict`.
#[skuld::test]
fn a_job_without_a_timer_is_an_update_that_writes_the_timer() {
    let tree = Tree::new();
    let spec = task_spec(Some(SCHEDULE));
    tree.put(false, ID, plists_of(&spec).job);
    assert!(
        matches!(decided(&tree, &spec), Outcome::Update { .. }),
        "a job without its timer is an update, not a conflict"
    );
    let fake = Fake::new([print(job_label(), UNLOADED, ""), print(timer_target(), UNLOADED, "")]);
    rewrite(&tree, &fake, &spec).expect("an update writes the missing timer");
    fake.assert_spent("the update reads both labels");
    assert_eq!(text_at(&tree, false, &timer_name()), plists_of(&spec).timer.unwrap());
    assert!(matches!(decided(&tree, &spec), Outcome::UpToDate));
}

/// A timer taken by another install of goetia's between the read and the write is a change to re-run
/// over, not a stranger's file.
#[skuld::test]
fn a_timer_another_install_wrote_is_a_concurrent_change() {
    let tree = Tree::new();
    let spec = task_spec(Some(SCHEDULE));
    let taken = at(&tree, false, &timer_name());
    let theirs = plists_of(&spec).timer.unwrap();
    let fake = Fake::new([
        print(timer_target(), UNLOADED, "").then(move || std::fs::write(taken, theirs).unwrap()),
        print(job_label(), UNLOADED, ""),
    ]);

    let e = create(&tree, &fake, &spec).expect_err("the timer's name was taken");

    assert!(matches!(e, Error::ConcurrentChange { .. }), "{e:?}");
}

// Update ==============================================================================================================

/// A job from one install and a timer from another are each as their own metadata would regenerate
/// them, so installing over them is an `Update`, and needs no `--force`.
#[skuld::test]
fn job_b_beside_timer_a_updates_without_force() {
    let tree = Tree::new();
    let (a, b, new) = (command("/bin/echo"), command("/bin/false"), command("/bin/cat"));
    tree.put(false, ID, plists_of(&b).job);
    tree.put(false, &timer_name(), plists_of(&a).timer.unwrap());

    assert!(matches!(decided(&tree, &new), Outcome::Update { .. }));
    let fake = Fake::new([print(job_label(), UNLOADED, ""), print(timer_target(), UNLOADED, "")]);
    rewrite(&tree, &fake, &new).expect("an update");

    fake.assert_spent("nothing is loaded");
    let plists = plists_of(&new);
    assert_eq!(text_at(&tree, false, ID), plists.job);
    assert_eq!(text_at(&tree, false, &timer_name()), plists.timer.unwrap());
}

/// Retyping a service whose neighbour at the timer's name is a stranger's: the timer is created first
/// and refuses, so nothing has changed.
#[skuld::test]
fn a_foreign_file_at_the_timer_path_refuses_with_nothing_changed() {
    let tree = Tree::new();
    let service = plists_of(&service_spec());
    tree.put(false, ID, &service.job);
    tree.put(false, &timer_name(), "a stranger's file\n");
    let fake = Fake::new([print(job_label(), UNLOADED, ""), print(timer_target(), UNLOADED, "")]);

    let recovery = refused_as_foreign(rewrite(&tree, &fake, &task_spec(Some(SCHEDULE))));

    assert!(recovery.hint.text().contains(&timer_name()), "{recovery:?}");
    fake.assert_spent("nothing but the two reads was sent");
    assert_eq!(text_at(&tree, false, ID), service.job, "the job was not replaced");
    assert_eq!(text_at(&tree, false, &timer_name()), "a stranger's file\n");
}

/// A schedule edit changes only what the timer holds: a run in flight is not asked about, and the job
/// is neither booted out nor reloaded.
#[skuld::test]
fn a_schedule_edit_leaves_a_run_in_flight_alone() {
    let tree = Tree::new();
    installed(&tree, &task(ID, vec!["/bin/true".into()], Some(SCHEDULE)), true);
    let new = task(ID, vec!["/bin/true".into()], Some("45 4 * * *"));
    let fake = Fake::new([
        print(job_label(), LOADED, BUSY),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
        bootstrap(&at(&tree, true, &timer_name())),
    ]);

    rewrite(&tree, &fake, &new).expect("a schedule edit over a run in flight");

    fake.assert_spent("only the timer went out and came back");
    let plists = plists_of(&new);
    assert_eq!(
        text_at(&tree, true, ID),
        plists.job,
        "the job's metadata names the new schedule"
    );
    assert_eq!(text_at(&tree, true, &timer_name()), plists.timer.unwrap());
}

/// A timer label launchd holds after its file was removed by hand is a definition goetia did not write:
/// where an install gives the task a schedule it goes out before the new timer's file is created, so
/// that the new timer is loaded in its place and the stale one stops firing.
#[skuld::test]
fn an_install_that_adds_a_schedule_replaces_a_timer_label_whose_file_is_gone() {
    let tree = Tree::new();
    installed(&tree, &task_spec(None), true);
    let new = task_spec(Some(SCHEDULE));
    let timer_in = at(&tree, true, &timer_name());
    let absent = timer_in.clone();
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()).then(move || assert!(!absent.exists(), "the stray goes before the new timer is made")),
        print(timer_target(), UNLOADED, ""),
        bootstrap(&timer_in),
    ]);

    rewrite(&tree, &fake, &new).expect("an update");

    fake.assert_spent("the stray timer went out and the new one was loaded; the job was left alone");
    assert_eq!(text_at(&tree, true, &timer_name()), plists_of(&new).timer.unwrap());
}

/// A change to the job over a run in flight is refused with the task's wording, the timer armed again
/// first, and nothing is replaced.
#[skuld::test]
fn a_command_edit_over_a_running_task_is_loaded_job_of_kind_task_and_rearms_the_timer() {
    let tree = Tree::new();
    let old = installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let fake = Fake::new([
        print(job_label(), LOADED, BUSY),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, BUSY),
        bootstrap(&at(&tree, true, &timer_name())),
    ]);

    let e = rewrite(&tree, &fake, &command("/bin/false")).expect_err("a run is in flight");

    assert!(
        matches!(
            e,
            Error::LoadedJob {
                kind: DaemonKind::Task,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(e.to_string().contains("has a run in flight"), "{e}");
    fake.assert_spent("the timer is armed again after the refusal");
    assert_eq!(text_at(&tree, true, ID), old.job);
    assert_eq!(text_at(&tree, true, &timer_name()), old.timer.unwrap());
}

/// A failure after the timer went out, other than the refusal, says the timer is not loaded and that
/// re-running install loads it.
#[skuld::test]
fn a_failure_after_the_timer_went_out_names_the_timer_and_says_to_rerun() {
    let tree = Tree::new();
    let old = installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, IDLE),
        reply(&["bootout", &job_label()], exited(5, "", "boom")),
    ]);

    let e = rewrite(&tree, &fake, &command("/bin/false")).expect_err("the job's bootout failed");

    assert!(matches!(e, Error::Step { .. }), "{e:?}");
    assert_eq!(
        e.to_string(),
        format!(
            "`{ID}`'s timer (`{}`) is not loaded: it was booted out, and this install failed before loading it again",
            timer_name()
        )
    );
    assert_eq!(e.hints(), [Hint::new("Install again")]);
    assert!(matches!(e.cause(), Error::Command { .. }), "{e:?}");
    fake.assert_spent("the install stopped at the failed bootout");
    assert_eq!(text_at(&tree, true, ID), old.job);
}

/// A failure after both plists were replaced leaves files that match the spec, so another install finds
/// nothing to change and loads nothing: the headline sends the user to `enable`, which loads what is
/// missing, not to a re-run.
#[skuld::test]
fn a_failed_load_after_the_plists_were_replaced_says_to_enable_not_to_rerun_install() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let new = command("/bin/false");
    let mut script = armed_edit(&tree);
    script.truncate(script.len() - 2);
    script.push(reply(
        &["bootstrap", "system", at(&tree, true, ID).to_str().unwrap()],
        exited(5, "", "boom"),
    ));
    let fake = Fake::new(script);

    let e = rewrite(&tree, &fake, &new).expect_err("the job's bootstrap failed");

    assert!(matches!(e, Error::Step { .. }), "{e:?}");
    assert_eq!(
        e.to_string(),
        format!(
            "`{ID}`'s timer (`{}`) is not loaded: it was booted out, and this install failed before loading it again. \
             The plists are already replaced, so another install would find nothing to change",
            timer_name()
        )
    );
    assert_eq!(e.hints(), [Hint::new(format!("Run `goetia daemon enable {ID}`"))]);
    fake.assert_spent("the install stopped at the failed bootstrap");
    let plists = plists_of(&new);
    assert_eq!(text_at(&tree, true, ID), plists.job);
    assert_eq!(text_at(&tree, true, &timer_name()), plists.timer.unwrap());
    assert!(
        matches!(decided(&tree, &new), Outcome::UpToDate),
        "a second install is up to date, which is why the advice is `enable`"
    );
}

/// A load that fails after the plists were replaced and the timer went out of the way says what is not loaded.
#[skuld::test]
fn a_failed_load_names_what_is_not_loaded_and_says_to_enable() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let mut script = armed_edit(&tree);
    script.pop();
    script.push(reply(
        &["bootstrap", "system", at(&tree, true, &timer_name()).to_str().unwrap()],
        exited(5, "", "boom"),
    ));
    let e = rewrite(&tree, &Fake::new(script), &command("/bin/false")).expect_err("the timer's bootstrap failed");
    assert_eq!(
        e.to_string(),
        format!(
            "the plists of `{ID}` were replaced, but launchd could not load `{}`",
            timer_name()
        )
    );
    assert_eq!(e.hints(), [Hint::new(format!("Run `goetia daemon enable {ID}`"))]);
}

/// The same advice only once every file is written: a failure while the timer's replacement is still
/// to come leaves a timer that differs, which an install does load.
#[skuld::test]
fn a_failure_before_the_timer_was_replaced_still_says_to_rerun_install() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    // After the job is replaced, the timer's path becomes a directory the new timer cannot replace.
    let timer = at(&tree, true, &timer_name());
    let obstruct = move || {
        std::fs::remove_file(&timer).unwrap();
        std::fs::create_dir(&timer).unwrap();
        std::fs::write(timer.join("occupied"), "").unwrap();
    };
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, IDLE),
        bootout(job_label()),
        print(job_label(), UNLOADED, "").then(obstruct),
    ]);

    let e = rewrite(&tree, &fake, &command("/bin/false")).expect_err("the timer cannot be replaced");

    assert_eq!(e.hints(), [Hint::new("Install again")]);
}

/// An uninstall that fails after the timer went out says so as an uninstall: the remedy is to run it
/// again, and re-running install would be the wrong one.
#[skuld::test]
fn a_failed_uninstall_after_the_timer_went_out_says_to_rerun_uninstall() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
        reply(&["bootout", &job_label()], exited(5, "", "boom")),
    ]);

    let e = uninstall(&tree, &fake).expect_err("the job's bootout failed");

    assert!(matches!(e, Error::Step { .. }), "{e:?}");
    assert_eq!(
        e.to_string(),
        format!(
            "`{ID}`'s timer (`{}`) is not loaded: it was booted out, and this uninstall failed before its plist was \
             removed",
            timer_name()
        )
    );
    assert_eq!(e.hints(), [Hint::new("Run the command again")]);
    assert!(matches!(e.cause(), Error::Command { .. }), "{e:?}");
    assert!(
        exists(&tree, true, ID) && exists(&tree, true, &timer_name()),
        "nothing was removed"
    );
}

/// A timer label with no plist is not a timer of ours that is waiting to be loaded again: a later
/// error goes out bare, with no note of the stray's bootout and no claim that the timer is unloaded.
#[skuld::test]
fn a_later_error_after_a_stray_timer_label_went_out_is_bare() {
    let tree = Tree::new();
    installed(&tree, &task_spec(None), true);
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, IDLE),
        reply(&["bootout", &job_label()], exited(5, "", "boom")),
    ]);

    let e = rewrite(&tree, &fake, &task(ID, vec!["/bin/false".into()], None)).expect_err("the job's bootout failed");

    assert!(matches!(e, Error::Command { .. }), "{e:?}");
    fake.assert_spent("the install stopped at the failed bootout");
}

/// An update that changes nothing still makes the directories the spec names, as it always did.
#[skuld::test(labels = [ELEVATED])]
fn an_update_with_nothing_to_change_still_makes_the_specs_directories(#[fixture(root_dirs)] _root: &()) {
    let tree = Tree::new();
    // Under `/tmp`, which root owns on every host: directories are made only where root's own are.
    let root = tempfile::Builder::new()
        .prefix("goetia-cwd-")
        .tempdir_in("/tmp")
        .expect("a directory under /tmp");
    let cwd = root.path().join("kept-cwd");
    let user = nix::unistd::User::from_uid(nix::unistd::getuid())
        .unwrap()
        .expect("the current user has an account")
        .name;
    let DaemonSpec::Task(task) = task_spec(Some(SCHEDULE)) else {
        unreachable!("`task_spec` builds a task");
    };
    let mut fields = task.into_fields();
    fields.common.cwd = Some(cwd.clone());
    fields.common.user = User::Name(user);
    let spec = DaemonSpec::from(TaskSpec::new(fields).unwrap());
    let rendered = manager(&Fake::new([])).render(&spec).unwrap();
    tree.put(false, ID, &rendered.job);
    tree.put(false, &timer_name(), rendered.timer.as_deref().unwrap());
    let fake = Fake::new([print(job_label(), UNLOADED, ""), print(timer_target(), UNLOADED, "")]);

    let mut created = CreatedDirs::under(vec![root.path().to_path_buf()]);
    rewrite_making(
        &tree,
        &fake,
        &spec,
        &mut reserved(&manager(&fake), Step::Install),
        &mut created,
    )
    .expect("an update with nothing to change");

    fake.assert_spent("only the two reads");
    assert!(cwd.is_dir(), "the directory the spec names was made");
}

/// An install that finds the definition up to date makes the directories the spec names again, as a write
/// does: the `cwd` and the log's directory a job needs at launch, once they were deleted.
#[skuld::test(labels = [ELEVATED])]
fn an_up_to_date_install_makes_a_deleted_cwd_and_log_directory_again(#[fixture(root_dirs)] _root: &()) {
    let tree = Tree::new();
    // Under `/tmp`, which root owns on every host: directories are made only where root's own are.
    let root = tempfile::Builder::new()
        .prefix("goetia-cwd-")
        .tempdir_in("/tmp")
        .expect("a directory under /tmp");
    let cwd = root.path().join("work");
    let logs = root.path().join("logs");
    let DaemonSpec::Task(task) = task_spec(Some(SCHEDULE)) else {
        unreachable!("`task_spec` builds a task");
    };
    let mut fields = task.into_fields();
    fields.common.cwd = Some(cwd.clone());
    fields.common.logs = Some(logs.join("out.log"));
    fields.common.user = User::Root;
    let spec = DaemonSpec::from(TaskSpec::new(fields).unwrap());
    let rendered = installed(&tree, &spec, true);
    let snapshot = marked(tree.read());
    let fake = Fake::new([]);
    let mgr = manager(&fake);

    for round in ["first", "after a deletion"] {
        let mut created = CreatedDirs::under(vec![root.path().to_path_buf()]);

        mgr.ensure_beside(
            &spec,
            &rendered,
            &snapshot,
            &mut created,
            &mut reserved(&mgr, Step::Install),
        )
        .unwrap_or_else(|e| panic!("{round}: {e}"));

        assert!(cwd.is_dir() && logs.is_dir(), "{round}");
        created.settle(|| crate::backend::Standing::Yes);
        std::fs::remove_dir(&cwd).unwrap();
        std::fs::remove_dir(&logs).unwrap();
    }
    fake.assert_spent("it sends launchd nothing");
}

/// `spec` run as `user` in `cwd`.
fn in_cwd(spec: DaemonSpec, cwd: &Path, user: User) -> DaemonSpec {
    let DaemonSpec::Task(task) = spec else {
        unreachable!("`task_spec` builds a task");
    };
    let mut fields = task.into_fields();
    fields.common.cwd = Some(cwd.to_path_buf());
    fields.common.user = user;
    DaemonSpec::from(TaskSpec::new(fields).unwrap())
}

/// Every refusal about the spec's directories comes before the first action: an update whose `cwd` is
/// refused (it does not exist and is under no root) sends launchd nothing, so the timer it would have
/// booted out is still loaded.
#[skuld::test]
fn an_update_whose_directories_are_refused_sends_launchd_nothing() {
    let tree = Tree::new();
    let old = installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let fake = Fake::new([]);
    let spec = in_cwd(
        task_spec(Some(SCHEDULE)),
        Path::new("/goetia-no-such-root/cwd"),
        User::Root,
    );

    let e = rewrite(&tree, &fake, &spec).expect_err("the cwd is made under no root");

    assert!(matches!(e, Error::DirectoryRefused { .. }), "{e:?}");
    fake.assert_spent("a refused update sends nothing");
    assert_eq!(text_at(&tree, true, ID), old.job);
    assert_eq!(text_at(&tree, true, &timer_name()), old.timer.unwrap());
}

/// What `plan_parent_dirs` makes of a service that logs to `logs` and runs as `uid`, with `system` as its
/// one root. No account is looked up: the plan is given it.
fn planned_for(uid: u32, logs: &Path, system: PathBuf) -> Result<()> {
    let mut fields = service_fields(service_spec());
    fields.common.logs = Some(logs.to_path_buf());
    let spec = DaemonSpec::from(ServiceSpec::new(fields).unwrap());
    let account = Account {
        name: if uid == 0 { "root" } else { "daemon" }.to_string(),
        uid: nix::unistd::Uid::from_raw(uid),
        gid: nix::unistd::Gid::from_raw(uid),
    };
    plan_parent_dirs(&spec, &account, &CreatedDirs::under(vec![system])).map(|_| ())
}

/// launchd opens `StandardOutPath` as the job's user, which for a job that runs as root is root: it
/// follows a symlink there, as systemd's `append:` does, so a log directory an account can write is
/// refused for such a job, with every refusal about the directories before anything is made.
#[skuld::test(labels = [ELEVATED])]
fn a_log_directory_an_account_can_write_is_refused_for_a_job_that_runs_as_root(#[fixture(root_dirs)] _root: &()) {
    let layout = Layout::new();
    let dir = layout.system().join("logs");
    std::fs::create_dir(&dir).unwrap();
    give_to_a_stranger(&dir);

    let e = planned_for(0, &dir.join("out.log"), layout.system()).expect_err("an account can write the directory");

    let Error::DirectoryRefused { why, .. } = &e else {
        panic!("expected a refused directory, got {e:?}");
    };
    assert!(
        why.contains(dir.to_str().unwrap()) && why.contains("root's open of the log"),
        "{why}"
    );
}

/// A job that runs as another user has its log opened as that user: what the user can do with the
/// directory it can do through its own open, so nothing is refused.
#[skuld::test(labels = [ELEVATED])]
fn the_same_log_directory_is_accepted_for_a_job_that_runs_as_another_user(#[fixture(root_dirs)] _root: &()) {
    let layout = Layout::new();
    let dir = layout.system().join("logs");
    std::fs::create_dir(&dir).unwrap();
    give_to_a_stranger(&dir);

    planned_for(1, &dir.join("out.log"), layout.system()).expect("launchd opens the log as the job's user");
}

#[skuld::test(labels = [ELEVATED])]
fn a_log_directory_only_root_can_change_is_accepted_for_a_job_that_runs_as_root(#[fixture(root_dirs)] _root: &()) {
    let layout = Layout::new();
    let dir = layout.system().join("logs");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::set_permissions(layout.system(), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    planned_for(0, &dir.join("out.log"), layout.system()).expect("only root can change it");
}

/// uid 0 is handed nothing: a directory made for a task that runs as root keeps the group it was made
/// with (a new directory takes its parent's), where `chown(0, 0)` would make it wheel's.
#[skuld::test(labels = [ELEVATED])]
fn the_cwd_of_a_task_that_runs_as_root_keeps_the_group_it_was_made_with(#[fixture(root_dirs)] _root: &()) {
    let tree = Tree::new();
    let root = tempfile::Builder::new()
        .prefix("goetia-cwd-")
        .tempdir_in("/tmp")
        .expect("a directory under /tmp");
    // A group other than wheel, which the directories made below take from it.
    let group = nix::unistd::Gid::from_raw(1);
    nix::unistd::chown(root.path(), None, Some(group)).expect("give the directory to a group");
    let control = root.path().join("control");
    std::fs::create_dir(&control).unwrap();
    let gid = |path: &Path| std::os::unix::fs::MetadataExt::gid(&std::fs::metadata(path).unwrap());
    assert_eq!(
        gid(&control),
        group.as_raw(),
        "a directory takes its parent's group here"
    );
    let cwd = root.path().join("root-cwd");
    let spec = in_cwd(task_spec(Some(SCHEDULE)), &cwd, User::Root);
    let rendered = manager(&Fake::new([])).render(&spec).unwrap();
    tree.put(false, ID, &rendered.job);
    tree.put(false, &timer_name(), rendered.timer.as_deref().unwrap());
    let fake = Fake::new([print(job_label(), UNLOADED, ""), print(timer_target(), UNLOADED, "")]);
    let mut created = CreatedDirs::under(vec![root.path().to_path_buf()]);

    rewrite_making(
        &tree,
        &fake,
        &spec,
        &mut reserved(&manager(&fake), Step::Install),
        &mut created,
    )
    .expect("an update with nothing to change");

    assert_eq!(gid(&cwd), group.as_raw(), "nothing was handed over");
}

/// The directory a task's account is to own is the account's by the time the write that can load the
/// definition starts: a job that runs then finds its `cwd` in its final state. One a failed install
/// made is taken back while it is still empty.
#[skuld::test(labels = [ELEVATED])]
fn the_cwd_is_the_accounts_before_the_definition_can_run(#[fixture(root_dirs)] _root: &()) {
    let tree = Tree::new();
    let root = tempfile::Builder::new()
        .prefix("goetia-cwd-")
        .tempdir_in("/tmp")
        .expect("a directory under /tmp");
    let cwd = root.path().join("handed-cwd");
    // `daemon` is uid 1, an account every macOS host has that is not root.
    let DaemonSpec::Task(task) = task_spec(Some(SCHEDULE)) else {
        unreachable!("`task_spec` builds a task");
    };
    let mut fields = task.into_fields();
    fields.common.cwd = Some(cwd.clone());
    fields.common.user = User::Name("daemon".to_string());
    let spec = DaemonSpec::from(TaskSpec::new(fields).unwrap());
    let rendered = manager(&Fake::new([])).render(&spec).unwrap();
    tree.put(false, ID, &rendered.job);
    tree.put(false, &timer_name(), rendered.timer.as_deref().unwrap());
    let fake = Fake::new([print(job_label(), UNLOADED, ""), print(timer_target(), UNLOADED, "")]);
    let mut created = CreatedDirs::under(vec![root.path().to_path_buf()]);

    rewrite_making(
        &tree,
        &fake,
        &spec,
        &mut reserved(&manager(&fake), Step::Install),
        &mut created,
    )
    .expect("an update with nothing to change");
    let owner = |path: &std::path::Path| std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(path).unwrap());
    assert_eq!(owner(&cwd), 1, "the account's when the directories are made");

    created.settle(|| crate::backend::Standing::No);
    drop(created);
    assert!(!cwd.exists(), "taken back with the definition that never stood");
}

/// A timer label launchd holds with no plist of ours (removed by hand, or a stranger's) is booted out
/// first; a refusal for a run in flight then has nothing to load it from, and goes out as is, loading no
/// path that is not there.
#[skuld::test]
fn a_busy_job_beside_a_timer_label_with_no_timer_file_is_refused_without_a_panic() {
    let tree = Tree::new();
    let old = installed(&tree, &task_spec(None), true);
    let fake = Fake::new([
        print(job_label(), LOADED, BUSY),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, BUSY),
    ]);

    let e = rewrite(&tree, &fake, &task(ID, vec!["/bin/false".into()], None)).expect_err("a run is in flight");

    assert!(
        matches!(
            e,
            Error::LoadedJob {
                kind: DaemonKind::Task,
                ..
            }
        ),
        "{e:?}"
    );
    fake.assert_spent("nothing is loaded again: there is no file to load");
    assert_eq!(text_at(&tree, true, ID), old.job);
}

/// A `print` that shows `state = running` and no pid is a run in flight, as launchd reports it.
#[skuld::test]
fn a_running_state_with_no_pid_is_a_run_in_flight() {
    let tree = Tree::new();
    let old = installed(&tree, &task_spec(Some(SCHEDULE)), false);
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, "\tstate = running\n"),
    ]);

    let e = rewrite(&tree, &fake, &command("/bin/false")).expect_err("a run is in flight");

    assert!(
        matches!(
            e,
            Error::LoadedJob {
                kind: DaemonKind::Task,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(e.to_string().contains("has a run in flight"), "{e}");
    fake.assert_spent("nothing is booted out");
    assert_eq!(text_at(&tree, false, ID), old.job);
}

/// A `print` state goetia does not recognise is refused, and not called a run in flight.
#[skuld::test]
fn a_state_launchd_does_not_show_is_not_reported_as_a_run_in_flight() {
    let tree = Tree::new();
    let old = installed(&tree, &task_spec(Some(SCHEDULE)), false);
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, "\tstate = someday-new-apple-state\n"),
    ]);

    let e = rewrite(&tree, &fake, &command("/bin/false")).expect_err("a state that is not known");

    let report = e.report().to_string();
    assert!(matches!(e, Error::Step { .. }), "{e:?}");
    assert!(!report.contains("run in flight"), "{report}");
    let shown = Shown::State(Some("someday-new-apple-state".to_string())).describe(State::Unknown);
    assert!(report.contains(&shown), "{report}");
    assert!(
        report.starts_with(&format!(
            "the changed plists of `{ID}` were not installed, and the installed ones are unchanged: "
        )),
        "{report}"
    );
    assert_eq!(e.hints(), [Hint::new("Install again")]);
    fake.assert_spent("nothing is booted out");
    assert_eq!(text_at(&tree, false, ID), old.job);
}

/// A start launchd has accepted and not yet forked shows no pid, and is a run in flight as `stop` has it.
#[skuld::test]
fn a_queued_start_is_a_run_in_flight() {
    let tree = Tree::new();
    let old = installed(&tree, &task_spec(Some(SCHEDULE)), false);
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, "\tstate = spawn scheduled\n"),
    ]);

    let e = rewrite(&tree, &fake, &command("/bin/false")).expect_err("a start is queued");

    assert!(
        matches!(
            e,
            Error::LoadedJob {
                kind: DaemonKind::Task,
                ..
            }
        ),
        "{e:?}"
    );
    fake.assert_spent("nothing is booted out");
    assert_eq!(text_at(&tree, false, ID), old.job);
}

/// A `print` that failed is worded as `stop` words it, as a read that failed and not as a state goetia
/// does not recognise.
#[skuld::test]
fn a_print_that_failed_is_worded_as_a_failed_read() {
    let tree = Tree::new();
    let old = installed(&tree, &task_spec(Some(SCHEDULE)), false);
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), 5, ""),
    ]);

    let e = rewrite(&tree, &fake, &command("/bin/false")).expect_err("a read that failed");

    let report = e.report().to_string();
    assert!(matches!(e, Error::Step { .. }), "{e:?}");
    assert!(report.contains(&Shown::Failed.describe(State::Unknown)), "{report}");
    assert!(!report.contains("does not know"), "{report}");
    assert!(
        report.starts_with(&format!(
            "the changed plists of `{ID}` were not installed, and the installed ones are unchanged: "
        )),
        "{report}"
    );
    assert_eq!(e.hints(), [Hint::new("Install again")]);
    fake.assert_spent("nothing is booted out");
    assert_eq!(text_at(&tree, false, ID), old.job);
}

/// A refused update leaves none of the new spec's directories: the `cwd` is one the install could
/// make, so the refusal for a run in flight takes it back with the install.
#[skuld::test(labels = [ELEVATED])]
fn a_refused_update_leaves_none_of_the_specs_directories(#[fixture(root_dirs)] _root: &()) {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), false);
    // Under `/tmp`, which root owns on every host: directories are made only where root's own are.
    let root = tempfile::Builder::new()
        .prefix("goetia-cwd-")
        .tempdir_in("/tmp")
        .expect("a directory under /tmp");
    let cwd = root.path().join("new-cwd");
    let DaemonSpec::Task(task) = command("/bin/false") else {
        unreachable!("`command` builds a task");
    };
    let mut fields = task.into_fields();
    fields.common.cwd = Some(cwd.clone());
    let spec = DaemonSpec::from(TaskSpec::new(fields).unwrap());
    let fake = Fake::new([
        print(job_label(), LOADED, BUSY),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, BUSY),
    ]);

    let mut created = CreatedDirs::under(vec![root.path().to_path_buf()]);
    let e = rewrite_making(
        &tree,
        &fake,
        &spec,
        &mut reserved(&manager(&fake), Step::Install),
        &mut created,
    )
    .expect_err("a run is in flight");

    assert!(
        matches!(
            e,
            Error::LoadedJob {
                kind: DaemonKind::Task,
                ..
            }
        ),
        "{e:?}"
    );
    drop(created);
    assert!(!cwd.exists(), "the install took back what it made");
}

/// The directories are made before the first action that changes what launchd holds, so a refusal
/// `make` can still give (a name another install took meanwhile) leaves the loaded timer loaded.
#[skuld::test(labels = [ELEVATED])]
fn an_update_whose_directories_are_refused_at_making_leaves_the_timer_loaded(#[fixture(root_dirs)] _root: &()) {
    let tree = Tree::new();
    let old = installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let root = tempfile::Builder::new()
        .prefix("goetia-cwd-")
        .tempdir_in("/tmp")
        .expect("a directory under /tmp");
    let cwd = root.path().join("taken-cwd");
    // Dropping the schedule boots the timer out first. The name is taken after the directory was
    // planned and before it is made: the read of the timer's label is between them.
    let spec = in_cwd(task_spec(None), &cwd, User::Root);
    let taken = cwd.clone();
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), LOADED, "").then(move || std::fs::create_dir(&taken).unwrap()),
    ]);
    let mut created = CreatedDirs::under(vec![root.path().to_path_buf()]);

    let e = rewrite_making(
        &tree,
        &fake,
        &spec,
        &mut reserved(&manager(&fake), Step::Install),
        &mut created,
    )
    .expect_err("the name is taken");

    assert!(matches!(e, Error::DirectoryRefused { .. }), "{e:?}");
    fake.assert_spent("only the two reads: the timer was not booted out");
    assert_eq!(text_at(&tree, true, ID), old.job);
    assert_eq!(text_at(&tree, true, &timer_name()), old.timer.unwrap());
}

/// A stranger's file at the timer's name is a refusal whatever it is: a binary plist, bytes that are not
/// UTF-8, or not a file at all, as the read table has it.
#[skuld::test]
fn a_strangers_file_of_any_shape_at_the_timer_path_is_refused_as_foreign() {
    type Put = fn(&Tree);
    let shapes: [(&str, Put); 3] = [
        ("a binary plist", |tree| {
            tree.put(false, &timer_name(), b"bplist00\0\0\0")
        }),
        ("bytes that are not UTF-8", |tree| {
            tree.put(false, &timer_name(), [0xffu8, 0xfe, 0x00, 0xc3])
        }),
        ("a directory", |tree| {
            std::fs::create_dir(at(tree, false, &timer_name())).unwrap()
        }),
    ];
    for (what, put) in shapes {
        let tree = Tree::new();
        tree.put(false, ID, &plists_of(&service_spec()).job);
        put(&tree);
        let fake = Fake::new([print(job_label(), UNLOADED, ""), print(timer_target(), UNLOADED, "")]);

        let recovery = refused_as_foreign(rewrite(&tree, &fake, &task_spec(Some(SCHEDULE))));

        assert!(recovery.hint.text().contains(&timer_name()), "{what}: {recovery:?}");
    }
}

/// An idle job that launchd holds is booted out (and waited for) before it is replaced; a task that is
/// not armed is not loaded again.
#[skuld::test]
fn a_command_edit_over_an_idle_loaded_job_boots_it_out_first() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), false);
    let new = command("/bin/false");
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, IDLE),
        bootout(job_label()),
        print(job_label(), UNLOADED, ""),
    ]);

    rewrite(&tree, &fake, &new).expect("an edit over an idle job");

    fake.assert_spent("the job is checked, booted out and waited for; nothing is loaded again");
    assert_eq!(text_at(&tree, false, ID), plists_of(&new).job);
}

#[skuld::test]
fn an_armed_task_is_bootstrapped_job_then_timer_after_an_edit() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let new = command("/bin/false");
    let fake = Fake::new(armed_edit(&tree));

    rewrite(&tree, &fake, &new).expect("an edit of an armed task");

    fake.assert_spent("both come back, the job first");
    let plists = plists_of(&new);
    assert_eq!(text_at(&tree, true, ID), plists.job);
    assert_eq!(text_at(&tree, true, &timer_name()), plists.timer.unwrap());
}

/// An update's longest path: both labels loaded, the timer out, the job idle and out, then both loaded
/// again, the job before the timer.
fn armed_edit(tree: &Tree) -> Vec<Entry> {
    vec![
        print(job_label(), LOADED, IDLE),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, IDLE),
        bootout(job_label()),
        print(job_label(), UNLOADED, ""),
        bootstrap(&at(tree, true, ID)),
        bootstrap(&at(tree, true, &timer_name())),
    ]
}

#[skuld::test]
fn a_disarmed_edited_task_is_left_unloaded() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), false);
    let new = command("/bin/false");
    let fake = Fake::new([print(job_label(), UNLOADED, ""), print(timer_target(), UNLOADED, "")]);

    rewrite(&tree, &fake, &new).expect("an edit of a staged task");

    fake.assert_spent("only the two reads: nothing is loaded");
    assert_eq!(text_at(&tree, false, ID), plists_of(&new).job);
}

/// A service made a task leaves boot enrolment: its job is moved to staging before it is replaced, so it
/// does not start at boot as a task nobody armed.
#[skuld::test]
fn retyping_a_service_to_a_task_leaves_no_boot_enrolment() {
    let tree = Tree::new();
    tree.put(true, ID, plists_of(&service_spec()).job);
    let new = task_spec(Some(SCHEDULE));
    let fake = Fake::new([print(job_label(), UNLOADED, ""), print(timer_target(), UNLOADED, "")]);

    rewrite(&tree, &fake, &new).expect("a retype");

    fake.assert_spent("nothing is loaded, so nothing is booted out or loaded");
    let plists = plists_of(&new);
    assert!(!exists(&tree, true, ID), "no plist is left in the enabled directory");
    assert_eq!(text_at(&tree, false, ID), plists.job);
    assert_eq!(text_at(&tree, false, &timer_name()), plists.timer.unwrap());
}

/// A job whose metadata will not decode, beside a timer of goetia's, is a task as every verb reads it
/// ([`Plist::kind`]): an update is no retype, so the job stays where it is enabled and both are loaded.
#[skuld::test]
fn an_update_over_a_damaged_job_beside_a_timer_is_no_retype() {
    let tree = Tree::new();
    let spec = task_spec(Some(SCHEDULE));
    let plists = plists_of(&spec);
    tree.put(true, ID, damaged(&plists.job));
    tree.put(true, &timer_name(), plists.timer.as_ref().unwrap());
    let fake = Fake::new([
        print(job_label(), UNLOADED, ""),
        print(timer_target(), UNLOADED, ""),
        bootstrap(&at(&tree, true, ID)),
        bootstrap(&at(&tree, true, &timer_name())),
    ]);

    rewrite(&tree, &fake, &spec).expect("an update");

    fake.assert_spent("the job was written back and loaded with its timer");
    assert_eq!(text_at(&tree, true, ID), plists.job);
    assert!(!exists(&tree, false, ID), "the job was not moved to staging");
}

/// A loaded service is refused as it always was, before anything is written.
#[skuld::test]
fn retyping_a_loaded_service_is_loaded_job_of_kind_service() {
    let tree = Tree::new();
    let service = plists_of(&service_spec());
    tree.put(true, ID, &service.job);
    let fake = Fake::new([
        print(job_label(), LOADED, ""),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, ""),
    ]);

    let e = rewrite(&tree, &fake, &task_spec(Some(SCHEDULE))).expect_err("a loaded service");

    assert!(
        matches!(
            e,
            Error::LoadedJob {
                kind: DaemonKind::Service,
                ..
            }
        ),
        "{e:?}"
    );
    fake.assert_spent("the service is read again, and refused");
    assert_eq!(text_at(&tree, true, ID), service.job);
    assert!(!exists(&tree, false, &timer_name()), "the timer was not created");
}

#[skuld::test]
fn retyping_a_task_to_a_service_leaves_no_boot_enrolment() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let new = service_spec();
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
        print(job_label(), LOADED, IDLE),
        bootout(job_label()),
        print(job_label(), UNLOADED, ""),
    ]);

    rewrite(&tree, &fake, &new).expect("a retype");

    fake.assert_spent("the task goes out and nothing is loaded again");
    assert!(!exists(&tree, true, ID), "no plist is left in the enabled directory");
    assert!(!exists(&tree, true, &timer_name()) && !exists(&tree, false, &timer_name()));
    assert_eq!(text_at(&tree, false, ID), plists_of(&new).job);
}

/// The timer is removed before the job is replaced: with the replacement made to fail, the timer is
/// already gone, which leaves a job without a timer and not a timer beside a job that says it has no
/// schedule.
#[skuld::test]
fn dropping_the_schedule_removes_the_timer_before_the_job() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let job = at(&tree, true, ID);
    // After the timer is out, the job's path becomes a directory the new job cannot replace.
    let obstruct = move || {
        std::fs::remove_file(&job).unwrap();
        std::fs::create_dir(&job).unwrap();
        std::fs::write(job.join("occupied"), "").unwrap();
    };
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()).then(obstruct),
        print(timer_target(), UNLOADED, ""),
    ]);

    let e = rewrite(&tree, &fake, &task_spec(None)).expect_err("the job cannot be replaced");

    assert!(matches!(e, Error::Os { .. }), "{e:?}");
    assert!(
        !exists(&tree, true, &timer_name()),
        "the timer was removed before the job was touched"
    );
}

/// A task left with no timer has nothing to arm, so its job leaves the enabled directory: `status` then
/// reports it as not enabled, as systemd does, and `enable` refuses it for the same reason.
#[skuld::test]
fn dropping_the_schedule_of_an_enabled_task_leaves_its_job_staged() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let new = task_spec(None);
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
    ]);

    rewrite(&tree, &fake, &new).expect("dropping the schedule");

    fake.assert_spent("the timer goes out, and nothing is loaded again");
    assert_eq!(text_at(&tree, false, ID), plists_of(&new).job);
    assert!(!exists(&tree, true, ID), "the job left the enabled directory");
    assert!(!exists(&tree, true, &timer_name()) && !exists(&tree, false, &timer_name()));
}

/// A plist removed or moved between the read and the write is a change to re-run over, found before
/// anything is sent that changes a job.
#[skuld::test]
fn a_concurrently_changed_plist_is_a_concurrent_change_error() {
    let tree = Tree::new();
    let old = installed(&tree, &task_spec(Some(SCHEDULE)), false);
    let job = at(&tree, false, ID);
    let gone = job.clone();
    let fake = Fake::new([
        print(job_label(), UNLOADED, "").then(move || std::fs::remove_file(gone).unwrap()),
        print(timer_target(), UNLOADED, ""),
    ]);

    let e = rewrite(&tree, &fake, &command("/bin/false")).expect_err("the job was removed");

    assert!(
        matches!(&e, Error::ConcurrentChange { path: Some(path), .. } if *path == job),
        "{e:?}"
    );
    fake.assert_spent("nothing is sent after the change");
    assert_eq!(text_at(&tree, false, &timer_name()), old.timer.unwrap());
}

// Uninstall ===========================================================================================================

fn uninstall(tree: &Tree, fake: &Fake) -> Result<()> {
    let mgr = manager(fake);
    let snapshot = marked(tree.read());
    mgr.uninstall(snapshot, RunInFlight::Stop, &mut reserved(&mgr, Step::Uninstall))
}

#[skuld::test]
fn uninstall_boots_out_timer_then_job_then_removes_timer_then_job() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let (job, timer) = (at(&tree, true, ID), at(&tree, true, &timer_name()));
    let both_still_there = move || {
        assert!(
            job.exists() && timer.exists(),
            "a file was removed before the job was out"
        )
    };
    let fake = Fake::new([
        print(job_label(), LOADED, IDLE),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
        bootout(job_label()).then(both_still_there.clone()),
        print(job_label(), UNLOADED, "").then(both_still_there),
    ]);

    uninstall(&tree, &fake).expect("an uninstall");

    fake.assert_spent("the timer, then the job");
    assert!(!exists(&tree, true, ID) && !exists(&tree, true, &timer_name()));
}

/// The timer's file goes before the job's: with the timer's removal made to fail, the job is still there.
#[skuld::test]
fn uninstall_removes_the_timer_before_the_job() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), false);
    let timer = at(&tree, false, &timer_name());
    let obstruct = move || {
        std::fs::remove_file(&timer).unwrap();
        std::fs::create_dir(&timer).unwrap();
        std::fs::write(timer.join("occupied"), "").unwrap();
    };
    let fake = Fake::new([
        print(job_label(), UNLOADED, ""),
        print(timer_target(), UNLOADED, "").then(obstruct),
    ]);

    let e = uninstall(&tree, &fake).expect_err("the timer cannot be removed");

    assert!(matches!(e, Error::Os { .. }), "{e:?}");
    assert!(exists(&tree, false, ID), "the job outlives the timer");
}

/// A timer alone at the id is goetia's and unusable; `uninstall` is the way out.
#[skuld::test]
fn uninstall_of_a_timer_only_id_removes_it() {
    let tree = Tree::new();
    tree.put(
        false,
        &timer_name(),
        plists_of(&task_spec(Some(SCHEDULE))).timer.unwrap(),
    );
    let fake = Fake::new([print(job_label(), UNLOADED, ""), print(timer_target(), UNLOADED, "")]);

    uninstall(&tree, &fake).expect("an uninstall of a timer alone");

    fake.assert_spent("both labels are read");
    assert!(!exists(&tree, false, &timer_name()));
}

/// The job's `bootout` ends a run in flight and is waited for: the files go only once the process has.
#[skuld::test]
fn uninstall_of_a_running_armed_task_ends_the_run() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let (job, timer) = (at(&tree, true, ID), at(&tree, true, &timer_name()));
    let both_still_there = move || assert!(job.exists() && timer.exists(), "a file was removed under a run");
    let fake = Fake::new([
        print(job_label(), LOADED, BUSY),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
        bootout(job_label()).then(both_still_there.clone()),
        print(job_label(), LOADED, TEARING_DOWN).then(both_still_there),
        print(job_label(), UNLOADED, ""),
    ]);

    uninstall(&tree, &fake).expect("an uninstall over a run");

    fake.assert_spent("the wait went on until launchd no longer had the job");
    assert!(!exists(&tree, true, ID) && !exists(&tree, true, &timer_name()));
}

// Uninstall, leaving the run alone ====================================================================================

fn leave(tree: &Tree, fake: &Fake) -> Result<()> {
    let mgr = manager(fake);
    let snapshot = marked(tree.read());
    mgr.uninstall(snapshot, RunInFlight::Leave, &mut reserved(&mgr, Step::Uninstall))
}

fn service_restarting(restart: Restart) -> DaemonSpec {
    with_restart(&service_spec(), restart)
}

/// A service's job plist with `KeepAlive` set to `value`, goetia's metadata kept (so it still decodes).
fn with_keep_alive(text: &str, value: &str) -> String {
    let at = text.rfind("</dict>").expect("a plist ends its dict");
    format!("{}\t<key>KeepAlive</key>\n\t{value}\n{}", &text[..at], &text[at..])
}

/// The reads every uninstall of an armed task starts with, and the timer's boot-out: both labels held.
fn armed_reads(job_body: &str) -> Vec<Entry> {
    vec![
        print(job_label(), LOADED, job_body),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
    ]
}

/// A start launchd has accepted and not yet forked.
const ACCEPTED: &str = "\tstate = spawn scheduled\n";

/// What launchd shows of the job when `uninstall --no-stop` reads it, to decide whether a run is in flight.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Shows {
    /// launchd does not hold the label.
    Unheld,
    /// Held, with no process and no start accepted.
    Idle,
    Process,
    Accepted,
}

impl Shows {
    const ALL: [Shows; 4] = [Shows::Unheld, Shows::Idle, Shows::Process, Shows::Accepted];

    fn in_flight(self) -> bool {
        matches!(self, Shows::Process | Shows::Accepted)
    }

    fn held(self) -> bool {
        self != Shows::Unheld
    }

    /// The read of the job that decides.
    fn read(self) -> Entry {
        match self {
            Shows::Unheld => print(job_label(), UNLOADED, ""),
            Shows::Idle => print(job_label(), LOADED, IDLE),
            Shows::Process => print(job_label(), LOADED, BUSY),
            Shows::Accepted => print(job_label(), LOADED, ACCEPTED),
        }
    }
}

/// A kind of job `--no-stop` meets: a task with a timer, or a service of a restart policy.
struct Job {
    what: &'static str,
    spec: DaemonSpec,
    /// Whether launchd keeps the job alive (its plist has a `KeepAlive`).
    kept_alive: bool,
}

impl Job {
    fn is_task(&self) -> bool {
        self.spec.kind() == DaemonKind::Task
    }
}

fn jobs() -> [Job; 4] {
    [
        Job {
            what: "a task",
            spec: task_spec(Some(SCHEDULE)),
            kept_alive: false,
        },
        Job {
            what: "a service that never restarts",
            spec: service_restarting(Restart::Never),
            kept_alive: false,
        },
        Job {
            what: "a service that restarts on failure",
            spec: service_restarting(Restart::OnFailure),
            kept_alive: true,
        },
        Job {
            what: "a service that always restarts",
            spec: service_restarting(Restart::Always),
            kept_alive: true,
        },
    ]
}

/// What an `uninstall` of `job` reads and sends first, launchd showing `shows`, after any read that decides
/// whether a run is left: a task reads which labels launchd holds and boots its timer out where it is held
/// (an armed task's timer is held with its job); a service sends nothing.
fn timer_out(job: &Job, shows: Shows) -> Vec<Entry> {
    if !job.is_task() {
        return Vec::new();
    }
    let timer = if shows.held() { LOADED } else { UNLOADED };
    let mut script = vec![shows.read(), print(timer_target(), timer, "")];
    if shows.held() {
        script.extend([bootout(timer_target()), print(timer_target(), UNLOADED, "")]);
    }
    script
}

/// What an `uninstall` that stops reads and sends for `job` when launchd shows `shows`: [`timer_out`], then
/// the job's boot-out and its wait where launchd holds it (a service's is sent with no read).
fn stopping_script(job: &Job, shows: Shows) -> Vec<Entry> {
    let mut script = timer_out(job, shows);
    if !job.is_task() || shows.held() {
        script.extend([bootout(job_label()), print(job_label(), UNLOADED, "")]);
    }
    script
}

/// What an uninstall that leaves a run in flight reads and sends for `job`: the read that decides, then
/// [`timer_out`], and nothing sent to the job.
fn leaving_script(job: &Job, shows: Shows) -> Vec<Entry> {
    [shows.read()].into_iter().chain(timer_out(job, shows)).collect()
}

/// [`stopping_script`] after the read that decides: what `--no-stop` with no run in flight reads and sends. A
/// task whose timer went out has its job read again, before the job's boot-out, showing `shows` still.
fn deciding_stop_script(job: &Job, shows: Shows) -> Vec<Entry> {
    let mut script = vec![shows.read()];
    script.extend(stopping_script(job, shows));
    if job.is_task() && shows.held() {
        script.insert(1 + timer_out(job, shows).len(), shows.read());
    }
    script
}

/// With no run in flight, `--no-stop` is the plain uninstall, whatever the plist says: the extra calls are the
/// read that decided, before anything, and a task's read again once its timer is out. Each choice is run over
/// the script of the stopping uninstall.
#[skuld::test]
fn with_no_run_in_flight_leave_runs_the_stopping_path() {
    for job in jobs() {
        for shows in [Shows::Unheld, Shows::Idle] {
            let what = format!("{}, {shows:?}", job.what);

            let stopped = Tree::new();
            installed(&stopped, &job.spec, true);
            let fake = Fake::new(stopping_script(&job, shows));
            uninstall(&stopped, &fake).unwrap_or_else(|e| panic!("{what}: {e}"));
            fake.assert_spent(&what);

            let left = Tree::new();
            installed(&left, &job.spec, true);
            let fake = Fake::new(deciding_stop_script(&job, shows));
            leave(&left, &fake).unwrap_or_else(|e| panic!("{what}: {e}"));
            fake.assert_spent(&what);

            for tree in [&stopped, &left] {
                assert!(
                    !exists(tree, true, ID) && !exists(tree, true, &timer_name()),
                    "{what}: files remain"
                );
            }
        }
    }
}

/// An armed task's job is read before anything changes, and, where that read saw no run, again once the timer
/// is out and waited for, before the job's boot-out: whatever goetia's timer starts meanwhile is read before it.
#[skuld::test]
fn a_task_is_read_before_any_change_and_again_once_its_timer_is_out() {
    let head = || {
        vec![
            print(job_label(), LOADED, IDLE),
            print(timer_target(), LOADED, ""),
            bootout(timer_target()),
            print(timer_target(), UNLOADED, ""),
        ]
    };
    let mut plain = vec![Shows::Idle.read()];
    plain.extend(head());
    plain.extend([
        Shows::Idle.read(),
        bootout(job_label()),
        print(job_label(), UNLOADED, ""),
    ]);
    let mut leaving = vec![Shows::Process.read()];
    leaving.extend(head());
    for (decided, script) in [("a plain uninstall", plain), ("a run left", leaving)] {
        let tree = Tree::new();
        installed(&tree, &task_spec(Some(SCHEDULE)), true);
        let fake = Fake::new(script);

        leave(&tree, &fake).unwrap_or_else(|e| panic!("{decided}: {e}"));

        fake.assert_spent(decided);
        assert!(
            !exists(&tree, true, ID) && !exists(&tree, true, &timer_name()),
            "{decided}"
        );
    }
}

/// A run the timer starts between the read that decides and its own boot-out is left: the job, read again once
/// the timer is out, is sent nothing, its label stays loaded, and the files go.
#[skuld::test]
fn a_run_the_timer_starts_after_the_read_is_left() {
    for fired in [Shows::Process, Shows::Accepted] {
        let tree = Tree::new();
        installed(&tree, &task_spec(Some(SCHEDULE)), true);
        let fake = Fake::new(
            [Shows::Idle.read()]
                .into_iter()
                .chain(armed_reads(IDLE))
                .chain([fired.read()]),
        );

        leave(&tree, &fake).unwrap_or_else(|e| panic!("{fired:?}: {e}"));

        fake.assert_spent(&format!("{fired:?}: nothing sent to the job"));
        assert!(
            !exists(&tree, true, ID) && !exists(&tree, true, &timer_name()),
            "{fired:?}"
        );
    }
}

/// The read again, once the timer is out, that cannot be made is an error that says the timer is out and to
/// re-run the uninstall: no boot-out is sent to the job.
#[skuld::test]
fn a_read_again_that_cannot_be_made_says_the_timer_is_out() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let not_run = ClientError::NotRun(std::io::Error::other("no launchctl").into());
    let fake = Fake::new(
        [Shows::Idle.read()]
            .into_iter()
            .chain(armed_reads(IDLE))
            .chain([fail(&["print", &job_label()], not_run)]),
    );

    let e = leave(&tree, &fake).expect_err("the read again could not be made");

    let Error::Step { what, source, .. } = &e else {
        panic!("expected a step, got {e:?}")
    };
    assert!(
        what.contains("is not loaded: it was booted out, and this uninstall failed"),
        "{what}"
    );
    assert_eq!(e.hints(), [Hint::new("Run the command again")]);
    assert!(matches!(&**source, Error::Spawn { .. }), "{source:?}");
    fake.assert_spent("the read, the timer's boot-out, and the read again");
    assert!(
        exists(&tree, true, ID) && exists(&tree, true, &timer_name()),
        "nothing was removed"
    );
}

/// A run in flight of a job launchd does not keep alive is left: nothing is sent to the job, its label stays
/// loaded, and the timer goes out after the read that decides.
#[skuld::test]
fn a_run_in_flight_of_a_job_launchd_does_not_keep_alive_is_left() {
    for job in jobs().into_iter().filter(|job| !job.kept_alive) {
        for shows in Shows::ALL.into_iter().filter(|shows| shows.in_flight()) {
            let what = format!("{}, {shows:?}", job.what);
            let tree = Tree::new();
            installed(&tree, &job.spec, true);
            let (job_file, timer_file, task) = (at(&tree, true, ID), at(&tree, true, &timer_name()), job.is_task());
            let untouched = move || {
                assert!(
                    job_file.exists() && (!task || timer_file.exists()),
                    "a file was removed before the read"
                )
            };
            let mut script = leaving_script(&job, shows);
            let decided = script.remove(0).then(untouched);
            script.insert(0, decided);
            let fake = Fake::new(script);

            leave(&tree, &fake).unwrap_or_else(|e| panic!("{what}: {e}"));

            fake.assert_spent(&what);
            assert!(
                !exists(&tree, true, ID) && !exists(&tree, true, &timer_name()),
                "{what}: files remain"
            );
        }
    }
}

/// A job launchd keeps alive, with a run in flight, is refused with nothing changed: the read that decided is
/// the only call, and the plist is as it was.
#[skuld::test]
fn a_run_in_flight_of_a_job_launchd_keeps_alive_is_refused_with_nothing_written() {
    for job in jobs().into_iter().filter(|job| job.kept_alive) {
        for shows in Shows::ALL.into_iter().filter(|shows| shows.in_flight()) {
            let what = format!("{}, {shows:?}", job.what);
            let tree = Tree::new();
            let plists = installed(&tree, &job.spec, true);
            let fake = Fake::new([shows.read()]);

            let e = leave(&tree, &fake).expect_err(&what);

            assert!(
                matches!(&e, Error::KeptAlive { id, run: RunReading::InFlight } if id == ID),
                "{what}: {e:?}"
            );
            fake.assert_spent(&what);
            assert_eq!(text_at(&tree, true, ID), plists.job, "{what}: the plist is as it was");
        }
    }
}

/// A job launchd keeps alive whose run cannot be ruled out (a state not shown idle, a `print` that failed) is
/// refused saying what launchd showed, never that a run is in flight.
#[skuld::test]
fn a_run_not_ruled_out_of_a_job_launchd_keeps_alive_is_refused_saying_what_launchd_showed() {
    let cases = [
        (
            print(job_label(), LOADED, "\tstate = someday-new-apple-state\n"),
            "launchd shows its job in state `someday-new-apple-state` with no process, a state goetia does not know",
        ),
        (
            reply(&["print", &job_label()], exited(1, "", "boom")),
            "reading its job from launchd failed, so whether a process remains is not established",
        ),
    ];
    for (read, shown) in cases {
        let tree = Tree::new();
        let plists = installed(&tree, &service_restarting(Restart::Always), true);
        let fake = Fake::new([read]);

        let e = leave(&tree, &fake).expect_err(shown);

        match &e {
            Error::KeptAlive {
                run: RunReading::NotRuledOut(said),
                ..
            } => assert_eq!(said, shown),
            other => panic!("{shown}: {other:?}"),
        }
        assert!(!e.to_string().contains("in flight"), "{e}");
        fake.assert_spent(shown);
        assert_eq!(text_at(&tree, true, ID), plists.job, "{shown}: the plist is as it was");
    }
}

/// A task whose job launchd keeps alive (a plist edited by hand), with a run in flight, is refused after the read
/// alone: no label is read and nothing is booted out, so the timer of a scheduled task stays armed, and the files
/// of a scheduled and an unscheduled task are as they were.
#[skuld::test]
fn a_refused_task_is_sent_nothing() {
    for stray in [false, true] {
        let tree = Tree::new();
        let schedule = if stray { None } else { Some(SCHEDULE) };
        let plists = installed(&tree, &task_spec(schedule), true);
        let job = with_keep_alive(&plists.job, "<true/>");
        tree.put(true, ID, &job);
        let fake = Fake::new([Shows::Process.read()]);

        let e = leave(&tree, &fake).expect_err("a task launchd keeps alive, with a run in flight");

        assert!(matches!(&e, Error::KeptAlive { .. }), "stray {stray}: {e:?}");
        fake.assert_spent(&format!("stray {stray}: only the read"));
        assert_eq!(
            text_at(&tree, true, ID),
            job,
            "stray {stray}: the job's plist is as it was"
        );
        assert_eq!(
            exists(&tree, true, &timer_name()),
            !stray,
            "stray {stray}: the timer's plist is as it was"
        );
    }
}

/// A state goetia does not show to be idle is a run in flight: `running` with no pid, a state goetia does not
/// know, a process launchd is tearing down. It is left, as a process is.
#[skuld::test]
fn a_state_that_is_not_shown_idle_is_a_run_in_flight() {
    for (what, body) in [
        ("running with no pid", "\tstate = running\n"),
        ("a state goetia does not know", "\tstate = someday-new-apple-state\n"),
        ("a boot-out that is tearing the process down", TEARING_DOWN),
    ] {
        let tree = Tree::new();
        installed(&tree, &task_spec(Some(SCHEDULE)), true);
        let fake = Fake::new([print(job_label(), LOADED, body)].into_iter().chain(armed_reads(body)));

        leave(&tree, &fake).unwrap_or_else(|e| panic!("{what}: {e}"));

        fake.assert_spent(what);
        assert!(
            !exists(&tree, true, ID) && !exists(&tree, true, &timer_name()),
            "{what}"
        );
    }
}

/// A `print` that answers with a failure shows no state, so a run cannot be ruled out: the label is left,
/// nothing is sent to what may be a run, and the uninstall goes on.
#[skuld::test]
fn a_print_that_failed_is_a_run_in_flight() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let fake = Fake::new(
        [reply(&["print", &job_label()], exited(1, "", "boom"))]
            .into_iter()
            .chain(armed_reads(BUSY)),
    );

    leave(&tree, &fake).expect("an uninstall that leaves what it cannot rule out");

    fake.assert_spent("the read, the timer's boot-out, and nothing sent to the job");
    assert!(!exists(&tree, true, ID) && !exists(&tree, true, &timer_name()));
}

/// A read that decides and cannot be made is the read's own error, with nothing changed: the timer is still
/// loaded and both files are there.
#[skuld::test]
fn a_read_that_cannot_be_made_changes_nothing() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let not_run = ClientError::NotRun(std::io::Error::other("no launchctl").into());
    let fake = Fake::new([fail(&["print", &job_label()], not_run)]);

    let e = leave(&tree, &fake).expect_err("the read could not be made");

    assert!(matches!(&e, Error::Spawn { .. }), "{e:?}");
    fake.assert_spent("only the read");
    assert!(
        exists(&tree, true, ID) && exists(&tree, true, &timer_name()),
        "nothing was removed"
    );
}

/// The job's own plist decides, not goetia's metadata: an id whose blob will not decode is decided from the
/// key all the same, in both directions, for a run that is in flight.
#[skuld::test]
fn the_decision_is_read_from_the_plist_when_the_metadata_will_not_decode() {
    let tree = Tree::new();
    let always = plists_of(&service_restarting(Restart::Always)).job;
    tree.put(true, ID, damaged(&always));
    let fake = Fake::new([Shows::Process.read()]);
    let e = leave(&tree, &fake).expect_err("a job launchd keeps alive, with metadata that is damaged");
    assert!(matches!(&e, Error::KeptAlive { .. }), "{e:?}");
    fake.assert_spent("only the read");

    let tree = Tree::new();
    let never = plists_of(&service_restarting(Restart::Never)).job;
    tree.put(true, ID, damaged(&never));
    let fake = Fake::new([Shows::Process.read()]);
    leave(&tree, &fake).expect("a job launchd does not keep alive, with metadata that is damaged");
    fake.assert_spent("only the read");
    assert!(!exists(&tree, true, ID));
}

fn keep_alive_unread() -> String {
    format!(
        "`--no-stop` was refused and nothing was changed: goetia could not read from the plist of `{ID}` whether \
         launchd keeps it alive"
    )
}

/// A `KeepAlive` that is neither a boolean nor a dict is read only for a run in flight: then it is the read's
/// own error, in a step that says what was being decided, with nothing changed, and not the refusal for a job
/// that is kept alive. With no run in flight the plist is never read, and the uninstall is a plain one.
#[skuld::test]
fn an_unreadable_keep_alive_matters_only_for_a_run_in_flight() {
    let text = with_keep_alive(
        &plists_of(&service_restarting(Restart::Never)).job,
        "<string>yes</string>",
    );

    let tree = Tree::new();
    tree.put(true, ID, &text);
    let fake = Fake::new([Shows::Process.read()]);
    let e = leave(&tree, &fake).expect_err("a key that cannot be read");
    let Error::Step { what, source, .. } = &e else {
        panic!("expected a step, got {e:?}")
    };
    assert_eq!(*what, keep_alive_unread());
    assert!(
        matches!(&**source, Error::Os { path: Some(path), .. } if *path == at(&tree, true, ID)),
        "{source:?}"
    );
    assert!(e.report().to_string().contains("string"), "{}", e.report());
    fake.assert_spent("only the read");
    assert_eq!(text_at(&tree, true, ID), text);

    let never = &jobs()[1];
    for shows in [Shows::Unheld, Shows::Idle] {
        let tree = Tree::new();
        tree.put(true, ID, &text);
        let fake = Fake::new(deciding_stop_script(never, shows));
        leave(&tree, &fake).unwrap_or_else(|e| panic!("{shows:?}: {e}"));
        fake.assert_spent(&format!("{shows:?}"));
        assert!(!exists(&tree, true, ID), "{shows:?}");
    }
}

/// A timer alone at the id has no job plist: with no run in flight that is a plain uninstall, which removes
/// the timer; with the job's label held and a process, there is no plist to read the key from, and that is the
/// read's error, with the timer left.
#[skuld::test]
fn a_timer_with_no_job_plist_matters_only_for_a_run_in_flight() {
    let timer_only = || {
        let tree = Tree::new();
        tree.put(
            false,
            &timer_name(),
            plists_of(&task_spec(Some(SCHEDULE))).timer.unwrap(),
        );
        tree
    };

    let tree = timer_only();
    let fake = Fake::new([
        Shows::Unheld.read(),
        print(job_label(), UNLOADED, ""),
        print(timer_target(), UNLOADED, ""),
    ]);
    leave(&tree, &fake).expect("a plain uninstall of a timer alone");
    fake.assert_spent("the read that decides, and the two reads of the plain uninstall");
    assert!(!exists(&tree, false, &timer_name()));

    let tree = timer_only();
    let fake = Fake::new([Shows::Process.read()]);
    let e = leave(&tree, &fake).expect_err("no job plist to read");
    assert!(
        matches!(&e, Error::Step { what, .. } if *what == keep_alive_unread()),
        "{e:?}"
    );
    fake.assert_spent("only the read");
    assert!(exists(&tree, false, &timer_name()));
}

/// Without the choice the plist is never read: a service whose `KeepAlive` cannot be read, or that is kept
/// alive, is uninstalled as before, its job booted out and waited for.
#[skuld::test]
fn stopping_does_not_read_the_keep_alive_key() {
    for value in ["<true/>", "<string>yes</string>"] {
        let tree = Tree::new();
        tree.put(
            true,
            ID,
            with_keep_alive(&plists_of(&service_restarting(Restart::Never)).job, value),
        );
        let fake = Fake::new([bootout(job_label()), print(job_label(), UNLOADED, "")]);

        uninstall(&tree, &fake).expect("an uninstall that stops");

        fake.assert_spent("the job's boot-out and its wait");
        assert!(!exists(&tree, true, ID), "{value}");
    }
}

// enable and disable ==================================================================================================

/// The reservation `enable` and `disable` make for themselves, at their counts.
fn enable_reservation() -> Reservation {
    Reservation::make(TASK_ENABLE_REQUESTS, TASK_ENABLE_CALLS * Role::COUNTED_FILES).expect("make a reservation")
}

fn disable_reservation() -> Reservation {
    Reservation::make(TASK_DISABLE_REQUESTS, TASK_DISABLE_CALLS * Role::COUNTED_FILES).expect("make a reservation")
}

fn enable(tree: &Tree, fake: &Fake) -> Result<()> {
    manager(fake).enable_task(tree.dirs(), marked(tree.read()), &mut enable_reservation())
}

fn disable(tree: &Tree, fake: &Fake) -> Result<()> {
    manager(fake).disable_task(tree.dirs(), marked(tree.read()), &mut disable_reservation())
}

/// The two reads that open an enable or a disable: whether launchd holds the job's label, and the timer's.
fn held_reads(job: bool, timer: bool) -> Vec<Entry> {
    let code = |held: bool| if held { LOADED } else { UNLOADED };
    vec![
        print(job_label(), code(job), ""),
        print(timer_target(), code(timer), ""),
    ]
}

/// The targets of every `bootout` the fake was asked for, in order.
fn booted_out(fake: &Fake) -> Vec<String> {
    fake.calls()
        .into_iter()
        .filter(|call| call[0] == "bootout")
        .map(|call| call[1].clone())
        .collect()
}

/// The job goes to the enabled directory and is loaded before the timer moves, so a crash between the
/// two never leaves a timer that fires at a job launchd does not hold.
#[skuld::test]
fn enable_moves_the_job_then_bootstraps_it_then_the_timer() {
    let tree = Tree::new();
    let spec = task_spec(Some(SCHEDULE));
    installed(&tree, &spec, false);
    let (job_in, timer_in) = (at(&tree, true, ID), at(&tree, true, &timer_name()));
    let (job_there, timer_staged) = (job_in.clone(), at(&tree, false, &timer_name()));
    let timer_there = timer_in.clone();
    let fake = Fake::new(held_reads(false, false).into_iter().chain([
        bootstrap(&job_in).then(move || {
            assert!(
                job_there.exists() && timer_staged.exists(),
                "the job is in place when it is loaded, and the timer is not yet"
            );
        }),
        bootstrap(&timer_in).then(move || assert!(timer_there.exists(), "the timer is in place when it is loaded")),
    ]));

    enable(&tree, &fake).expect("an enable");

    fake.assert_spent("both reads, the job's bootstrap, then the timer's");
    let plists = plists_of(&spec);
    assert_eq!(text_at(&tree, true, ID), plists.job);
    assert_eq!(text_at(&tree, true, &timer_name()), plists.timer.unwrap());
    assert!(!exists(&tree, false, ID) && !exists(&tree, false, &timer_name()));
}

/// An enable that moved the job and was stopped before the timer moved: the job is in place and loaded,
/// and what is left is the timer.
#[skuld::test]
fn enable_is_finished_by_running_it_again() {
    let tree = Tree::new();
    let plists = plists_of(&task_spec(Some(SCHEDULE)));
    tree.put(true, ID, &plists.job);
    tree.put(false, &timer_name(), plists.timer.as_ref().unwrap());
    let fake = Fake::new(held_reads(true, true));

    enable(&tree, &fake).expect("an enable, finished");

    fake.assert_spent("both labels are loaded, so nothing is sent but the reads");
    assert_eq!(text_at(&tree, true, ID), plists.job, "the job is untouched");
    assert_eq!(text_at(&tree, true, &timer_name()), plists.timer.unwrap());
    assert!(!exists(&tree, false, &timer_name()));
}

/// An enable that moved the timer and did not load it (both files in the enabled directory, the timer
/// not loaded): `enabled` reads true, and only the timer's load is left. An early return on `enabled`
/// would never finish it.
#[skuld::test]
fn enable_finishes_a_crash_that_moved_the_timer_but_did_not_load_it() {
    let tree = Tree::new();
    let plists = installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let timer_in = at(&tree, true, &timer_name());
    let fake = Fake::new(held_reads(true, false).into_iter().chain([bootstrap(&timer_in)]));

    enable(&tree, &fake).expect("an enable, finished");

    fake.assert_spent("the timer is loaded, and the job left alone");
    assert_eq!(text_at(&tree, true, ID), plists.job);
}

/// A job with no timer (the crash after an install's job) gets its timer where the job goes, rendered
/// from the job's own metadata, and loaded.
#[skuld::test]
fn enable_creates_a_missing_timer_in_launchdaemons() {
    let tree = Tree::new();
    let plists = plists_of(&task_spec(Some(SCHEDULE)));
    tree.put(false, ID, &plists.job);
    let (job_in, timer_in) = (at(&tree, true, ID), at(&tree, true, &timer_name()));
    let fake = Fake::new(
        held_reads(false, false)
            .into_iter()
            .chain([bootstrap(&job_in), bootstrap(&timer_in)]),
    );

    enable(&tree, &fake).expect("an enable");

    fake.assert_spent("both reads and both bootstraps");
    assert_eq!(text_at(&tree, true, &timer_name()), plists.timer.unwrap());
    assert!(
        !exists(&tree, false, &timer_name()),
        "created where the job is, not in staging"
    );
    let left: Vec<_> = std::fs::read_dir(tree.dir(true)).unwrap().collect();
    assert_eq!(left.len(), 2, "no temporary file is left behind: {left:?}");
}

/// The timer's label launchd holds after its file was removed by hand goes out first, before the job is
/// loaded, and the new timer is loaded: `bootstrap` of a held label would load nothing.
#[skuld::test]
fn enable_replaces_a_timer_label_whose_file_is_gone() {
    let tree = Tree::new();
    let plists = plists_of(&task_spec(Some(SCHEDULE)));
    tree.put(false, ID, &plists.job);
    let (job_in, timer_in) = (at(&tree, true, ID), at(&tree, true, &timer_name()));
    let fake = Fake::new(held_reads(false, true).into_iter().chain([
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
        bootstrap(&job_in),
        bootstrap(&timer_in),
    ]));

    enable(&tree, &fake).expect("an enable");

    fake.assert_spent("the stray out and waited for, the job loaded, the new timer loaded");
    assert_eq!(text_at(&tree, true, &timer_name()), plists.timer.unwrap());
}

/// A stranger's file that appears at the timer's name after `read` ends the enable as foreign, with the
/// recovery that names the path, and the timer is not loaded.
#[skuld::test]
fn a_stranger_at_the_new_timers_name_is_foreign() {
    let tree = Tree::new();
    let plists = plists_of(&task_spec(Some(SCHEDULE)));
    tree.put(false, ID, &plists.job);
    let (job_in, theirs) = (at(&tree, true, ID), at(&tree, true, &timer_name()));
    let fake = Fake::new([
        print(job_label(), UNLOADED, ""),
        print(timer_target(), UNLOADED, "").then(move || std::fs::write(theirs, "a stranger's file\n").unwrap()),
        bootstrap(&job_in),
    ]);

    let e = enable(&tree, &fake).expect_err("the timer's name was taken");

    assert!(
        matches!(&e, Error::Foreign { id, recovery } if id == ID && recovery.hint.text().contains(&timer_name())),
        "{e:?}"
    );
    fake.assert_spent("the job was loaded, and the timer was not");
    assert_eq!(text_at(&tree, true, &timer_name()), "a stranger's file\n");
}

/// A task that is in place and loaded is enabled already: nothing is sent but the reads.
#[skuld::test]
fn enable_of_a_loaded_task_is_ok() {
    let tree = Tree::new();
    let plists = installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let fake = Fake::new(held_reads(true, true));

    enable(&tree, &fake).expect("an enable of an enabled task");

    fake.assert_spent("nothing is sent but the two reads");
    assert_eq!(text_at(&tree, true, ID), plists.job);
}

/// A load that fails says the enable stopped, and to run it again.
#[skuld::test]
fn a_failed_load_says_to_run_enable_again() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), false);
    let job_in = at(&tree, true, ID);
    let refused = reply(
        &["bootstrap", "system", job_in.to_str().unwrap()],
        exited(5, "", "Bootstrap failed: 5: Input/output error\n"),
    );
    let fake = Fake::new(held_reads(false, false).into_iter().chain([refused]));

    let e = enable(&tree, &fake).expect_err("launchd refused the load");

    assert_eq!(
        e.to_string(),
        format!("enabling `{ID}` stopped: launchd could not load `{ID}`")
    );
    assert_eq!(e.hints(), [Hint::new(format!("Run `goetia daemon enable {ID}`"))]);
}

/// The timer goes out first, and is waited for, so that no fire starts a run from here on; then it moves,
/// then the job. The job is never booted out.
#[skuld::test]
fn disable_boots_out_the_timer_before_moving_it_and_never_boots_out_the_job() {
    let tree = Tree::new();
    let spec = task_spec(Some(SCHEDULE));
    installed(&tree, &spec, true);
    let (out_there, gone_there) = (at(&tree, true, &timer_name()), at(&tree, true, &timer_name()));
    let fake = Fake::new(
        held_reads(true, true).into_iter().chain([
            bootout(timer_target()).then(move || assert!(out_there.exists(), "the timer goes out where it is")),
            print(timer_target(), UNLOADED, "")
                .then(move || assert!(gone_there.exists(), "and moves after launchd let go")),
        ]),
    );

    disable(&tree, &fake).expect("a disable");

    fake.assert_spent("both reads, the timer's bootout, and the wait for it");
    assert_eq!(booted_out(&fake), [timer_target()], "the job is not booted out");
    let plists = plists_of(&spec);
    assert_eq!(text_at(&tree, false, ID), plists.job);
    assert_eq!(text_at(&tree, false, &timer_name()), plists.timer.unwrap());
    assert!(!exists(&tree, true, ID) && !exists(&tree, true, &timer_name()));
}

/// A disable that moved the timer and was stopped before the job moved: the job moves, and nothing is
/// booted out. An early return on `enabled` (the timer's directory: staging) would never finish it.
#[skuld::test]
fn disable_finishes_a_crash_that_moved_the_timer_but_not_the_job() {
    let tree = Tree::new();
    let plists = plists_of(&task_spec(Some(SCHEDULE)));
    tree.put(true, ID, &plists.job);
    tree.put(false, &timer_name(), plists.timer.as_ref().unwrap());
    let fake = Fake::new(held_reads(true, false));

    disable(&tree, &fake).expect("a disable, finished");

    fake.assert_spent("nothing is sent but the reads");
    assert!(booted_out(&fake).is_empty());
    assert_eq!(text_at(&tree, false, ID), plists.job);
    assert!(!exists(&tree, true, ID));
}

/// A run in flight goes on: the job is neither booted out nor signalled, and its plist moves.
#[skuld::test]
fn disable_with_a_run_in_flight_leaves_it_running() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let fake = Fake::new([
        print(job_label(), LOADED, BUSY),
        print(timer_target(), LOADED, ""),
        bootout(timer_target()),
        print(timer_target(), UNLOADED, ""),
    ]);

    disable(&tree, &fake).expect("a disable over a run");

    fake.assert_spent("the reads, and the timer's bootout and wait");
    assert_eq!(booted_out(&fake), [timer_target()]);
    assert!(fake.calls().iter().all(|call| call[0] != "kill"), "no signal is sent");
    assert!(exists(&tree, false, ID) && !exists(&tree, true, ID));
}

/// A failure after the timer went out says so, and to run disable again.
#[skuld::test]
fn a_disable_that_fails_after_the_timer_went_out_says_to_run_it_again() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let taken = at(&tree, false, ID);
    let fake = Fake::new(held_reads(true, true).into_iter().chain([
        bootout(timer_target()).then(move || std::fs::write(taken, "in the way\n").unwrap()),
        print(timer_target(), UNLOADED, ""),
    ]));

    let e = disable(&tree, &fake).expect_err("the job's name in staging is taken");

    assert!(matches!(e, Error::Step { .. }), "{e:?}");
    assert_eq!(
        e.to_string(),
        format!(
            "`{ID}`'s timer (`{}`) is not loaded: it was booted out, and this disable failed before the plists were \
             moved to staging, so the task is disarmed but not fully disabled",
            timer_name()
        )
    );
    assert_eq!(e.hints(), [Hint::new("Run the command again")]);
    assert!(matches!(e.cause(), Error::AlreadyExists { .. }), "{e:?}");
}

/// The reservation of a task's `enable` and `disable` is made before the first request: one that cannot
/// be made sends nothing, and fails as the verb of its id.
#[skuld::test]
fn a_task_enable_and_disable_that_cannot_reserve_send_nothing() {
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), false);
    let fake = Fake::new([]);
    let mgr = manager(&fake);
    let _short = bounded::test_hook::temp_files(0);

    let enabled = mgr.enable(marked(tree.read()), &mut Reservation::default());
    let disabled = mgr.disable(marked(tree.read()));

    for (what, result) in [("enable", enabled), ("disable", disabled)] {
        let e = result.expect_err(what);
        assert!(
            matches!(&e, Error::Reservation { id: Some(id), .. } if id == ID),
            "{what}: {e:?}"
        );
    }
    assert_eq!(fake.calls(), Vec::<Vec<String>>::new(), "nothing may be sent");
}

/// A service's `enable` and `disable` are the move of its plist, and send nothing to launchd: here its
/// plist is where each verb wants it, so they do nothing at all.
#[skuld::test]
fn a_service_enable_and_disable_are_unchanged() {
    let fake = Fake::new([]);
    let mgr = manager(&fake);
    let service = plists_of(&service_spec());

    let enabled = Tree::new();
    enabled.put(true, ID, &service.job);
    mgr.enable(marked(enabled.read()), &mut Reservation::default())
        .expect("an enable of an enabled service");
    let staged = Tree::new();
    staged.put(false, ID, &service.job);
    mgr.disable(marked(staged.read()))
        .expect("a disable of a staged service");

    assert_eq!(fake.calls(), Vec::<Vec<String>>::new());
}

// Reservation =========================================================================================================

/// What a path left of its reservation: its `needs` count, less what it drew.
fn left(reservation: &Reservation) -> (usize, usize) {
    bounded::test_hook::left(reservation)
}

/// A task's verbs draw what `needs` counts at the longest path, and a draw past it trips the
/// reservation's own assertion, so a count one short fails here. The numbers of `needs` for `install`
/// and `uninstall` are the larger of a service's and a task's, so these paths spend them exactly.
#[skuld::test]
fn the_verbs_draw_no_more_than_they_reserved() {
    let files = Role::COUNTED_FILES;

    // An update's longest path.
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let fake = Fake::new(armed_edit(&tree));
    let mgr = manager(&fake);
    let mut held = reserved(&mgr, Step::Install);
    rewrite_drawing(&tree, &fake, &command("/bin/false"), &mut held).expect("an update");
    assert_eq!(
        left(&held),
        (0, 0),
        "an update's longest path spends an install's reservation"
    );

    // A create's longest path, shorter.
    let tree = Tree::new();
    let fake = Fake::new(stale_labels());
    let mgr = manager(&fake);
    let mut held = reserved(&mgr, Step::Install);
    let spec = task_spec(Some(SCHEDULE));
    let desired = mgr.render(&spec).unwrap();
    mgr.write_task(
        tree.dirs(),
        &spec,
        &desired,
        &Outcome::Create,
        None,
        Scope {
            created: &mut CreatedDirs::default(),
            reservation: &mut held,
        },
    )
    .expect("a create");
    assert_eq!(
        left(&held),
        (INSTALL_REQUESTS - 2, (INSTALL_CALLS - 6) * files),
        "a create over stale labels"
    );

    // An uninstall's paths, the longest being `--no-stop` with no run in flight (see TASK_UNINSTALL_CALLS):
    // the one that stops makes neither read of the job, and the one that leaves a run makes no read again and
    // sends no boot-out of it.
    let job = &jobs()[0];
    for (choice, shows, script, held) in [
        (
            RunInFlight::Stop,
            Shows::Process,
            stopping_script(job, Shows::Process),
            (0, 2 * files),
        ),
        (
            RunInFlight::Leave,
            Shows::Process,
            leaving_script(job, Shows::Process),
            (1, 3 * files),
        ),
        (
            RunInFlight::Leave,
            Shows::Idle,
            deciding_stop_script(job, Shows::Idle),
            (0, 0),
        ),
    ] {
        let tree = Tree::new();
        installed(&tree, &task_spec(Some(SCHEDULE)), true);
        let fake = Fake::new(script);
        let mgr = manager(&fake);
        let snapshot = marked(tree.read());
        let mut reservation = reserved(&mgr, Step::Uninstall);
        mgr.uninstall(snapshot, choice, &mut reservation)
            .unwrap_or_else(|e| panic!("{choice:?}, {shows:?}: {e}"));
        fake.assert_spent(&format!("{choice:?}, {shows:?}"));
        assert_eq!(left(&reservation), held, "{choice:?}, {shows:?}");
    }

    // An enable's longest path: a job staged and not loaded, with no timer file and a timer label
    // launchd holds, so the stray label is booted out and waited for, the job is loaded, the timer
    // created and loaded.
    let enabling = |tree: &Tree, reservation: &mut Reservation| {
        let (job_in, timer_in) = (at(tree, true, ID), at(tree, true, &timer_name()));
        let fake = Fake::new(held_reads(false, true).into_iter().chain([
            bootout(timer_target()),
            print(timer_target(), UNLOADED, ""),
            bootstrap(&job_in),
            bootstrap(&timer_in),
        ]));
        manager(&fake).enable_task(tree.dirs(), marked(tree.read()), reservation)
    };
    let tree = Tree::new();
    tree.put(false, ID, plists_of(&task_spec(Some(SCHEDULE))).job);
    let mut held = enable_reservation();
    enabling(&tree, &mut held).expect("an enable");
    assert_eq!(left(&held), (0, 0), "an enable's longest path spends its reservation");

    // A disable's: the timer is loaded, so it is booted out and waited for.
    let disabling = |tree: &Tree, reservation: &mut Reservation| {
        let fake = Fake::new(
            held_reads(true, true)
                .into_iter()
                .chain([bootout(timer_target()), print(timer_target(), UNLOADED, "")]),
        );
        manager(&fake).disable_task(tree.dirs(), marked(tree.read()), reservation)
    };
    let tree = Tree::new();
    installed(&tree, &task_spec(Some(SCHEDULE)), true);
    let mut held = disable_reservation();
    disabling(&tree, &mut held).expect("a disable");
    assert_eq!(left(&held), (0, 0), "a disable's longest path spends its reservation");

    // One reaper or one file short of either fails at the draw.
    for (what, requests, calls) in [
        ("reaper", TASK_ENABLE_REQUESTS - 1, TASK_ENABLE_CALLS * files),
        ("temp file", TASK_ENABLE_REQUESTS, TASK_ENABLE_CALLS * files - 1),
    ] {
        let tree = Tree::new();
        tree.put(false, ID, plists_of(&task_spec(Some(SCHEDULE))).job);
        let mut short = Reservation::make(requests, calls).expect("make a reservation");
        let drawn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(enabling(&tree, &mut short))));
        let payload = drawn.expect_err(&format!("an enable a {what} short went unnoticed"));
        let message = payload.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(
            message.contains(&format!("a {what} was drawn past the reservation")),
            "{message}"
        );
    }
    for (what, requests, calls) in [
        ("reaper", TASK_DISABLE_REQUESTS - 1, TASK_DISABLE_CALLS * files),
        ("temp file", TASK_DISABLE_REQUESTS, TASK_DISABLE_CALLS * files - 1),
    ] {
        let tree = Tree::new();
        installed(&tree, &task_spec(Some(SCHEDULE)), true);
        let mut short = Reservation::make(requests, calls).expect("make a reservation");
        let drawn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(disabling(&tree, &mut short))));
        let payload = drawn.expect_err(&format!("a disable a {what} short went unnoticed"));
        let message = payload.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(
            message.contains(&format!("a {what} was drawn past the reservation")),
            "{message}"
        );
    }

    // One reaper or one file short of the longest path fails at the draw.
    for (what, requests, calls) in [
        ("reaper", INSTALL_REQUESTS - 1, INSTALL_CALLS * files),
        ("temp file", INSTALL_REQUESTS, INSTALL_CALLS * files - 1),
    ] {
        let tree = Tree::new();
        installed(&tree, &task_spec(Some(SCHEDULE)), true);
        let fake = Fake::new(armed_edit(&tree));
        let mut short = Reservation::make(requests, calls).expect("make a reservation");
        let drawn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(rewrite_drawing(&tree, &fake, &command("/bin/false"), &mut short));
        }));
        let payload = drawn.expect_err(&format!("an update a {what} short went unnoticed"));
        let message = payload.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(
            message.contains(&format!("a {what} was drawn past the reservation")),
            "{message}"
        );
    }
}
