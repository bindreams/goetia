//! The actual test bodies — see `tests/systemd_integration.rs` for why this lives in its own file
//! rather than an inline `mod linux { ... }`: an inline module has no real backing directory, so a
//! `#[path]`-relative import from inside it (to reach the shared `tests/support/mod.rs`) cannot
//! `../`-escape it — POSIX path resolution needs every intermediate component, including `linux`
//! itself, to exist as a real directory entry, not just resolve lexically. A real file avoids the
//! problem entirely, matching `tests/marker_inertness.rs`'s own structure.

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use goetia::backend::Identity;
use goetia::backend::systemd::generate;
use goetia::backend::systemd::manager::Systemd;
#[cfg(feature = "cli")]
use goetia::cli::ExitCode;
use goetia::decide::Outcome;
use goetia::manager::{Budget, Exit, Installed, RunInFlight, ServiceManager, State, TaskStatus, conformance};
use goetia::spec::{
    AccountId, DaemonSpec, Id, Protocol, Restart, ServiceFields, ServiceSpec, StopAction, StopSignal, User,
};
use goetia::testing::service_fields;
use serde_json::Value;

#[cfg(feature = "cli")]
use crate::support::cleanup::remove_or_warn;
use crate::support::cleanup::{DirGuard, FileGuard, warn_left_behind};
#[cfg(feature = "cli")]
use crate::support::dispatch::{dispatch_get_manager, no_host};
use crate::support::tasks::{mkfifo, status_until, task_status};
#[cfg(feature = "cli")]
use crate::support::wait;
use crate::support::{self, Group, ServiceGuard, cmd, may_account_for, systemd_group};
#[cfg(feature = "cli")]
use crate::tasks::AccountGuard;

/// Held by every test that reads or seeds hostile state in the shared `/etc/systemd/system`, and by
/// every test that runs `daemon list` over it. While `list_does_not_hang_on_a_fifo_in_the_unit_directory`
/// has a FIFO there, a concurrent reader that opens it hangs the suite; serialising makes a FIFO
/// regression fail that one test, which guards its read, instead.
#[skuld::label]
pub(crate) const UNIT_DIR_EXCLUSIVE: skuld::Label;

// Fixtures ============================================================================================================

/// A minimal, real, long-running daemon: `sleep infinity` exists on every coreutils Ubuntu ships.
pub(crate) fn mk(id: &str) -> DaemonSpec {
    ServiceSpec::new(ServiceFields {
        restart: Restart::OnFailure,
        protocol: Protocol::Plain,
        ..support::base_fields(id, vec!["/bin/sleep".to_string(), "infinity".to_string()])
    })
    .map(DaemonSpec::from)
    .unwrap()
}

/// Bytes goetia never writes: `generate::units` emits UTF-8 ini and nothing else, so a fragment that
/// will not decode is positively not goetia's — foreign, and omitted from `list` exactly like an
/// unmarked one. The systemd twin of `tests/launchd_integration/launchd.rs`'s `NON_UTF8_PLIST`,
/// and the reason those two backends now answer one question one way.
const NON_UTF8_UNIT: [u8; 4] = [b'[', 0xff, 0xfe, b']'];

pub(crate) fn unit_path(id: &str) -> PathBuf {
    PathBuf::from(support::SYSTEMD_UNIT_DIR).join(format!("{id}.service"))
}

fn dropin_dir(id: &str) -> PathBuf {
    PathBuf::from(support::SYSTEMD_UNIT_DIR).join(format!("{id}.service.d"))
}

pub(crate) fn wants_symlink(id: &str) -> PathBuf {
    PathBuf::from(support::SYSTEMD_UNIT_DIR)
        .join("multi-user.target.wants")
        .join(format!("{id}.service"))
}

/// A hand-written unit carrying no `[X-Goetia]` marker at all — what a real foreign service looks
/// like to discovery.
fn seed_foreign(id: &str) {
    let text = format!(
        "[Unit]\nDescription=not goetia ({id})\n\n[Service]\nType=oneshot\nExecStart=/bin/true\n\
         RemainAfterExit=yes\n"
    );
    fs::write(unit_path(id), text).unwrap_or_else(|e| panic!("seed foreign unit {id}: {e}"));
    cmd::run("systemctl", &["daemon-reload"]).expect_ok();
}

/// Hand-edit an already-installed unit the way `systemctl edit --full` would: add a directive the
/// spec cannot express (`MemoryMax=8G`, the design spec's own example), without touching the
/// `[X-Goetia]` section.
fn hand_edit(id: &str) {
    let path = unit_path(id);
    let text = fs::read_to_string(&path).expect("read installed unit");
    let edited = text.replacen("[Service]\n", "[Service]\nMemoryMax=8G\n", 1);
    assert_ne!(text, edited, "expected a [Service] header to hand-edit");
    fs::write(&path, edited).expect("write hand-edited unit");
    cmd::run("systemctl", &["daemon-reload"]).expect_ok();
}

/// The way `systemctl edit` creates a drop-in: `<id>.service.d/override.conf`. `systemd.unit(5)`
/// only reads `*.conf` files there, which `write_dropin` exercises by using that exact extension.
fn write_dropin(id: &str) {
    write_dropin_text(id, "[Service]\nMemoryMax=8G\n");
}

/// [`write_dropin`] with the drop-in's own `text`.
fn write_dropin_text(id: &str, text: &str) {
    let dir = dropin_dir(id);
    fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir {}: {e}", dir.display()));
    fs::write(dir.join("override.conf"), text).expect("write drop-in");
    cmd::run("systemctl", &["daemon-reload"]).expect_ok();
}

/// The same drop-in, in a directory no unprivileged process can open. Mode `000` on a directory the
/// (root) test process owns is enough: `EACCES` applies to every uid but root's, and root is exactly
/// the uid the reader in these tests is not.
#[cfg(feature = "cli")]
fn write_unreadable_dropin(id: &str) {
    write_dropin(id);
    fs::set_permissions(dropin_dir(id), fs::Permissions::from_mode(0o000)).expect("chmod 0000");
}

/// A regular file where `<id>.service.d` belongs. `read_dir` on it answers `ENOTDIR`, which no
/// privilege dissolves — `CAP_DAC_OVERRIDE` overrides permission bits, not the fact that a file is
/// not a directory — so this is the one artifact an *elevated* suite can leave unclassifiable, and
/// the seed both this file's own drop-in tests and `systemd_passes_conformance` use.
///
/// Its own removal, not `ServiceGuard`'s: that cleans a drop-in with `remove_dir_all`, which cannot
/// remove a file.
fn seed_unreadable_dropin_enotdir(id: &str) -> FileGuard {
    let path = dropin_dir(id);
    let guard = FileGuard::new(path.clone());
    fs::write(&path, b"").unwrap_or_else(|e| panic!("seed {}: {e}", path.display()));
    guard
}

/// [`seed_unreadable_dropin_enotdir`] under an arbitrary search root, creating that root where it is
/// missing (its parent must exist: see [`create_root`]). `scan_host` reaches any root but `UNIT_DIR`
/// through its cross-root pass alone, and only for the drop-in half — a *fragment* outside
/// `UNIT_DIR` deliberately names no id (see `HostScan`).
///
/// The root is removed only when this call created it, and with `remove_dir`, so a root systemd
/// itself populated is left exactly as it was found.
fn seed_unreadable_dropin_in_root(root: &str, id: &str) -> (PathBuf, RmInRoot<FileGuard>) {
    let root_path = PathBuf::from(root);
    let leaf = root_path.join(format!("{id}.service.d"));
    let guard = RmInRoot {
        _leaf: FileGuard::new(leaf.clone()),
        _root: create_root(&root_path),
    };
    fs::write(&leaf, b"").unwrap_or_else(|e| panic!("seed {}: {e}", leaf.display()));
    (leaf, guard)
}

/// Seed one `*.conf` into the drop-in directory `dir`, creating only that leaf, and hand back the RAII
/// removal of it. Its parent search root is guaranteed or was made by [`create_root`], and is left
/// exactly as found: `/etc/systemd/system` is shared with every other test running concurrently.
fn seed_dropin(dir: &Path, root: CreatedRoot) -> RmInRoot<DirGuard> {
    let guard = RmInRoot {
        _leaf: DirGuard::new(dir.to_path_buf()),
        _root: root,
    };
    fs::create_dir(dir).unwrap_or_else(|e| panic!("mkdir {}: {e}", dir.display()));
    fs::write(dir.join("50-x.conf"), "[Service]\nMemoryMax=8G\n").expect("write drop-in");
    cmd::run("systemctl", &["daemon-reload"]).expect_ok();
    guard
}

/// The same, under one of the two `.control` roots — where `systemctl set-property UNIT
/// PROPERTY=VALUE` writes, and the two highest-precedence entries on the system unit search path,
/// both above `/etc/systemd/system`.
///
/// The root is removed along with the drop-in only where this call created it. Each test that seeds
/// one takes a *different* root, so no concurrently running test can be inside the one this removes
/// — and the removal is `remove_dir`, so a root systemd itself populated for some other unit fails
/// to go and is left as it was found.
fn seed_control_dropin(root: &str, id: &str) -> (PathBuf, RmInRoot<DirGuard>) {
    let root_path = PathBuf::from(root);
    let leaf = root_path.join(format!("{id}.service.d"));
    let guard = seed_dropin(&leaf, create_root(&root_path));
    (leaf, guard)
}

/// A manifest at a path an unprivileged process can actually reach: `tempfile`'s own directory is
/// 0700, which `runuser -u nobody` cannot traverse.
#[cfg(feature = "cli")]
pub(crate) fn world_readable_manifest(id: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).expect("chmod the tempdir 0755");
    let path = dir.path().join("goetia.yaml");
    fs::write(&path, format!("id: {id}\ncommand: [\"/bin/sleep\", \"infinity\"]\n")).expect("write manifest");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod the manifest 0644");
    (dir, path)
}

fn load_from_temp_manifest(id: &str) -> DaemonSpec {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("goetia.yaml");
    fs::write(&path, format!("id: {id}\ncommand: [\"/bin/sleep\", \"infinity\"]\n")).expect("write manifest");
    let (spec, _warnings) = goetia::spec::load(&path).expect("load manifest");
    // `dir` (and the manifest inside it) is dropped here, before the caller ever installs the
    // spec - the whole point of `install_then_show_round_trips_without_the_source_file`.
    spec
}

fn find_ours(installed: Vec<Installed>, id: &str) -> Option<DaemonSpec> {
    installed.into_iter().find_map(|entry| match entry {
        Installed::Ours { spec, .. } if spec.common().id.as_str() == id => Some(spec),
        _ => None,
    })
}

/// Run `f` on its own thread and report — rather than hang — if it never returns.
///
/// The bound is a failure bound on a kernel wait that may genuinely never end: `open(2)` on a FIFO
/// with `O_RDONLY` blocks until a writer arrives, and nothing here ever creates one. It synchronizes
/// nothing, and no passing run's outcome depends on its value — only how long a regression takes to
/// be *reported* instead of wedging the whole suite, which is what an unguarded call would do.
fn without_blocking<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || drop(tx.send(f())));
    rx.recv_timeout(std::time::Duration::from_secs(60)).unwrap_or_else(|_| {
        panic!("{what} never returned: it opened the FIFO for reading, which blocks until a writer arrives")
    })
}

/// The numeric uid of a real local account, looked up rather than hardcoded — `nobody`'s uid is
/// traditionally 65534 but is not guaranteed.
fn uid_of(account: &str) -> u32 {
    let run = cmd::run("id", &["-u", account]).expect_ok();
    run.stdout
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("parse uid of {account}: {e}"))
}

/// Creates the search root `root`, which must be the only thing missing: its parent is a system
/// directory (`/etc/systemd`, `/run/systemd`), shared by every test that runs concurrently, so no
/// test creates it or removes it. `create_dir` answers `AlreadyExists` for
/// a root that was there first, so ownership is not a check followed by a create.
pub(crate) fn create_root(root: &Path) -> CreatedRoot {
    support::require_system_dir(root.parent().expect("a search root has a parent"));
    match fs::create_dir(root) {
        Ok(()) => CreatedRoot(Some(root.to_path_buf())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => CreatedRoot(None),
        Err(e) => panic!("mkdir {}: {e}", root.display()),
    }
}

/// The search root a seeding call created, removed on drop with `remove_dir`. "Not empty" is
/// expected, not a failure: a directory systemd itself populated for some other unit is left as it
/// was found.
#[derive(Default)]
pub(crate) struct CreatedRoot(Option<PathBuf>);

impl Drop for CreatedRoot {
    fn drop(&mut self) {
        let Some(dir) = &self.0 else { return };
        match fs::remove_dir(dir) {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                ) => {}
            Err(e) => eprintln!("warning: left behind: remove {}: {e}", dir.display()),
        }
    }
}

/// RAII removal of a seeded leaf (a `DirGuard` for a drop-in directory, a `FileGuard` for a file
/// standing where one belongs) and, where the seeding call created it, the search root holding it.
/// The leaf field is declared first, so it is removed before the root; see [`seed_control_dropin`].
///
/// No `daemon-reload` on drop. A test that seeds and never reloads needs no `ServiceGuard`, because
/// systemd holds nothing from the seed; one that reloads holds a `ServiceGuard`, whose cleanup
/// reloads after this runs.
struct RmInRoot<L> {
    _leaf: L,
    _root: CreatedRoot,
}

/// Drive `daemon uninstall` through the CLI rather than calling `Systemd::uninstall` directly: the
/// thing under test is the exit code a shell sees, and `IdVerbCall::absent_is_success` turns
/// `Error::NotInstalled` — and only that variant — into `0` and "nothing to do" on the way there.
#[cfg(feature = "cli")]
fn uninstall_via_cli(id: &str) -> (i32, String, String) {
    let get_manager = || -> goetia::Result<Box<dyn ServiceManager>> { Ok(Box::new(Systemd::new())) };
    // Truthful, not a stub: the group's elevation check is this test's own precondition.
    dispatch_get_manager(&["goetia", "daemon", "uninstall", id], &get_manager, &|| true, &no_host)
}

// Step 1: conformance =================================================================================================

/// `UNIT_DIR_EXCLUSIVE`: the run installs, forces and uninstalls a dozen units in the shared
/// `/etc/systemd/system` for its whole length, so it takes turns with the tests that list or seed
/// hostile units there.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn systemd_passes_conformance(#[fixture(systemd_group)] _group: &Group) {
    let mgr = Systemd::new();

    // The three ids `conformance::run` cannot produce through the trait's own methods - see its
    // module doc comment. All three are guarded here before their seed is written; `run` also
    // removes `HAND_EDITED_ID`, which makes its guard's removal a no-op.
    let foreign_guard = ServiceGuard::new(conformance::FOREIGN_ID);
    seed_foreign(foreign_guard.id());

    let _hand_edited_guard = ServiceGuard::new(conformance::HAND_EDITED_ID);
    mgr.install(&mk(conformance::HAND_EDITED_ID), false)
        .expect("seed hand-edited install");
    hand_edit(conformance::HAND_EDITED_ID);

    // Seed `UNDETERMINED_ID`: `ENOTDIR`, the one unreadable artifact elevation does not dissolve —
    // see the scenario's own doc comment. `run` never writes to or removes this id, so both guards
    // are ours: the `ServiceGuard` covers a backend that writes anyway, which is the regression the
    // scenario exists to catch, and it is declared first so the seed's own removal runs before its
    // `remove_dir_all` reaches the same name.
    let _undetermined_guard = ServiceGuard::new(conformance::UNDETERMINED_ID);
    let _undetermined_seed = seed_unreadable_dropin_enotdir(conformance::UNDETERMINED_ID);

    conformance::run(&mgr, &mk);
}

/// `UNIT_DIR_EXCLUSIVE`: like [`systemd_passes_conformance`], it installs units in the shared
/// `/etc/systemd/system` for its whole length. Every id it uses is fresh and removed by `run_tasks`.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn systemd_passes_task_conformance(#[fixture(systemd_group)] _group: &Group) {
    conformance::run_tasks(&Systemd::new(), &|id, schedule| {
        goetia::testing::task(id, vec!["/bin/true".to_string()], schedule)
    });
}

// Step 2: scenarios for each correctness property =====================================================================

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn install_then_show_round_trips_without_the_source_file(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = load_from_temp_manifest(guard.id());

    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");

    let found = find_ours(mgr.list().expect("list"), guard.id());
    assert_eq!(found, Some(spec));
}

#[skuld::test]
fn hand_edit_is_detected_as_conflict(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = mk(guard.id());
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");
    hand_edit(guard.id());

    let outcome = mgr.install(&spec, false).expect("install over a hand edit");
    match outcome {
        Outcome::Conflict {
            artifact_diff,
            unclearable_recovery,
        } => {
            assert!(artifact_diff.contains("MemoryMax=8G"), "{artifact_diff}");
            // The whole cause is the fragment goetia itself writes, so `--force` — which the CLI
            // offers for exactly this `None` — really does resolve it, as the forced install below
            // then demonstrates.
            assert_eq!(unclearable_recovery, None);
        }
        other => panic!("expected Conflict, got {other:?}"),
    }

    let forced = mgr.install(&spec, true).expect("forced install");
    assert!(matches!(forced, Outcome::Update { .. }), "{forced:?}");
    let on_disk = fs::read_to_string(unit_path(guard.id())).expect("read back");
    assert!(
        !on_disk.contains("MemoryMax"),
        "force must overwrite the hand-edit: {on_disk}"
    );
}

#[skuld::test]
fn drop_in_override_is_detected_as_drift(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = mk(guard.id());
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");
    write_dropin(guard.id());

    // The fragment itself is untouched - only the drop-in exists - so a naive comparison over
    // the fragment alone would say `UpToDate`. It must not.
    let outcome = mgr.install(&spec, false).expect("install with a drop-in present");
    assert!(matches!(outcome, Outcome::Conflict { .. }), "{outcome:?}");
}

#[skuld::test]
fn forced_install_over_a_dropin_actually_clears_it(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = mk(guard.id());
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");
    write_dropin(guard.id());

    let forced = mgr.install(&spec, true).expect("forced install over a drop-in");
    assert!(matches!(forced, Outcome::Update { .. }), "{forced:?}");
    assert!(
        !dropin_dir(guard.id()).exists(),
        "force must actually remove the drop-in directory, not just overwrite the fragment"
    );

    // The drift is really gone, not merely papered over: installing the same spec again, still
    // without force, must now be a clean no-op — mirroring
    // `manager::conformance::conflict_requires_force`'s own assertion for a hand-edited fragment.
    let after = mgr.install(&spec, false).expect("install after force");
    assert!(matches!(after, Outcome::UpToDate), "{after:?}");
}

#[skuld::test]
fn install_refuses_a_stray_dropin_with_no_fragment(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    write_dropin(guard.id()); // no unit file installed at all

    let mgr = Systemd::new();
    let outcome = mgr
        .install(&mk(guard.id()), false)
        .expect("install over a stray drop-in");
    assert!(
        matches!(outcome, Outcome::RefuseForeign { .. }),
        "a drop-in with no fragment must not be silently adopted as Create, got {outcome:?}"
    );
    assert!(!unit_path(guard.id()).exists(), "no fragment must be written");
}

#[skuld::test]
fn install_refuses_over_a_masked_unit(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let path = unit_path(guard.id());
    std::os::unix::fs::symlink("/dev/null", &path).expect("mask (symlink to /dev/null)");

    let mgr = Systemd::new();
    let outcome = mgr.install(&mk(guard.id()), false).expect("install over a masked unit");
    assert!(matches!(outcome, Outcome::RefuseForeign { .. }), "{outcome:?}");

    let meta = fs::symlink_metadata(&path).expect("stat");
    assert!(
        meta.file_type().is_symlink(),
        "masked unit must survive install untouched"
    );
    assert_eq!(fs::read_link(&path).expect("read link"), Path::new("/dev/null"));
}

#[skuld::test]
fn start_stop_status_reflect_reality(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = mk(guard.id());
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");

    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    let status = mgr.status(&spec.common().id).expect("status after start");
    assert_eq!(status.common().state, State::Running, "{status:?}");
    assert!(status.common().pid.is_some(), "{status:?}");

    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");
    let status = mgr.status(&spec.common().id).expect("status after stop");
    assert_ne!(status.common().state, State::Running, "{status:?}");
    assert!(status.common().pid.is_none(), "{status:?}");
}

// kill ================================================================================================================

/// The test binary as a daemon that reports in on every start, under `restart`.
fn reporting(id: &str, restart: Restart, listener: &support::ConnectBack) -> DaemonSpec {
    let mut spec = service_fields(mk(id));
    spec.common.command = vec![
        support::current_exe_str(),
        support::sentinel::RUN_UNTIL_KILLED.to_string(),
        listener.port().to_string(),
    ];
    spec.restart = restart;
    ServiceSpec::new(spec).map(DaemonSpec::from).unwrap()
}

#[skuld::test]
fn a_killed_always_restart_daemon_comes_back_with_a_new_pid(#[fixture(systemd_group)] _group: &Group) {
    let guard = ServiceGuard::new(support::random_test_id());
    let listener = support::ConnectBack::listen();
    let spec = reporting(guard.id(), Restart::Always, &listener);
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");

    support::kill::a_killed_daemon_comes_back_with_a_new_pid(&mgr, &spec.common().id, &listener);
}

#[skuld::test]
fn a_killed_never_restart_daemon_stays_down(#[fixture(systemd_group)] _group: &Group) {
    let guard = ServiceGuard::new(support::random_test_id());
    let listener = support::ConnectBack::listen();
    let spec = reporting(guard.id(), Restart::Never, &listener);
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");

    let unit = format!("{}.service", spec.common().id);
    support::kill::a_killed_daemon_that_never_restarts_stays_down(&mgr, &spec.common().id, &listener, &|| {
        let shown = cmd::run(
            "systemctl",
            &["show", "--property=Restart,NRestarts,SubState", "--", &unit],
        )
        .expect_ok();
        for expected in ["Restart=no", "NRestarts=0"] {
            assert!(
                shown.stdout.lines().any(|line| line == expected),
                "no `{expected}` in {shown}"
            );
        }
        assert!(
            !shown.stdout.lines().any(|line| line == "SubState=auto-restart"),
            "the unit is waiting to restart: {shown}"
        );
    });
}

/// `reporting`, with the restart delay `delay`.
fn reporting_after(id: &str, restart: Restart, delay: Duration, listener: &support::ConnectBack) -> DaemonSpec {
    let mut spec = service_fields(mk(id));
    spec.common.command = vec![
        support::current_exe_str(),
        support::sentinel::RUN_UNTIL_KILLED.to_string(),
        listener.port().to_string(),
    ];
    spec.restart = restart;
    spec.restart_delay = Some(delay);
    ServiceSpec::new(spec).map(DaemonSpec::from).unwrap()
}

/// After `kill`, `start` returns `Ok` and the daemon runs as a new process, whether the restart delay of a
/// few seconds has passed (the unit already restarted) or not (the unit is in `auto-restart`).
#[skuld::test]
fn a_start_after_a_kill_runs_a_new_process_whether_or_not_the_restart_delay_has_passed(
    #[fixture(systemd_group)] _group: &Group,
) {
    let guard = ServiceGuard::new(support::random_test_id());
    let listener = support::ConnectBack::listen();
    let spec = reporting_after(guard.id(), Restart::Always, Duration::from_secs(5), &listener);
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");

    support::kill::a_start_after_a_kill_sees_the_restart(&mgr, &spec.common().id, &listener);
}

/// A unit that was started too often (systemd's start limit, which goetia leaves on for a `restart: never`
/// unit: `StartLimitBurst` starts in the interval) makes `start` fail at once, and does not leave it waiting
/// for a process that will not come. Each process is killed once it runs, so that the next start is a fresh
/// one; the limit is reached when a start is refused, which is after `StartLimitBurst` of them, in an
/// interval of an hour that the starts cannot outlast, so the count alone reaches it. The words of
/// the error are systemd's own, which after a kill still name the signal that ended the unit before them
/// ("a fatal signal was delivered"), not the limit: that the error says the limit was hit is not
/// established here.
#[skuld::test]
fn a_start_of_a_unit_at_its_start_limit_fails_and_does_not_hang(#[fixture(systemd_group)] _group: &Group) {
    let guard = ServiceGuard::new(support::random_test_id());
    let listener = support::ConnectBack::listen();
    let spec = reporting(guard.id(), Restart::Never, &listener);
    let id = spec.common().id.clone();
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");
    write_dropin_text(guard.id(), "[Unit]\nStartLimitIntervalSec=1h\n");
    let unit = format!("{id}.service");
    let burst: usize = cmd::run("systemctl", &["show", "--property=StartLimitBurst", "--value", &unit])
        .expect_ok()
        .stdout
        .trim()
        .parse()
        .expect("systemd shows the unit's StartLimitBurst as a number");

    let mut starts = 0;
    let e = loop {
        // A start past the burst that was not refused means the limit is not what this test thinks it is.
        assert!(
            starts <= burst,
            "{starts} starts went through a unit whose StartLimitBurst is {burst}"
        );
        match mgr.start(&id, Budget::DEFAULT) {
            Ok(_) => {
                starts += 1;
                mgr.kill(&id).expect("kill the running daemon");
                // The kill returned with the process gone and recorded, so the unit is `failed` for the
                // reason the kill gave it, and the next start is the next one counted.
                assert_eq!(mgr.status(&id).expect("status").common().state, State::Failed);
            }
            Err(e) => break e,
        }
    };

    assert!(matches!(e.cause(), goetia::Error::NotStarted { .. }), "{e:?}");
    // The journal is written by another process: ask it to have everything, and read the whole unit's
    // log, where the line is one of a few and no later entry can push it out.
    cmd::run("journalctl", &["--sync"]).expect_ok();
    let journal = cmd::run("journalctl", &["-u", &unit, "--no-pager"]);
    assert!(
        journal.stdout.contains("Start request repeated too quickly"),
        "the refusal was not the start limit: {}
{journal}",
        e.report()
    );
}

/// An installed unit that was never started is not loaded; one that was stopped is loaded or not
/// depending on what still refers to it. Both are `NotRunning`, off the read that starts the kill.
#[skuld::test]
fn killing_a_stopped_unit_is_not_running(#[fixture(systemd_group)] _group: &Group) {
    let guard = ServiceGuard::new(support::random_test_id());
    let spec = mk(guard.id());
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");
    let get_manager = || -> goetia::Result<Box<dyn ServiceManager>> { Ok(Box::new(Systemd::new())) };

    support::kill::killing_a_stopped_daemon_is_not_running(&get_manager, &spec.common().id);

    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");
    support::kill::killing_a_stopped_daemon_is_not_running(&get_manager, &spec.common().id);
}

/// The values of the properties `names` of `unit` (a full unit name), from one `systemctl show`, in the
/// order of `names`. A property with no value reads as the empty string.
pub(crate) fn show_properties<const N: usize>(unit: &str, names: [&str; N]) -> [String; N] {
    let mut show = Command::new("systemctl");
    show.arg("show");
    show.args(names.iter().map(|name| format!("--property={name}")));
    show.arg(unit);
    let run = cmd::run_command(&mut show).expect_ok();
    names.map(|name| {
        run.stdout
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or_else(|| panic!("no {name} in {run}"))
            .to_string()
    })
}

/// `ActiveState` and `Job` as `systemctl show` reports them: the job is empty when none is queued.
pub(crate) fn active_state_and_job(id: &str) -> (String, String) {
    let [state, job] = show_properties(&unit_of(id), ["ActiveState", "Job"]);
    (state, job)
}

/// `Budget::Immediate` is the native `systemctl start --no-block`, and it must actually reach
/// systemd. Which state the unit is in afterwards is a race — the job may be queued, running, or
/// done — but one state is impossible: systemd answers `StartUnit` only once the job is enqueued,
/// so after `start` returns the unit is never still `inactive` with no job. A `start` that skipped
/// the request is exactly that.
#[skuld::test]
fn a_start_with_no_budget_reaches_systemd(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = mk(guard.id());
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");

    mgr.start(&spec.common().id, Budget::Immediate)
        .expect("a start with no budget issues the request and returns");

    let (state, job) = active_state_and_job(guard.id());
    assert!(
        !(state == "inactive" && job.is_empty()),
        "the start job never reached systemd: ActiveState={state} Job={job:?}"
    );
}

/// The stop mirror of [`a_start_with_no_budget_reaches_systemd`]: after `StopUnit` is answered the
/// unit is never still `active` with no job.
#[skuld::test]
fn a_stop_with_no_budget_reaches_systemd(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = mk(guard.id());
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");

    mgr.stop(&spec.common().id, Some(Budget::Immediate))
        .expect("a stop with no budget issues the request and returns");

    let (state, job) = active_state_and_job(guard.id());
    assert!(
        !(state == "active" && job.is_empty()),
        "the stop job never reached systemd: ActiveState={state} Job={job:?}"
    );
}

/// A daemon that can never stop: it ignores `SIGTERM`, and a drop-in removes the `SIGKILL` systemd
/// would otherwise escalate to. [`Unstoppable`]'s `Drop` is what ends it.
fn unstoppable(id: &str) -> DaemonSpec {
    let mut spec = service_fields(mk(id));
    spec.common.command = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "trap '' TERM; exec /bin/sleep infinity".to_string(),
    ];
    ServiceSpec::new(spec).map(DaemonSpec::from).unwrap()
}

/// Ends an [`unstoppable`] unit: `SIGKILL` lets the stop job it is stuck in complete, a blocking
/// `systemctl stop` waits for exactly that, and `reset-failed` clears the `failed` state the kill
/// leaves — which would otherwise outlive the unit file `ServiceGuard` removes. Never panics. Declared
/// after the `ServiceGuard`, so it drops first.
struct Unstoppable(String);

impl Unstoppable {
    fn install(mgr: &Systemd, spec: &DaemonSpec) -> Self {
        mgr.install(spec, false).expect("install");
        let dir = dropin_dir(spec.common().id.as_str());
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir {}: {e}", dir.display()));
        fs::write(dir.join("stop.conf"), "[Service]\nTimeoutStopSec=infinity\n").expect("write drop-in");
        cmd::run("systemctl", &["daemon-reload"]).expect_ok();
        Unstoppable(spec.common().id.as_str().to_string())
    }
}

impl Drop for Unstoppable {
    fn drop(&mut self) {
        let unit = format!("{}.service", self.0);
        warn_left_behind(cmd::run_cleanup_unless(
            "systemctl",
            &[
                &["kill", "--signal=SIGKILL", &unit],
                &["stop", &unit],
                &["reset-failed", &unit],
            ],
            cmd::Run::systemctl_says_not_loaded,
        ));
    }
}

/// A real expiry, deterministically: the stop can never complete, so a bounded `stop` has exactly
/// one correct answer — `WaitTimeout`, with the stop job left standing in systemd. A backend that
/// ignored `--timeout` would wait forever here.
#[skuld::test]
fn a_stop_that_can_never_complete_times_out_with_the_job_standing(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = unstoppable(guard.id());
    let mgr = Systemd::new();
    let _unstoppable = Unstoppable::install(&mgr, &spec);
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");

    let err = mgr
        .stop(&spec.common().id, Some(Budget::Bounded(Duration::from_secs(1))))
        .expect_err("a stop that can never complete must not report stopped");

    assert!(
        matches!(err, goetia::Error::WaitTimeout { awaited: "stopped", .. }),
        "{err:?}"
    );
    let (state, job) = active_state_and_job(guard.id());
    assert_eq!(state, "deactivating", "the stop was not cancelled (Job={job:?})");
}

/// The budget never decides whether the request is sent. A budget spent before `systemctl` even
/// runs still enqueues the stop, and — the stop being unable to complete — still reports
/// `WaitTimeout` with the job standing: the same answer whatever is left, so no timing is bet on.
#[skuld::test]
fn a_stop_on_a_spent_budget_still_reaches_systemd(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = unstoppable(guard.id());
    let mgr = Systemd::new();
    let _unstoppable = Unstoppable::install(&mgr, &spec);
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");

    let err = mgr
        .stop(&spec.common().id, Some(Budget::Bounded(Duration::from_nanos(1))))
        .expect_err("a stop that can never complete must not report stopped");

    assert!(
        matches!(err, goetia::Error::WaitTimeout { awaited: "stopped", .. }),
        "{err:?}"
    );
    let (state, job) = active_state_and_job(guard.id());
    assert_eq!(state, "deactivating", "the stop never reached systemd (Job={job:?})");
}

/// The start mirror: whatever a spent budget reports, the start job reached systemd, so the unit is
/// not still `inactive` with no job — see [`a_start_with_no_budget_reaches_systemd`].
#[skuld::test]
fn a_start_on_a_spent_budget_still_reaches_systemd(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = mk(guard.id());
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");

    let result = mgr
        .start(&spec.common().id, Budget::Bounded(Duration::from_nanos(1)))
        .map(drop);

    assert!(
        matches!(
            result.as_ref().map_err(goetia::Error::cause),
            Ok(()) | Err(goetia::Error::WaitTimeout { awaited: "running", .. })
        ),
        "{result:?}"
    );
    let (state, job) = active_state_and_job(guard.id());
    assert!(
        !(state == "inactive" && job.is_empty()),
        "the start job never reached systemd: ActiveState={state} Job={job:?}"
    );
}

/// The types of the jobs systemd has queued for `id`'s unit, as `systemctl list-jobs` reports them.
#[cfg(feature = "cli")]
fn queued_job_types(id: &str) -> Vec<String> {
    let unit = format!("{id}.service");
    let run = cmd::run("systemctl", &["list-jobs", "--no-legend", "--plain", &unit]).expect_ok();
    run.stdout
        .lines()
        .filter_map(|line| match line.split_whitespace().collect::<Vec<_>>()[..] {
            [_, name, kind, ..] if name == unit => Some(kind.to_string()),
            _ => None,
        })
        .collect()
}

/// `MainPID` as `systemctl show` reports it.
pub(crate) fn main_pid(id: &str) -> String {
    let unit = format!("{id}.service");
    let run = cmd::run("systemctl", &["show", "--property=MainPID", "--value", &unit]).expect_ok();
    run.stdout.trim().to_string()
}

/// A runtime unit that `Requires=` and is `After=` the daemon, and whose own stop blocks on an
/// exclusive `flock` this guard holds. A stop of the daemon has to wait for it, so it stays a
/// *waiting* job until [`StopHolder::release`] — the shape in which a separate `start` replaces the
/// stop instead of queuing behind it. `Drop` releases the lock, stops the holder — its stop then
/// succeeds, so nothing is left `failed` — and removes it; declared after the `ServiceGuard`, so it
/// drops first.
///
/// The lock file lives in a temp dir, held in the last field so it is removed after `Drop` has
/// stopped the holder, whose `ExecStop=` still opens it. The temp dir is canonicalized, so a relative
/// `TMPDIR` cannot resolve against the unit's working directory `/`. The path is double-quoted in
/// that line, with backslash, double quote, `%` and `$` escaped; a path with a control character
/// (a newline would end the line) panics.
#[cfg(feature = "cli")]
struct StopHolder {
    unit: String,
    path: PathBuf,
    held: Option<fs::File>,
    _lock_dir: tempfile::TempDir,
}

#[cfg(feature = "cli")]
impl StopHolder {
    fn start(id: &str) -> Self {
        let unit = format!("{id}-holder.service");
        let path = PathBuf::from("/run/systemd/system").join(&unit);
        let lock_dir = tempfile::tempdir().expect("tempdir for the holder's lock");
        let lock = lock_dir
            .path()
            .canonicalize()
            .unwrap_or_else(|e| panic!("canonicalize {}: {e}", lock_dir.path().display()))
            .join("lock");
        let mut holder = StopHolder {
            unit,
            path,
            held: None,
            _lock_dir: lock_dir,
        };
        let held = fs::File::create(&lock).unwrap_or_else(|e| panic!("create {}: {e}", lock.display()));
        // SAFETY: `held` owns the descriptor for the duration of the call.
        let locked = unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&held), libc::LOCK_EX) };
        assert_eq!(
            locked,
            0,
            "flock {}: {}",
            lock.display(),
            std::io::Error::last_os_error()
        );
        holder.held = Some(held);
        let lock_str = lock.to_str().expect("a UTF-8 temp path");
        assert!(
            !lock_str.chars().any(char::is_control),
            "the lock path {lock_str:?} has a control character; set TMPDIR to a plain path"
        );
        let quoted = lock_str
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace('$', "$$");
        fs::write(
            &holder.path,
            format!(
                "[Unit]\nRequires={id}.service\nAfter={id}.service\n\
                 [Service]\nExecStart=/bin/sleep infinity\nExecStop=/usr/bin/flock \"{quoted}\" true\n\
                 TimeoutStopSec=infinity\n",
            ),
        )
        .expect("write the holder unit");
        cmd::run("systemctl", &["daemon-reload"]).expect_ok();
        cmd::run("systemctl", &["start", &holder.unit]).expect_ok();
        holder
    }

    fn release(&mut self) {
        self.held = None;
    }
}

#[cfg(feature = "cli")]
impl Drop for StopHolder {
    fn drop(&mut self) {
        self.release();
        // `start` builds the holder before writing the unit, so a failed start leaves it unmade:
        // exit 5 is "unit not loaded", and a missing file is already gone.
        warn_left_behind(cmd::run_cleanup("systemctl", &[&["stop", &self.unit]], &[5]));
        remove_or_warn(&self.path, false);
        warn_left_behind(cmd::run_cleanup("systemctl", &[&["daemon-reload"]], &[]));
    }
}

/// `restart --timeout 0` must restart the daemon, even when systemd cannot run its stop at once. A
/// dependent holds the stop, so it waits; a separate `start` would replace it and, on a unit still
/// active, complete as a no-op. With the stop held, the daemon is still its old process and systemd
/// holds a `restart` job for it — nothing else. Released, a blocking `start` joins that job and
/// returns once it is done, and the daemon is a new process.
#[cfg(feature = "cli")]
#[skuld::test]
fn a_restart_with_no_budget_restarts_behind_a_stop_that_has_to_wait(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = mk(guard.id());
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    let before = main_pid(guard.id());
    let mut holder = StopHolder::start(guard.id());
    let get_manager = || -> goetia::Result<Box<dyn ServiceManager>> { Ok(Box::new(Systemd::new())) };
    let restart = ["goetia", "daemon", "restart", "--timeout", "0", guard.id()];

    // Truthful, not a stub: the group's elevation check is this test's own precondition.
    let (code, out, err) = dispatch_get_manager(&restart, &get_manager, &|| true, &no_host);

    assert_eq!(code, ExitCode::Success.code(), "stdout:\n{out}\nstderr:\n{err}");
    assert_eq!(
        queued_job_types(guard.id()),
        ["restart"],
        "systemd must hold a restart for the daemon behind the held stop"
    );
    assert_eq!(
        main_pid(guard.id()),
        before,
        "the stop is held, so nothing has stopped yet"
    );

    holder.release();
    cmd::run("systemctl", &["start", &format!("{}.service", guard.id())]).expect_ok();

    let after = main_pid(guard.id());
    assert!(
        after != before && after != "0",
        "the daemon was never restarted: MainPID {before} before, {after} after"
    );
}

/// The one `stop` with no job that is not a failure: a unit systemd cannot load, and that is not
/// running. `systemctl stop` answers it "not loaded" (exit `5`) and enqueues nothing — there is
/// nothing to stop — under every budget. A drop-in that empties `ExecStart=` is the unit it cannot
/// load.
#[skuld::test]
fn a_stop_of_a_unit_systemd_cannot_load_has_nothing_to_stop(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let mgr = Systemd::new();
    mgr.install(&mk(guard.id()), false).expect("install");
    let dir = dropin_dir(guard.id());
    fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir {}: {e}", dir.display()));
    fs::write(dir.join("bad.conf"), "[Service]\nExecStart=\n").expect("write drop-in");
    cmd::run("systemctl", &["daemon-reload"]).expect_ok();
    let unit = format!("{}.service", guard.id());
    let load_state = cmd::run("systemctl", &["show", "--property=LoadState", "--value", &unit]).expect_ok();
    assert_eq!(load_state.stdout.trim(), "bad-setting");

    for budget in [Budget::DEFAULT, Budget::Unbounded, Budget::Immediate] {
        mgr.stop(&Id::try_from(guard.id()).unwrap(), Some(budget))
            .unwrap_or_else(|e| panic!("{budget:?}: {e}"));
        assert_eq!(
            active_state_and_job(guard.id()),
            ("inactive".to_string(), String::new()),
            "{budget:?}"
        );
    }
}

/// `goetia <args>`, elevated as this test is, with `SYSTEMD_COLORS=<colors>` in its environment.
#[cfg(feature = "cli")]
fn goetia_coloured(colors: &str, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_goetia"))
        .args(args)
        .env("SYSTEMD_COLORS", colors)
        .output()
        .expect("spawn goetia")
}

/// `SYSTEMD_COLORS` forces colour into a pipe, and `systemctl --version` wraps its number in escapes
/// under it. None of its values may make goetia misread a supported systemd as one it refuses, on
/// any verb the version gate guards.
#[cfg(feature = "cli")]
#[skuld::test]
fn a_coloured_environment_does_not_fail_the_version_gate(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let (_dir, manifest) = world_readable_manifest(guard.id());
    let manifest = manifest.to_str().expect("utf-8 temp path");
    let succeeds = |colors: &str, args: &[&str]| {
        let output = goetia_coloured(colors, args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "SYSTEMD_COLORS={colors} {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };

    succeeds("1", &["daemon", "install", "--file", manifest]);
    for colors in ["1", "true", "16", "256", "24bit"] {
        for verb in ["start", "restart", "stop"] {
            succeeds(colors, &["daemon", verb, guard.id()]);
        }
    }
    succeeds("1", &["daemon", "uninstall", guard.id()]);
    assert!(!unit_path(guard.id()).exists(), "uninstall left the unit");
}

/// The real `systemctl` on this host passes the version gate: an install asks it before it writes
/// anything, so one that completes was not refused for the host's systemd. What an inherited
/// `SYSTEMD_COLORS` does to the gate is `a_coloured_environment_does_not_fail_the_version_gate`'s.
#[skuld::test]
fn this_hosts_systemd_is_supported(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);

    let outcome = Systemd::new()
        .install(&mk(guard.id()), false)
        .expect("the host running the tests runs systemd 255+");
    assert!(matches!(outcome, Outcome::Create), "{outcome:?}");
}

/// `goetia <args>`, elevated as this test is, with a `systemctl` first on its `PATH` whose running
/// manager reports `manager` and whose client reports `client`, and that fails anything else: a
/// refusal must come before goetia asks systemd for anything more.
///
/// Written by a child `sh`, not by this process: a descriptor this process held open for writing
/// could be inherited by a `fork` on another test thread, and `exec`ing the file would then fail
/// with `ETXTBSY`.
#[cfg(feature = "cli")]
fn goetia_on_systemd(manager: u32, client: u32, args: &[&str]) -> std::process::Output {
    let dir = tempfile::tempdir().expect("tempdir");
    let fake = dir.path().join("systemctl");
    let script = format!(
        "#!/bin/sh\n\
         [ \"$*\" = 'show --property=Version --property=UserspaceTimestampMonotonic' ] && \
         {{ echo Version={manager}; echo UserspaceTimestampMonotonic=1; exit 0; }}\n\
         [ \"$*\" = --version ] && {{ echo 'systemd {client} ({client})'; exit 0; }}\n\
         echo \"stand-in: unexpected systemctl $*\" >&2; exit 99\n"
    );
    cmd::run(
        "/bin/sh",
        &[
            "-c",
            "printf '%s' \"$1\" > \"$0\" && chmod 0755 \"$0\"",
            fake.to_str().expect("utf-8 temp path"),
            &script,
        ],
    )
    .expect_ok();
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").expect("PATH is set")
    );
    Command::new(env!("CARGO_BIN_EXE_goetia"))
        .args(args)
        .env("PATH", path)
        .output()
        .expect("spawn goetia")
}

/// Below systemd 255 goetia refuses before it writes a unit or runs a start or stop. The running systemd and
/// the client each count: an old one is refused next to a new other, and named.
#[cfg(feature = "cli")]
#[skuld::test]
fn an_older_systemd_is_refused_before_anything_is_written_or_run(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let (_dir, manifest) = world_readable_manifest(guard.id());
    let manifest = manifest.to_str().expect("utf-8 temp path");
    let versions = [
        (254, 257, "the running systemd is 254"),
        (257, 254, "the `systemctl` client is 254"),
    ];
    let refused = |args: &[&str]| {
        for (manager, client, named) in versions {
            let output = goetia_on_systemd(manager, client, args);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
            assert!(stderr.contains("requires systemd 255 or newer"), "{args:?}: {stderr}");
            assert!(stderr.contains(named), "{args:?}: {stderr}");
        }
    };

    refused(&["daemon", "install", "--file", manifest]);
    assert!(!unit_path(guard.id()).exists(), "a refused install wrote the unit");

    let mgr = Systemd::new();
    mgr.install(&mk(guard.id()), false)
        .expect("install on this host's systemd");
    for verb in ["start", "stop", "restart", "uninstall"] {
        refused(&["daemon", verb, guard.id()]);
        assert_eq!(
            active_state_and_job(guard.id()),
            ("inactive".to_string(), String::new()),
            "a refused {verb} ran something"
        );
    }
    assert!(unit_path(guard.id()).exists(), "a refused uninstall removed the unit");
}

/// On a system booted with systemd, a manager `systemctl` cannot reach is not evidence that none
/// runs: the version gate refuses, naming what `systemctl` said, before anything is written. Its
/// own mount namespace hides the manager's private socket, and the bus address points at nothing,
/// so `systemctl show` fails at once while `/run/systemd/system` stays.
#[cfg(feature = "cli")]
#[skuld::test]
fn a_running_systemd_that_cannot_be_asked_is_refused(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let (_dir, manifest) = world_readable_manifest(guard.id());

    let output = Command::new("unshare")
        .args([
            "--mount",
            "--propagation",
            "private",
            "/bin/sh",
            "-c",
            "mount --bind /dev/null /run/systemd/private && \
             exec env DBUS_SYSTEM_BUS_ADDRESS=unix:path=/nonexistent \"$0\" \"$@\"",
            env!("CARGO_BIN_EXE_goetia"),
            "daemon",
            "install",
            "--file",
            manifest.to_str().expect("utf-8 temp path"),
        ])
        .output()
        .expect("spawn unshare");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("cannot tell whether the running systemd is 255+"),
        "{stderr}"
    );
    // systemctl's own words, up to where versions and hosts differ: 257 says "Failed to connect to
    // system scope bus via local transport: Connection refused" here, and the Ubuntu CI runner's
    // says "Failed to connect to bus: No such file or directory".
    assert!(stderr.contains("Failed to connect to"), "{stderr}");
    assert!(!unit_path(guard.id()).exists(), "a refused install wrote the unit");
}

/// The command `goetia <args>`, with a `program` first on its `PATH` that runs the shell code `before`, appends the argv
/// it is run with to `log` in `dir`, one per line, and then runs the real one. Written by a child `sh`, as
/// [`goetia_on_systemd`]'s stand-in is, and for the same reason.
#[cfg(feature = "cli")]
pub(crate) fn goetia_logging(dir: &Path, program: &str, before: &str, args: &[&str]) -> Command {
    let path = std::env::var("PATH").expect("PATH is set");
    let real = std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| panic!("no {program} on PATH"));
    let script = format!(
        "#!/bin/sh\n{before}\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
        dir.join("log").display(),
        real.display()
    );
    let stand_in = dir.join(program);
    cmd::run(
        "/bin/sh",
        &[
            "-c",
            "printf '%s' \"$1\" > \"$0\" && chmod 0755 \"$0\"",
            stand_in.to_str().expect("utf-8 temp path"),
            &script,
        ],
    )
    .expect_ok();
    let mut goetia = Command::new(env!("CARGO_BIN_EXE_goetia"));
    goetia.args(args).env("PATH", format!("{}:{path}", dir.display()));
    goetia
}

/// The version gate probes `systemctl` once per daemon per verb, however many steps the verb takes:
/// `restart`'s stop and start, `install --start`'s install, `--enable` and start, `uninstall`'s
/// stop, `disable` and `daemon-reload`, share one pair of probes, and so one share of the budget.
/// `enable` and `disable` ask it too: no request is sent before the manager is asked.
#[cfg(feature = "cli")]
#[skuld::test]
fn the_version_gate_probes_once_per_daemon_per_verb(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let (_manifest_dir, manifest) = world_readable_manifest(guard.id());
    let manifest = manifest.to_str().expect("utf-8 temp path");
    let probes = |args: &[&str]| {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = goetia_logging(dir.path(), "systemctl", "", args)
            .output()
            .expect("spawn goetia");
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let log = fs::read_to_string(dir.path().join("log")).expect("read the log");
        let count = |probe: &str| log.lines().filter(|line| line.starts_with(probe)).count();
        (count("--version"), count("show --property=Version"))
    };

    for args in [
        &["daemon", "install", "--file", manifest, "--enable", "--start"][..],
        &["daemon", "restart", guard.id()],
        &["daemon", "restart", guard.id(), "--timeout", "0"],
        &["daemon", "start", guard.id()],
        &["daemon", "stop", guard.id()],
        &["daemon", "enable", guard.id()],
        &["daemon", "disable", guard.id()],
        &["daemon", "uninstall", guard.id()],
        &["daemon", "install", "--file", manifest],
    ] {
        assert_eq!(probes(args), (1, 1), "{args:?}");
    }
}

/// Exit code of [`SCOPE_PIDS_PREAMBLE`] when the scope's `pids.max` is not `$EXPECTED_TASKS_MAX`;
/// the script hardcodes it.
#[cfg(feature = "cli")]
const CAP_NOT_IN_FORCE: i32 = 97;

/// Shell builtins only, so it forks nothing and the scope's task count is unchanged: prints the
/// scope's cgroup path, `pids.max` and `pids.current` on stderr (v1/hybrid `pids` line, else v2 `0::`
/// line), then `exec`s `$0 "$@"`. `printf '%s\n'`, not `echo`, which would interpret backslash
/// escapes in the evidence.
///
/// A scope whose `pids.max` is absent or not `$EXPECTED_TASKS_MAX` never got the cap, so the script
/// exits [`CAP_NOT_IN_FORCE`] without running the verb. The extra evidence tells a `pids` controller
/// missing from the root at boot (`root.controllers`) from the parent failing to enable it for its
/// children (`parent.subtree` lacking `pids` while `root.subtree` has it). `parent.subtree` and
/// `root.subtree` exist only on cgroup v2; on v1/hybrid they read `unreadable`.
#[cfg(feature = "cli")]
const SCOPE_PIDS_PREAMBLE: &str = r#"
cg=; v1=; v1ctl=; seen=
while read -r line; do
  seen="$seen[$line]"
  rest=${line#*:}; controllers=${rest%%:*}; path=${rest#*:}
  case $line in 0::*) cg=$path;; esac
  case ",$controllers," in *,pids,*) v1=$path; v1ctl=$controllers;; esac
done < /proc/self/cgroup
tree=; dir=
if [ -n "$v1" ]; then tree=v1; dir=/sys/fs/cgroup/$v1ctl$v1
elif [ -n "$cg" ]; then tree=v2; dir=/sys/fs/cgroup$cg; fi
if [ -n "$dir" ]; then
  max=unreadable; cur=unreadable
  psub=unreadable; sctl=unreadable; rctl=unreadable; rsub=unreadable
  read -r psub < "${dir%/*}/cgroup.subtree_control"; read -r sctl < "$dir/cgroup.controllers"
  read -r rctl < /sys/fs/cgroup/cgroup.controllers; read -r rsub < /sys/fs/cgroup/cgroup.subtree_control
  read -r max < "$dir/pids.max"; read -r cur < "$dir/pids.current"
  printf '%s\n' "scope at start: tree=$tree cgroup=$dir pids.max=$max pids.current=$cur parent.subtree=[$psub] scope.controllers=[$sctl] root.controllers=[$rctl] root.subtree=[$rsub]" >&2
else
  max=unreadable
  printf '%s\n' "scope at start: no pids cgroup in /proc/self/cgroup: $seen" >&2
fi
if [ "$max" != "$EXPECTED_TASKS_MAX" ]; then exit 97; fi
exec "$0" "$@"
"#;

/// Removes the transient scope `unit` the test made: one still loaded, or left `failed` (a scope
/// that outlives its `TimeoutStopSec` stays loaded in that state until `reset-failed`). `stop`, then
/// `reset-failed`, each retried for `CLEANUP_BOUND` and then let go with a warning; never panics, so
/// it also runs while the test unwinds. A scope that never was, or is gone already, is "not loaded".
#[cfg(feature = "cli")]
struct ScopeGuard(String);

#[cfg(feature = "cli")]
impl Drop for ScopeGuard {
    fn drop(&mut self) {
        warn_left_behind(cmd::run_cleanup("systemctl", &[&["stop", &self.0]], &[5]));
        warn_left_behind(cmd::run_cleanup_unless(
            "systemctl",
            &[&["reset-failed", &self.0]],
            cmd::Run::systemctl_says_not_loaded,
        ));
    }
}

/// `goetia <args>` in the transient scope `unit` allowed `tasks` tasks — threads and processes
/// alike — so that making a thread, or spawning a process, fails once they are spent.
#[cfg(feature = "cli")]
fn goetia_with_tasks(unit: &str, tasks: u32, args: &[&str]) -> std::process::Output {
    Command::new("systemd-run")
        .args(["--quiet", "--scope", "--unit", unit, "-p", &format!("TasksMax={tasks}")])
        .args(["sh", "-c", SCOPE_PIDS_PREAMBLE])
        .arg(env!("CARGO_BIN_EXE_goetia"))
        .args(args)
        .env("EXPECTED_TASKS_MAX", tasks.to_string())
        .output()
        .expect("spawn systemd-run")
}

/// The host's cgroup state after a scope that did not get its cap: root and `system.slice`
/// controllers, uptime, whether the unit is still loaded and PID 1's recent journal. It runs after
/// the scope exited, so it cannot show the cap at start; the scope's own stderr line is the only
/// start-time evidence.
#[cfg(feature = "cli")]
fn cap_evidence(unit: &str) -> String {
    let script = format!(
        "cd /sys/fs/cgroup; for f in cgroup.controllers cgroup.subtree_control system.slice/cgroup.controllers \
         system.slice/cgroup.subtree_control; do echo \"$f: $(cat $f)\"; done; \
         echo \"uptime: $(cut -d' ' -f1 /proc/uptime)\"; \
         systemctl show -p ActiveState,LoadState {unit}; \
         journalctl -b --no-pager -o short-precise -n 40 _PID=1"
    );
    match Command::new("sh").args(["-c", &script]).output() {
        Ok(out) => format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(err) => format!("the evidence command failed to spawn: {err}"),
    }
}

/// The one end-to-end smoke test of a host short of tasks. goetia never panics for want of a task,
/// and a `start` or a waited `restart` that cannot get what its requests need exits `1` and leaves
/// the daemon untouched (a `start`'s stays inactive with no job queued), at every limit: below what
/// goetia reserves (its listener threads, refused before anything is sent: see
/// `a_verb_short_of_threads_is_refused_before_it_sends_anything`) and at the one that leaves that
/// whole and fails only the spawn of the child itself, which goetia cannot reserve, where no child
/// is made and the failure is a clean "not sent". A no-wait
/// restart reserves nothing, so it meets only that last case at every limit. Exit `4` (in doubt) is
/// never accepted, and each exit `1` must be one of the two refusals above. Each sweep rises until
/// the verb succeeds; the cutoff is not asserted.
///
/// cosca's threads are not reserved, and one joined (like a goetia listener detached) may still hold
/// its `TasksMax` slot, so a waited restart's `start` leg can fail after its `stop` was sent. That
/// race is open: the untouched-daemon assertion on a restart can fail on it.
#[cfg(feature = "cli")]
#[skuld::test]
fn a_verb_short_of_tasks_sends_nothing_and_never_panics(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    Systemd::new().install(&mk(guard.id()), false).expect("install");

    let scopes = std::cell::Cell::new(0u32);
    let sweep = |args: &[&str], untouched: &dyn Fn(u32)| {
        for tasks in 1.. {
            scopes.set(scopes.get() + 1);
            let unit = format!("{}-tasks-{}.scope", guard.id(), scopes.get());
            let _scope = ScopeGuard(unit.clone());
            let output = goetia_with_tasks(&unit, tasks, args);
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(!stderr.contains("panicked"), "{args:?} TasksMax={tasks}: {stderr}");
            match output.status.code() {
                Some(CAP_NOT_IN_FORCE) => panic!(
                    "harness defect: {unit} did not have pids.max={tasks} at start, so the verb was not run\n\
                     --- scope evidence (stderr) ---\n{stderr}\n--- host evidence ---\n{}",
                    cap_evidence(&unit),
                ),
                Some(0) => {
                    // One task is below goetia's own need, so a success here means the sweep never
                    // starved the verb.
                    assert!(
                        tasks > 1,
                        "{args:?} succeeded with a single task, so the sweep tested nothing\n\
                         scope: {unit} (TasksMax={tasks})\n\
                         --- stdout ---\n{}\n\
                         --- stderr ---\n{stderr}",
                        String::from_utf8_lossy(&output.stdout),
                    );
                    return;
                }
                // goetia's own refusal ([`Error::Reservation`] or [`Error::Spawn`] by their texts), not
                // `systemd-run` failing to make the scope.
                Some(1)
                    if (stderr
                        .contains("no thread or temporary file could be made for a request, so none was sent")
                        || stderr.contains("failed to run `"))
                        && !stderr.contains("Failed to start transient scope unit") =>
                {
                    untouched(tasks)
                }
                other => panic!("{args:?} TasksMax={tasks}: exit {other:?}: {stderr}"),
            }
        }
    };

    // The lone `start`, installed and inactive: a refusal leaves it inactive with no job queued. The
    // sweep ends on a successful start, which leaves it running for the restarts to stop.
    sweep(&["daemon", "start", guard.id()], &|tasks| {
        assert_eq!(
            active_state_and_job(guard.id()),
            ("inactive".to_string(), String::new()),
            "a start short of tasks sent something: TasksMax={tasks}"
        );
    });

    let before = main_pid(guard.id());
    sweep(&["daemon", "restart", guard.id()], &|tasks| {
        assert_eq!(
            (active_state_and_job(guard.id()), main_pid(guard.id())),
            (("active".to_string(), String::new()), before.clone()),
            "a restart short of tasks touched the daemon: TasksMax={tasks}"
        );
    });
    assert_ne!(
        main_pid(guard.id()),
        before,
        "the provisioned restart restarted nothing"
    );

    // A no-wait restart is one `systemctl restart --no-block`: a failure sends nothing. Success is
    // checked as in `a_start_with_no_budget_reaches_systemd`.
    let before = main_pid(guard.id());
    sweep(&["daemon", "restart", guard.id(), "--timeout", "0"], &|tasks| {
        assert_eq!(
            (active_state_and_job(guard.id()), main_pid(guard.id())),
            (("active".to_string(), String::new()), before.clone()),
            "an unwatched restart short of tasks touched the daemon: TasksMax={tasks}"
        );
    });
    let (state, job) = active_state_and_job(guard.id());
    assert!(
        !job.is_empty() || !(state == "inactive" || (state == "active" && main_pid(guard.id()) == before)),
        "the provisioned restart --timeout 0 never reached systemd: ActiveState={state} Job={job:?}"
    );
}

/// `Type=exec` is what makes `systemctl start` report failure here at all — under `Type=simple` the
/// same spec's `start` returns `Ok`. `restart: always` is pinned explicitly (`mk`'s default is
/// `OnFailure`) so the unit under test is exactly `Type=exec` + `Restart=always` +
/// `StartLimitIntervalSec=0` (emitted only when restart is enabled), the shape measured to fail
/// `start` in 5/5.
///
/// Asserts only on `start`'s result: by the time it returns, the unit is already
/// `activating`/`auto-restart`, not `failed` — a follow-up state read would be asserting a race
/// against systemd's own restart loop.
#[skuld::test]
fn a_unit_whose_executable_does_not_exist_fails_start(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let mut spec = service_fields(mk(guard.id()));
    spec.common.command = vec!["/nonexistent/goetia-test-executable".to_string()];
    spec.restart = Restart::Always;
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");

    let result = mgr.start(&spec.common().id, Budget::DEFAULT);

    assert!(result.is_err(), "{result:?}");
}

/// A command with no execute bit never runs: the error says so, with systemd's code, and what systemd said is under it,
/// only what this start added. The same unit starts once the command can run.
#[cfg(feature = "cli")]
#[skuld::test]
fn a_command_that_cannot_run_shows_systemds_reason(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o755))
        .tempdir()
        .expect("a directory for the command");
    let command = dir.path().join("program");
    fs::write(&command, "#!/bin/sh\nexec sleep infinity\n").expect("write the command");
    fs::set_permissions(&command, fs::Permissions::from_mode(0o644)).expect("take the execute bit away");
    let manifest = dir.path().join("goetia.yaml");
    fs::write(
        &manifest,
        format!("id: {}\ncommand: ['{}']\n", guard.id(), command.display()),
    )
    .expect("write the manifest");
    let goetia = env!("CARGO_BIN_EXE_goetia");

    let failed = [
        (
            "`--start`: ",
            cmd::run(
                goetia,
                &["daemon", "install", "--start", "--file", manifest.to_str().unwrap()],
            ),
        ),
        (
            "The stop succeeded, but the start failed: ",
            cmd::run(goetia, &["daemon", "restart", guard.id()]),
        ),
    ];
    for (lead, run) in failed {
        assert_eq!(run.code, Some(1), "{run}");
        let header = format!("Last lines of the journal for `{id}.service` since the start:\n");
        let (error, block) = run.stderr.split_once(&header).unwrap_or_else(|| panic!("{run}"));
        assert_eq!(
            error,
            format!(
                "[ERROR] {lead}`{id}` did not start: {} is not executable. (exit code 203)\n    ",
                command.display()
            ),
            "{run}"
        );
        assert!(block.contains("status=203/EXEC"), "{run}");
        assert!(block.contains("Failed with result 'exit-code'"), "{run}");
        assert_eq!(
            block.matches("Failed with result").count(),
            1,
            "this start's alone: {run}"
        );
        assert!(block.lines().all(|line| line.starts_with("    ")), "{run}");
    }

    fs::set_permissions(&command, fs::Permissions::from_mode(0o755)).expect("make the command executable");
    let started = cmd::run(goetia, &["daemon", "start", guard.id()]).expect_ok();
    assert_eq!(started.stdout, format!("{id}: started\n"));
    assert_eq!(started.stderr, "");
}

/// Installs a service that runs `command` with the manifest's lines `more`, and does not start it.
#[cfg(feature = "cli")]
fn install_with(id: &str, dir: &Path, command: &Path, more: &str) {
    let manifest = dir.join("goetia.yaml");
    fs::write(
        &manifest,
        format!(
            "id: {id}\ncommand: ['{}', infinity]\n{more}",
            command.display().to_string().replace('$', "$$")
        ),
    )
    .expect("write the manifest");
    cmd::run(
        env!("CARGO_BIN_EXE_goetia"),
        &["daemon", "install", "--file", manifest.to_str().unwrap()],
    )
    .expect_ok();
}

#[cfg(feature = "cli")]
fn start_of(id: &str) -> cmd::Run {
    cmd::run(env!("CARGO_BIN_EXE_goetia"), &["daemon", "start", id])
}

/// Exit `1` with `said` as the whole of the error's first line, and systemd's `status` in the journal's lines under it.
#[cfg(feature = "cli")]
#[track_caller]
fn assert_not_started(run: &cmd::Run, id: &str, said: &str, status: &str) {
    assert_eq!(run.code, Some(1), "{run}");
    let (error, under) = run.stderr.split_once('\n').unwrap_or_else(|| panic!("{run}"));
    assert_eq!(error, format!("[ERROR] `{id}` did not start: {said}"), "{run}");
    assert!(under.contains(&format!("status={status}")), "{run}");
}

/// The account is deleted after the install. It is made again, and the same unit starts.
#[cfg(feature = "cli")]
#[skuld::test]
fn a_start_whose_account_is_gone_names_it(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    let account = AccountGuard::new(&[]);
    let name = account.name.clone();
    install_with(&id, dir.path(), Path::new("/bin/sleep"), &format!("user: {name}\n"));
    drop(account);

    assert_not_started(
        &start_of(guard.id()),
        &id,
        &format!("user `{name}` was not found on this machine. (exit code 217)"),
        "217/USER",
    );

    let _again = AccountGuard::named(name, &[]);
    start_of(guard.id()).expect_ok();
    cmd::run("systemctl", &["stop", &format!("{id}.service")]).expect_ok();
}

#[cfg(feature = "cli")]
#[skuld::test]
fn a_start_whose_cwd_is_gone_names_it(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().join("work here");
    fs::create_dir(&cwd).expect("make the cwd");
    install_with(
        &id,
        dir.path(),
        Path::new("/bin/sleep"),
        &format!("cwd: '{}'\n", cwd.display()),
    );
    fs::remove_dir(&cwd).expect("remove the cwd");

    assert_not_started(
        &start_of(guard.id()),
        &id,
        &format!("its `cwd` {} does not exist. (exit code 200)", cwd.display()),
        "200/CHDIR",
    );

    fs::write(&cwd, "").expect("put a file there");
    assert_not_started(
        &start_of(guard.id()),
        &id,
        &format!("its `cwd` {} is not a directory. (exit code 200)", cwd.display()),
        "200/CHDIR",
    );

    fs::remove_file(&cwd).expect("remove the file");
    fs::create_dir(&cwd).expect("make the cwd again");
    start_of(guard.id()).expect_ok();
}

/// The program's path has a space in it, and a `$`, which a unit file needs written in another way.
#[cfg(feature = "cli")]
#[skuld::test]
fn a_command_whose_interpreter_is_missing_names_it(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    let program = dir.path().join("pro $gram");
    let write = |interpreter: &str| {
        fs::write(&program, format!("#!{interpreter}\nexec sleep infinity\n")).expect("write the program");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("chmod the program");
    };
    install_with(&id, dir.path(), &program, "");

    assert_not_started(
        &start_of(guard.id()),
        &id,
        &format!("{} does not exist. (exit code 203)", program.display()),
        "203/EXEC",
    );

    write("/nonexistent/sh -e");
    assert_not_started(
        &start_of(guard.id()),
        &id,
        &format!(
            "{} names the interpreter /nonexistent/sh, which does not exist. (exit code 203)",
            program.display()
        ),
        "203/EXEC",
    );

    write("/bin/sh");
    start_of(guard.id()).expect_ok();
}

/// Drop-ins after which goetia cannot blame the spec's path: another program, another tree, an `ExecStartPost=`, or
/// anything else. The spec's program is missing, and the error is still systemd's own.
#[cfg(feature = "cli")]
#[skuld::test]
fn a_drop_ins_program_is_not_blamed_on_the_spec(#[fixture(systemd_group)] _group: &Group) {
    let dir = tempfile::tempdir().expect("tempdir");
    let program = dir.path().join("program");
    for dropin in [
        "[Service]\nExecStart=\nExecStart=/nonexistent/of-the-drop-in\n".to_string(),
        format!("[Service]\nRootDirectory={}\n", dir.path().display()),
        // The spec's program is what systemd runs here, and could have run and ended with the code itself.
        "[Service]\nExecStartPost=/bin/true\n".to_string(),
        // Something else is at the spec's path in the service's tree.
        format!("[Service]\nTemporaryFileSystem={}\n", dir.path().display()),
        "[Service]\nEnvironment=OTHER=1\n".to_string(),
    ] {
        let id = support::random_test_id();
        let guard = ServiceGuard::new(&id);
        install_with(&id, dir.path(), &program, "");
        write_dropin_text(&id, &dropin);

        assert_names_no_cause(&start_of(guard.id()), &id, "203/EXEC");
    }
}

/// The error of a failed start is systemd's own, over its `status`.
#[cfg(feature = "cli")]
#[track_caller]
fn assert_names_no_cause(run: &cmd::Run, id: &str, status: &str) {
    assert_eq!(run.code, Some(1), "{run}");
    assert!(run.stderr.contains(&format!("Job for {id}.service failed")), "{run}");
    assert!(run.stderr.contains(&format!("status={status}")), "{run}");
    assert!(!run.stderr.contains("does not exist"), "{run}");
    assert!(!run.stderr.contains("was not found"), "{run}");
}

/// Fedora ships such a drop-in. It applies to every service of the host for as long as it is there.
#[cfg(feature = "cli")]
#[skuld::test]
fn a_drop_in_a_package_ships_for_every_service_keeps_the_cause(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    let program = dir.path().join("program");
    install_with(&id, dir.path(), &program, "");
    let packaged = PathBuf::from("/usr/lib/systemd/system/service.d");
    // `create_dir` is atomic, so the guard is of a directory this test made.
    let _made = fs::create_dir(&packaged).ok().map(|()| DirGuard::new(packaged.clone()));
    let dropin = packaged.join(format!("10-{id}.conf"));
    let _dropin = FileGuard::new(dropin.clone());
    fs::write(&dropin, "[Service]\nTimeoutStopFailureMode=abort\n").expect("write the drop-in");
    cmd::run("systemctl", &["daemon-reload"]).expect_ok();
    let shown = cmd::run(
        "systemctl",
        &["show", "--property=DropInPaths", &format!("{id}.service")],
    );
    assert!(shown.stdout.contains(dropin.to_str().unwrap()), "{shown}");

    assert_not_started(
        &start_of(guard.id()),
        &id,
        &format!("{} does not exist. (exit code 203)", program.display()),
        "203/EXEC",
    );
}

/// The unit file is edited and not reloaded: systemd runs the old text.
#[cfg(feature = "cli")]
#[skuld::test]
fn a_file_that_is_not_reloaded_names_no_cause(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    install_with(&id, dir.path(), &dir.path().join("program"), "");
    // A failed unit stays loaded, with the text it was loaded from.
    start_of(guard.id());
    let path = unit_path(guard.id());
    let text = fs::read_to_string(&path).expect("read the unit");
    let text = text.replacen("[Service]\n", "[Service]\nMemoryMax=8G\n", 1);
    fs::write(&path, text).expect("edit the unit");

    assert_names_no_cause(&start_of(guard.id()), &id, "203/EXEC");
}

/// goetia in a mount namespace of its own: what it sees at a path can be another thing than systemd does.
#[cfg(feature = "cli")]
#[skuld::test]
fn a_goetia_in_another_mount_namespace_names_no_cause(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    install_with(&id, dir.path(), &dir.path().join("program"), "");

    let run = cmd::run(
        "unshare",
        &[
            "--mount",
            "--propagation",
            "private",
            env!("CARGO_BIN_EXE_goetia"),
            "daemon",
            "start",
            guard.id(),
        ],
    );

    assert_names_no_cause(&run, &id, "203/EXEC");
}

/// `getent` asks where systemd asks, so the account is said to be missing only where `getent` ran and found none: not
/// where it finds one that is not in `/etc/passwd`, fails in another way, or is not there.
#[cfg(feature = "cli")]
#[skuld::test]
fn an_account_is_missing_only_where_getent_finds_none(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let dir = tempfile::tempdir().expect("tempdir");
    let account = AccountGuard::new(&[]);
    let name = account.name.clone();
    install_with(&id, dir.path(), Path::new("/bin/sleep"), &format!("user: {name}\n"));
    drop(account);
    let start = ["daemon", "start", guard.id()];
    for before in ["exit 0", "exit 1", "exit 3"] {
        let stand_in = tempfile::tempdir().expect("tempdir");
        let said = cmd::run_command(&mut goetia_logging(stand_in.path(), "getent", before, &start));
        assert_names_no_cause(&said, &id, "217/USER");
    }

    let without = tempfile::tempdir().expect("tempdir");
    for program in ["systemctl", "journalctl"] {
        std::os::unix::fs::symlink(Path::new("/usr/bin").join(program), without.path().join(program))
            .expect("link the program");
    }
    let mut goetia = Command::new(env!("CARGO_BIN_EXE_goetia"));
    let said = cmd::run_command(goetia.args(start).env("PATH", without.path()));
    assert_names_no_cause(&said, &id, "217/USER");

    // The real one.
    let asked = tempfile::tempdir().expect("tempdir");
    let said = cmd::run_command(&mut goetia_logging(asked.path(), "getent", ":", &start));
    assert_not_started(
        &said,
        &id,
        &format!("user `{name}` was not found on this machine. (exit code 217)"),
        "217/USER",
    );
    let log = fs::read_to_string(asked.path().join("log")).expect("read the log");
    assert_eq!(log, format!("passwd -- {name}\n"));
}

/// systemd tries a unit with `Restart=` again by itself, before a start that is asked for and after it. Only the lines
/// of the try that was asked for are shown: for the first start, and for one of a unit that systemd is already trying.
#[skuld::test]
fn a_failed_start_shows_one_try_of_a_unit_systemd_goes_on_trying(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = ServiceSpec::new(ServiceFields {
        restart: Restart::OnFailure,
        protocol: Protocol::Plain,
        ..support::base_fields(&id, vec!["/etc/hostname".to_string()])
    })
    .map(DaemonSpec::from)
    .unwrap();
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");

    for already in ["not tried", "being tried"] {
        let failed = mgr.start(&spec.common().id, Budget::DEFAULT).unwrap_err();

        let log = failed.log_tail().unwrap_or_else(|| panic!("{already}: {failed:?}"));
        let [goetia::manager::Excerpt::Journal { lines, .. }] = &log.0[..] else {
            panic!("{already}: {log:?}");
        };
        let shown: Vec<_> = lines.iter().map(|line| String::from_utf8_lossy(&line.bytes)).collect();
        let having = |text: &str| shown.iter().filter(|line| line.contains(text)).count();
        assert_eq!(having("Starting "), 1, "{already}: {shown:?}");
        assert_eq!(having("status=203/EXEC"), 1, "{already}: {shown:?}");
        assert_eq!(having("Scheduled restart job"), 0, "{already}: {shown:?}");
    }
}

/// A `Requires=` that fails drops the start job of a unit that is already running, and does not stop it: the start
/// fails, and says nothing of the process.
#[skuld::test]
fn a_start_dropped_for_a_failed_dependency_does_not_say_the_daemon_is_down(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let needed = ServiceGuard::new(format!("{id}-needed"));
    let mgr = Systemd::new();
    let spec = mk(&id);
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    let pid = main_pid(&id);
    fs::write(
        unit_path(needed.id()),
        "[Service]\nType=oneshot\nExecStart=/bin/false\n",
    )
    .expect("write the unit");
    write_dropin_text(
        guard.id(),
        &format!("[Unit]\nRequires={0}.service\nAfter={0}.service\n", needed.id()),
    );

    let failed = mgr.start(&spec.common().id, Budget::DEFAULT).unwrap_err();

    assert_eq!(main_pid(&id), pid, "the daemon went on running");
    let said = failed.report().to_string();
    assert!(matches!(failed, goetia::Error::Command { .. }), "{failed:?}");
    assert!(said.contains("A dependency job for"), "{said}");
}

#[skuld::test]
fn uninstall_leaves_nothing(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = mk(&id);
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");
    mgr.enable(&spec.common().id).expect("enable");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    write_dropin(&id);

    mgr.uninstall(&spec.common().id, RunInFlight::Stop).expect("uninstall");

    assert!(!unit_path(&id).exists(), "fragment must be gone");
    assert!(!dropin_dir(&id).exists(), "drop-in directory must be gone");
    assert!(
        fs::symlink_metadata(wants_symlink(&id)).is_err(),
        "the `.wants` symlink must be gone"
    );
}

// Residual artifacts: absence is about the id, not about the fragment file ============================================

/// The state `uninstall`'s own partial-failure path leaves behind when removing the drop-in
/// directory fails after the fragment is already gone: the retry it tells you to run must not then
/// exit `0` and print "nothing to do". `install` on this exact state is
/// `install_refuses_a_stray_dropin_with_no_fragment`'s `RefuseForeign`, and two verbs must not
/// describe one filesystem state differently.
#[cfg(feature = "cli")]
#[skuld::test]
fn uninstall_refuses_an_id_whose_fragment_is_gone_but_whose_dropin_remains(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id); // removes the drop-in directory
    write_dropin(guard.id()); // no fragment ever written
    assert!(!unit_path(guard.id()).exists(), "the fragment is what this state lacks");

    let (code, out, err) = uninstall_via_cli(guard.id());

    assert_ne!(code, ExitCode::Success.code(), "stdout:\n{out}\nstderr:\n{err}");
    assert!(!out.contains("not installed (nothing to do)"), "{out}");
    assert!(
        dropin_dir(guard.id()).exists(),
        "and the drop-in survives: goetia cannot tell its own leftover from an administrator's \
         override of a unit shipped in /usr/lib, so it removes neither"
    );
}

/// The same for the other artifact that outlives the fragment. `systemctl disable` is impossible
/// once the `[Install]` section is gone, so this link keeps the id enrolled at boot
/// — the very reason the exit-code table gives for `disable` returning `1` here.
#[cfg(feature = "cli")]
#[skuld::test]
fn uninstall_refuses_an_id_whose_fragment_is_gone_but_whose_enablement_link_remains(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = support::random_test_id();
    let link = wants_symlink(&id);
    // No `ServiceGuard`: the id never gets a fragment, so only the planted link needs removing.
    let _cleanup = FileGuard::new(link.clone());
    // Like `systemctl enable`, create `multi-user.target.wants` if missing and leave it behind.
    fs::create_dir_all(link.parent().expect("the link has a parent")).expect("create the wants directory");
    std::os::unix::fs::symlink(unit_path(&id), &link).expect("plant a dangling .wants link");

    let (code, out, err) = uninstall_via_cli(&id);

    assert_ne!(code, ExitCode::Success.code(), "stdout:\n{out}\nstderr:\n{err}");
    assert!(!out.contains("not installed (nothing to do)"), "{out}");
    assert!(fs::symlink_metadata(&link).is_ok(), "and the link survives, unremoved");
}

#[skuld::test]
fn install_refuses_a_stray_enablement_link_with_no_fragment(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let link = wants_symlink(guard.id());
    // Like `systemctl enable`, create `multi-user.target.wants` if missing and leave it behind.
    fs::create_dir_all(link.parent().expect("the link has a parent")).expect("create the wants directory");
    std::os::unix::fs::symlink(unit_path(guard.id()), &link).expect("plant a dangling .wants link");

    let mgr = Systemd::new();
    let outcome = mgr
        .install(&mk(guard.id()), false)
        .expect("install over a stray enablement link");
    assert!(
        matches!(outcome, Outcome::RefuseForeign { .. }),
        "adopting it would enroll the new daemon at boot without anyone asking, got {outcome:?}"
    );
    assert!(!unit_path(guard.id()).exists(), "no fragment must be written");
}

/// The read-only verb has to agree too, or `status` calls the id empty while `install` calls it
/// foreign — the same disagreement one step removed.
#[skuld::test]
fn status_does_not_call_an_id_with_a_stray_dropin_not_installed(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    write_dropin(guard.id());

    let err = Systemd::new()
        .status(&Id::try_from(guard.id().to_string()).expect("valid id"))
        .expect_err("a stray drop-in is not a reportable daemon");
    assert!(
        matches!(err, goetia::Error::Foreign { .. }),
        "must not be NotInstalled: {err:?}"
    );
}

/// The refusal for an id with no fragment names what is left, so the user has the paths to remove
/// without hunting for them. (`install` over the same state is `decide`'s generic foreign refusal;
/// only `status` and the other verbs carry this recovery.)
#[skuld::test]
fn status_of_residue_names_the_leftover_paths(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    write_dropin(guard.id());

    let err = Systemd::new()
        .status(&Id::try_from(guard.id().to_string()).expect("valid id"))
        .expect_err("a stray drop-in is not a reportable daemon");
    let goetia::Error::Foreign { recovery, .. } = &err else {
        panic!("residue is foreign, not absent and not undetermined: {err:?}");
    };
    assert!(
        recovery
            .note
            .as_ref()
            .is_some_and(|note| note.contains(&dropin_dir(guard.id()).display().to_string())),
        "the recovery must name the leftover directory: {recovery:?}"
    );
}

/// A fragment goetia wrote for a spec naming a Windows account (a SID) carries goetia's marker, so
/// it is goetia's, but the systemd backend cannot render that spec: it is `OursUnusable` in `list`
/// and an error in `status`.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn list_reports_a_sid_account_as_ours_unusable(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let mut spec = service_fields(mk(guard.id()));
    spec.common.user = User::Id(AccountId::Sid("S-1-5-21-1-2-3-1001".to_string()));
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
    let text = generate::units(&spec, &Identity { user: "0".to_string() })
        .unwrap()
        .service;
    fs::write(unit_path(guard.id()), text).expect("seed a unit whose spec names a SID");
    cmd::run("systemctl", &["daemon-reload"]).expect_ok();

    let mgr = Systemd::new();
    let cannot_render = mgr
        .preview_install(&spec)
        .expect_err("a spec naming a SID cannot be rendered")
        .report()
        .to_string();
    let listed = mgr
        .list()
        .expect("one unrenderable unit must not take down the listing");
    let reason = listed
        .iter()
        .find_map(|entry| match entry {
            Installed::OursUnusable { name, .. } if name == guard.id() => entry.unusable_reason(),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a marked fragment is ours even when its spec cannot be rendered: {listed:?}"));
    assert_eq!(
        reason,
        format!("marked ours, but its embedded spec cannot be regenerated: {cannot_render}")
    );

    let err = mgr
        .status(&Id::try_from(guard.id().to_string()).expect("valid id"))
        .expect_err("a spec that cannot be rendered has no status to report");
    assert_eq!(
        err.report().to_string(),
        format!(
            "`{}`'s embedded spec cannot be regenerated: {cannot_render}",
            guard.id()
        )
    );
}

// A read that failed establishes no ownership =========================================================================

/// A drop-in directory the caller cannot open leaves goetia unable to say whether *anything* is
/// installed at the id. Reporting `unusable` for it — "goetia owns the id but cannot report on
/// it", whose published remedy is `uninstall` — would put goetia's name and destructive advice on
/// what is just as plausibly an administrator's override of a unit shipped elsewhere.
#[cfg(feature = "cli")]
#[skuld::test]
fn status_reports_undetermined_for_a_dropin_directory_it_cannot_read(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    write_unreadable_dropin(guard.id());
    assert!(!unit_path(guard.id()).exists(), "no fragment: this is the absence path");

    let output = run_unelevated(&["daemon", "status", guard.id(), "--json"]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let context = format!("stdout:\n{stdout}\nstderr:\n{stderr}");

    // Doubles as proof that the denial actually happened: root reads that directory fine and finds
    // one `.conf`, which reports `foreign`. So a run whose reader was not unprivileged fails here
    // instead of passing vacuously.
    assert!(stdout.contains(r#""kind":"undetermined""#), "{context}");
    assert_eq!(output.status.code(), Some(4), "{context}");
    assert!(
        stdout.contains(&format!("{}.service.d", guard.id())),
        "the message must name the path that could not be read: {context}"
    );
    assert!(
        stdout.contains("Run the command as root"),
        "and say what would make it readable: {context}"
    );
    assert!(
        !stdout.contains("uninstall"),
        "nothing here establishes that the drop-in is goetia's to remove: {context}"
    );
}

/// The same absence path `status` takes above, reached through `diff` instead: with no fragment,
/// `residue`'s drop-in scan is what would have answered "is anything at this id", and it did not
/// complete. `4`, not the `1` `diff`'s catch-all `Err` arm gives: it was asked a question and could
/// not determine the answer — the same reasoning that already puts `Outcome::RefuseUnusable` at
/// `4` there.
#[cfg(feature = "cli")]
#[skuld::test]
fn diff_reports_a_dropin_directory_it_cannot_read_as_indeterminate(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    write_unreadable_dropin(guard.id());
    let (_tempdir, manifest) = world_readable_manifest(guard.id());

    let output = run_unelevated(&["daemon", "diff", "-f", manifest.to_str().expect("a UTF-8 temp path")]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let context = format!("stdout:\n{stdout}\nstderr:\n{stderr}");

    // Root would read the drop-in and report a conflict (`5`), so this cannot pass vacuously either.
    assert_eq!(output.status.code(), Some(4), "{context}");
    assert!(stderr.contains("[ERROR] Cannot tell whether "), "{context}");
    assert!(!stderr.contains("uninstall"), "{context}");
}

/// The fragment is open, read and decoded, so goetia's ownership of this id is an established fact
/// — and `Error::Undetermined` ("cannot tell whether `X` is installed") would deny it
/// about an id goetia just decoded. What the unreadable drop-in directory actually costs is the
/// ability to report on the id, which is `Outcome::RefuseUnusable`.
///
/// `ENOTDIR` rather than `EACCES`, so this runs as root without a second uid: a regular file where
/// `<id>.service.d` has to be fails `read_dir` identically for everyone, and is exactly the shape an
/// elevated `install` meets when the drop-in directory fails for a reason no privilege fixes.
#[skuld::test]
fn install_refuses_an_unreadable_dropin_over_our_own_fragment(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let mgr = Systemd::new();
    mgr.install(&mk(guard.id()), false).expect("install");

    let blocker = dropin_dir(guard.id());
    let _cleanup = FileGuard::new(blocker.clone());
    fs::write(&blocker, "").expect("plant a regular file where the drop-in directory would be");

    let outcome = mgr
        .install(&mk(guard.id()), false)
        .expect("a drop-in read that failed is not a failure to determine whether the id is installed");
    let Outcome::RefuseUnusable { reason, .. } = &outcome else {
        panic!("goetia owns this id and cannot report on it, got {outcome:?}");
    };
    let reason = reason.to_string();
    assert!(
        reason.contains(&blocker.display().to_string()),
        "the refusal must name the path that could not be read: {reason}"
    );
    assert!(
        !reason.contains("cannot determine"),
        "installation and ownership are both established here: {reason}"
    );
    assert!(
        unit_path(guard.id()).exists(),
        "nothing was rewritten, and nothing was removed"
    );
}

/// The same state seen by an unprivileged reader, through the CLI: `diff` must refuse it as an id
/// goetia owns (exit `4`), never report that it cannot tell whether the id is installed.
#[cfg(feature = "cli")]
#[skuld::test]
fn diff_refuses_our_own_fragment_with_an_unreadable_dropin(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    Systemd::new().install(&mk(guard.id()), false).expect("install");
    write_unreadable_dropin(guard.id());
    let (_tempdir, manifest) = world_readable_manifest(guard.id());

    let output = run_unelevated(&["daemon", "diff", "-f", manifest.to_str().expect("a UTF-8 temp path")]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let context = format!("stdout:\n{stdout}\nstderr:\n{stderr}");

    // Root reads the drop-in and reports a conflict (`5`), so a run whose reader was not
    // unprivileged fails here instead of passing vacuously.
    assert_eq!(output.status.code(), Some(4), "{context}");
    assert!(stdout.contains("would be refused"), "{context}");
    assert!(
        !stdout.contains("tell whether") && !stderr.contains("tell whether"),
        "the fragment was read and its marker decoded, so this id's installation is not in doubt: \
         {context}"
    );
}

/// The first read of the path, and the one where a plain `EACCES` is most likely: a drop-in
/// directory is usually world-searchable, while the fragment's own mode governs its readability.
/// `lstat` succeeds for an unreadable regular file on directory-search permission alone, so
/// classifying it from "the open failed and the `lstat` did not" reported `foreign` — "demonstrably
/// not managed by goetia" — about a file whose contents nobody had looked at.
#[cfg(feature = "cli")]
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn status_reports_undetermined_for_a_fragment_it_cannot_read(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    seed_foreign(guard.id());
    fs::set_permissions(unit_path(guard.id()), fs::Permissions::from_mode(0o600)).expect("chmod 0600");

    let output = run_unelevated(&["daemon", "status", guard.id(), "--json"]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let context = format!("stdout:\n{stdout}\nstderr:\n{stderr}");

    // Doubles as proof that the denial actually happened: root reads this fragment fine and reports
    // `foreign`, exit `1`.
    assert!(stdout.contains(r#""kind":"undetermined""#), "{context}");
    assert_eq!(output.status.code(), Some(4), "{context}");
    assert!(
        stdout.contains(&format!("{}.service", guard.id())),
        "the message must name the path that could not be read: {context}"
    );
    assert!(stdout.contains("Run the command as root"), "{context}");
}

// Every drop-in systemd reads is drift ================================================================================

/// `/etc/systemd/system.control` is where `systemctl set-property UNIT PROPERTY=VALUE` writes, and
/// `systemd.unit(5)`'s System Unit Search Path puts it *above* `/etc/systemd/system`. Leaving it
/// unscanned reported an id "up to date" while systemd applied a memory cap goetia never wrote.
#[skuld::test]
fn a_control_dropin_is_drift(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let mgr = Systemd::new();
    mgr.install(&mk(guard.id()), false).expect("install");

    // Non-vacuity: the same id is clean until the drop-in lands.
    assert_eq!(
        mgr.preview_install(&mk(guard.id())).expect("preview"),
        Outcome::UpToDate
    );

    let (dir, _cleanup) = seed_control_dropin("/etc/systemd/system.control", guard.id());

    let outcome = mgr.preview_install(&mk(guard.id())).expect("preview");
    let Outcome::Conflict {
        unclearable_recovery, ..
    } = &outcome
    else {
        panic!(
            "systemd applies {} to this unit, so it is not up to date, got {outcome:?}",
            dir.display()
        );
    };

    // And `--force` cannot resolve it: goetia clears only its own `/etc/systemd/system` drop-in, so
    // forcing would rewrite the fragment, leave this directory, and report the identical conflict
    // next run. The message has to say so and name the directory.
    let recovery = unclearable_recovery
        .as_ref()
        .unwrap_or_else(|| panic!("`--force` is not the remedy here, got {outcome:?}"));
    assert!(
        recovery
            .note
            .as_ref()
            .is_some_and(|note| note.contains(&dir.display().to_string())),
        "the operator needs the path to remove: {recovery:?}"
    );
    assert!(recovery.hint.to_string().contains("daemon-reload"), "{recovery:?}");
}

/// The occupancy half of the same omission: with the fragment gone, `residue` found nothing under
/// the `.control` root, so `uninstall` certified "nothing to do" (exit `0`) for an id systemd still
/// holds configuration for — while `install` on that same state refuses it as foreign.
#[cfg(feature = "cli")]
#[skuld::test]
fn uninstall_refuses_an_id_whose_only_artifact_is_a_control_dropin(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);

    // Non-vacuity: with nothing at the id at all, this is the `0` the assertion below rejects.
    let (code, _out, _err) = uninstall_via_cli(guard.id());
    assert_eq!(code, ExitCode::Success.code(), "an empty id is `nothing to do`");

    // The `/run` root this time, so the two `.control` tests never share a directory to clean up.
    let (dir, _cleanup) = seed_control_dropin("/run/systemd/system.control", guard.id());

    let (code, out, err) = uninstall_via_cli(guard.id());
    let context = format!("stdout:\n{out}\nstderr:\n{err}");
    assert_ne!(
        code,
        ExitCode::Success.code(),
        "`uninstall && echo confirmed gone` must not print here: {context}"
    );
    assert!(
        err.contains(&dir.display().to_string()),
        "and the refusal must name what is still there: {context}"
    );

    // The two verbs must describe one filesystem state the same way.
    let outcome = Systemd::new().preview_install(&mk(guard.id())).expect("preview");
    assert!(
        matches!(outcome, Outcome::RefuseForeign { .. }),
        "install refuses this state, so uninstall cannot call it empty, got {outcome:?}"
    );
}

/// The stated limitation, pinned so it stays deliberate. `systemd.unit(5)` does read
/// `foo-.service.d` for `foo-bar.service`, and goetia does not scan it: it is named for a family of
/// units rather than for this id, so reporting it as this id's `Conflict` would be untrue, and
/// `--force` — the published remedy — rewrites the fragment without touching a directory that
/// governs unrelated units. The id carries its own random component *before* the truncation point,
/// so the directory this seeds belongs to this test alone.
#[skuld::test]
fn a_dash_truncated_dropin_is_not_this_ids_conflict(#[fixture(systemd_group)] _group: &Group) {
    let id = format!("{}-leaf", support::random_test_id());
    let guard = ServiceGuard::new(&id);
    let mgr = Systemd::new();
    mgr.install(&mk(guard.id()), false).expect("install");

    let truncated = guard.id().rsplit_once('-').expect("the id has a dash").0.to_string();
    let dir = PathBuf::from(support::SYSTEMD_UNIT_DIR).join(format!("{truncated}-.service.d"));
    let _cleanup = seed_dropin(&dir, CreatedRoot::default());

    let outcome = mgr.preview_install(&mk(guard.id())).expect("preview");
    assert_eq!(
        outcome,
        Outcome::UpToDate,
        "{} is a sibling of this id's artifact, not part of it",
        dir.display()
    );

    // And the same id's *own* drop-in still is drift, so this is a boundary, not a hole — and one
    // `--force` does resolve, since `/etc/systemd/system/<id>.service.d` is goetia's to clear.
    let _own = seed_dropin(&dropin_dir(guard.id()), CreatedRoot::default());
    let outcome = mgr.preview_install(&mk(guard.id())).expect("preview");
    assert!(
        matches!(
            outcome,
            Outcome::Conflict {
                unclearable_recovery: None,
                ..
            }
        ),
        "`<id>.service.d` is this id's artifact, and goetia's own to clear, got {outcome:?}"
    );
}

/// The regression this boundary exists to prevent. A top-level `service.d` applies to *every*
/// service unit on the host (verified: one `.conf` there reached `cron.service`'s `Documentation=`),
/// so scanning it put every goetia daemon on such a host into a permanent `Conflict` that `--force`
/// rewrote the fragment for and never cleared — force, be told to force again, forever.
///
/// Seeded with an inert `[Unit] Documentation=` rather than the `MemoryMax=` the other drop-in tests
/// use: for as long as this file exists, systemd really is applying it to every service on the
/// machine, including the ones other tests are running.
#[skuld::test]
fn a_top_level_service_d_dropin_is_not_this_ids_conflict(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let mgr = Systemd::new();
    mgr.install(&mk(guard.id()), false).expect("install");

    let dir = PathBuf::from(support::SYSTEMD_UNIT_DIR).join("service.d");
    assert!(
        !dir.exists(),
        "{} already exists on this host; this test would remove an administrator's directory",
        dir.display()
    );
    fs::create_dir(&dir).unwrap_or_else(|e| panic!("mkdir {}: {e}", dir.display()));
    // Built after the mkdir, not before: it is atomic, so on failure nothing was created and a guard
    // would remove a host-wide directory this test did not make.
    let _cleanup = DirGuard::new(dir.clone());
    fs::write(
        dir.join("50-goetia-test.conf"),
        "[Unit]\nDocumentation=https://example.invalid/goetia-test\n",
    )
    .expect("write the host-wide drop-in");
    cmd::run("systemctl", &["daemon-reload"]).expect_ok();

    let outcome = mgr.preview_install(&mk(guard.id())).expect("preview");
    assert_eq!(
        outcome,
        Outcome::UpToDate,
        "a host-wide policy modified no artifact of goetia's, and `--force` could not clear it"
    );
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn list_ignores_foreign_units(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    seed_foreign(guard.id());

    let listed = Systemd::new().list().expect("list");
    assert!(
        !may_account_for(&listed, guard.id()),
        "a foreign unit goetia read in full must not appear in list()"
    );
}

/// `list` needs no elevation: an unprivileged run reports an install it can read as ours, not as
/// `undetermined`. The ids of other daemons on the host are not asserted about.
#[cfg(feature = "cli")]
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn unelevated_list_works(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    Systemd::new().install(&mk(guard.id()), false).expect("install");

    support::list_json(run_unelevated).assert_own(&[id.as_str()]);
}

// Parent directories ==================================================================================================

/// A directory of one test's own under a root goetia makes directories in (`/var/lib`, `/var/log`),
/// which the test makes and removes: the tests of a missing directory cannot use `/tmp`, where goetia
/// makes none.
fn under_root(root: &str, id: &str, what: &str) -> PathBuf {
    PathBuf::from(root).join(format!("{id}-{what}"))
}

fn nobody_spec(id: &str, cwd: Option<&Path>, logs: Option<&Path>) -> DaemonSpec {
    let mut spec = service_fields(mk(id));
    spec.common.user = User::Name("nobody".to_string());
    spec.common.cwd = cwd.map(Path::to_path_buf);
    spec.common.logs = logs.map(Path::to_path_buf);
    ServiceSpec::new(spec).map(DaemonSpec::from).unwrap()
}

/// What a refused directory says, and that no unit was written.
fn refused_directory(err: &goetia::Error, id: &str) -> String {
    let goetia::Error::DirectoryRefused { why, hints, .. } = err else {
        panic!("expected a refused directory, got {err:?}");
    };
    assert!(!unit_path(id).exists(), "a refused install writes no unit");
    let hints: Vec<String> = hints.iter().map(ToString::to_string).collect();
    format!("{why}. {}", hints.join(". "))
}

/// The directories an install makes for a daemon that runs as `nobody`: `cwd` is handed to it, and the
/// log directory stays root's (systemd opens the log as root, and an account that could write the
/// directory could make root append anywhere). The daemon starts: it enters its `cwd` and its log is
/// opened.
#[skuld::test]
fn install_makes_cwd_for_the_account_and_a_log_directory_root_keeps(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    // Creation order: see the module doc of `support::service_guard`.
    let state = under_root("/var/lib", &id, "state");
    let logs = under_root("/var/lib", &id, "logs");
    let _rm_state = DirGuard::new(state.clone());
    let _rm_logs = DirGuard::new(logs.clone());
    let guard = ServiceGuard::new(&id);
    let spec = nobody_spec(guard.id(), Some(&state.join("work")), Some(&logs.join("out.log")));

    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");

    let nobody_gid: u32 = cmd::run("id", &["-g", "nobody"])
        .expect_ok()
        .stdout
        .trim()
        .parse()
        .expect("nobody's gid");
    let seen = |dir: &Path| {
        let meta = fs::metadata(dir).unwrap_or_else(|e| panic!("stat {}: {e}", dir.display()));
        assert!(meta.is_dir(), "{}", dir.display());
        (meta.permissions().mode() & 0o777, meta.uid(), meta.gid())
    };
    assert_eq!(
        seen(&state.join("work")),
        (0o755, uid_of("nobody"), nobody_gid),
        "the cwd is the account's"
    );
    assert_eq!(seen(&state).1, 0, "what is above the cwd stays root's");
    let log_dir = seen(&logs);
    assert_eq!((log_dir.0, log_dir.1), (0o755, 0), "the log directory stays root's");

    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    assert!(logs.join("out.log").is_file(), "systemd opened the log");
}

/// A log directory that was deleted after the install is made again by the next one, which finds the
/// definition up to date and writes nothing: the unit fails at start without it.
#[skuld::test]
fn an_up_to_date_install_makes_a_deleted_log_directory_again(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    // Creation order: see the module doc of `support::service_guard`.
    let logs = under_root("/var/log", &id, "logs");
    let _rm_logs = DirGuard::new(logs.clone());
    let guard = ServiceGuard::new(&id);
    let spec = nobody_spec(guard.id(), None, Some(&logs.join("out.log")));
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");
    fs::remove_dir(&logs).expect("delete the log directory");

    let outcome = mgr.install(&spec, false).expect("install again");

    assert!(matches!(outcome, Outcome::UpToDate), "{outcome:?}");
    assert!(logs.is_dir(), "the second install made the log directory again");
}

/// A write whose `daemon-reload` did not happen leaves the manager holding a running unit as it was
/// loaded: it reads `NeedDaemonReload=yes`. The install that follows finds the files up to date, and
/// reloads. The state is made as a write whose reload failed leaves it: the unit file of the new
/// definition on disk, nothing reloaded.
#[skuld::test]
fn an_up_to_date_install_reloads_a_manager_that_holds_the_old_unit(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let mgr = Systemd::new();
    mgr.install(&mk(guard.id()), false).expect("install");
    mgr.start(&Id::try_from(guard.id()).unwrap(), Budget::DEFAULT)
        .expect("start");
    let newer = ServiceSpec::new(ServiceFields {
        restart: Restart::OnFailure,
        protocol: Protocol::Plain,
        ..support::base_fields(guard.id(), vec!["/bin/sleep".to_string(), "1000000".to_string()])
    })
    .map(DaemonSpec::from)
    .unwrap();
    let text = generate::units(&newer, &Identity { user: "0".to_string() })
        .unwrap()
        .service;
    fs::write(unit_path(guard.id()), text).expect("write the new unit without reloading");
    let [reload] = show_properties(&unit_of(guard.id()), ["NeedDaemonReload"]);
    assert_eq!(reload, "yes", "the manager holds the unit as it was loaded");

    let outcome = mgr.install(&newer, false).expect("install the new definition again");

    assert!(matches!(outcome, Outcome::UpToDate), "{outcome:?}");
    let [reload, exec] = show_properties(&unit_of(guard.id()), ["NeedDaemonReload", "ExecStart"]);
    assert_eq!(reload, "no");
    assert!(exec.contains("1000000"), "the manager loaded the new unit: {exec}");
}

/// A manager that holds a record of a running unit whose file was removed and reloaded, and whose file is
/// then written again with no reload, cannot start the unit (`LoadState` is `error`; `show` may already print
/// the new `ExecStart`). The install that follows finds
/// the files up to date, and reloads: a restart runs the unit as its file says.
#[skuld::test]
fn an_up_to_date_install_reloads_a_manager_that_holds_a_record_of_the_unit_without_a_file(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let mgr = Systemd::new();
    mgr.install(&mk(guard.id()), false).expect("install");
    mgr.start(&Id::try_from(guard.id()).unwrap(), Budget::DEFAULT)
        .expect("start");
    let newer = ServiceSpec::new(ServiceFields {
        restart: Restart::OnFailure,
        protocol: Protocol::Plain,
        ..support::base_fields(guard.id(), vec!["/bin/sleep".to_string(), "1000000".to_string()])
    })
    .map(DaemonSpec::from)
    .unwrap();
    let text = generate::units(&newer, &Identity { user: "0".to_string() })
        .unwrap()
        .service;
    fs::remove_file(unit_path(guard.id())).expect("remove the unit file");
    cmd::run("systemctl", &["daemon-reload"]).expect_ok();
    fs::write(unit_path(guard.id()), text).expect("write the new unit without reloading");
    let [load_state] = show_properties(&unit_of(guard.id()), ["LoadState"]);
    assert!(
        matches!(load_state.as_str(), "not-found" | "error"),
        "the manager holds a record of a unit it cannot load: {load_state}"
    );

    let outcome = mgr.install(&newer, false).expect("install the new definition again");

    assert!(matches!(outcome, Outcome::UpToDate), "{outcome:?}");
    // `Type=exec`: the restart returns once the new process has exec'd.
    cmd::run("systemctl", &["restart", &unit_of(guard.id())]).expect_ok();
    let pid = main_pid(guard.id());
    let argv = fs::read(format!("/proc/{pid}/cmdline")).expect("read the daemon's argv");
    assert_eq!(
        argv, b"/bin/sleep\x001000000\x00",
        "the manager runs the unit as its file says"
    );
}

#[skuld::test]
fn install_refuses_a_missing_directory_outside_the_roots_and_makes_nothing(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    // Creation order: see the module doc of `support::service_guard`.
    let base = std::env::temp_dir().join(format!("{id}-outside"));
    let _rm = DirGuard::new(base.clone());
    let guard = ServiceGuard::new(&id);
    let spec = nobody_spec(guard.id(), Some(&base.join("work")), None);

    let err = Systemd::new().install(&spec, false).expect_err("outside every root");

    let why = refused_directory(&err, guard.id());
    assert!(why.ends_with(". Create it first") && why.contains("/var/lib"), "{why}");
    assert!(!base.exists(), "nothing was made outside the roots");
}

/// A log directory an account other than root can write is refused, existing or made, and the refusal
/// names the writer; the same directory with the write bit gone is accepted.
#[skuld::test]
fn install_refuses_a_log_directory_an_account_can_write(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    // Creation order: see the module doc of `support::service_guard`.
    let dir = under_root("/var/lib", &id, "writable");
    let _rm = DirGuard::new(dir.clone());
    let guard = ServiceGuard::new(&id);
    fs::create_dir(&dir).expect("make the directory");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o775)).expect("chmod 0775");
    let spec = nobody_spec(guard.id(), None, Some(&dir.join("out.log")));
    let mgr = Systemd::new();

    let err = mgr.install(&spec, false).expect_err("a group can write the directory");
    let why = refused_directory(&err, guard.id());
    assert!(why.contains("group") && why.contains(dir.to_str().unwrap()), "{why}");

    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
    mgr.install(&spec, false).expect("only root can write it now");
}

/// The log under the `cwd` handed to the account is the account's to retarget: refused, and what the
/// install made for it is gone.
#[skuld::test]
fn install_refuses_a_log_under_the_cwd_it_hands_to_the_account(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    // Creation order: see the module doc of `support::service_guard`.
    let base = under_root("/var/lib", &id, "nested");
    let _rm = DirGuard::new(base.clone());
    let guard = ServiceGuard::new(&id);
    let cwd = base.join("work");
    let spec = nobody_spec(guard.id(), Some(&cwd), Some(&cwd.join("out.log")));

    let err = Systemd::new()
        .install(&spec, false)
        .expect_err("the account owns the log directory");

    let why = refused_directory(&err, guard.id());
    assert!(why.contains("nobody"), "{why}");
    assert!(!base.exists(), "the failed install removed what it made");
}

/// root's open of the log follows a link at its name: an existing one is refused, and the refusal comes
/// before any directory is made, so the `cwd` the install would have made is not there.
#[skuld::test]
fn install_refuses_a_log_that_is_a_symlink_and_makes_nothing(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    // Creation order: see the module doc of `support::service_guard`.
    let base = under_root("/var/lib", &id, "linked");
    let _rm = DirGuard::new(base.clone());
    let guard = ServiceGuard::new(&id);
    fs::create_dir(&base).unwrap_or_else(|e| panic!("mkdir {}: {e}", base.display()));
    fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
    let log = base.join("out.log");
    std::os::unix::fs::symlink(base.join("target"), &log).expect("plant the link");
    let cwd = base.join("work");
    let spec = nobody_spec(guard.id(), Some(&cwd), Some(&log));

    let err = Systemd::new().install(&spec, false).expect_err("the log is a symlink");

    let why = refused_directory(&err, guard.id());
    assert!(why.contains("symlink"), "{why}");
    assert!(!cwd.exists(), "the cwd was made before the log was judged");
}

#[skuld::test]
fn install_accepts_preexisting_dirs_the_target_account_cannot_write(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let base = std::env::temp_dir().join(format!("{}-preexisting", guard.id()));
    let cwd = base.join("work");
    let log_dir = base.join("logs");
    let _rm = DirGuard::new(base.clone());
    for dir in [&cwd, &log_dir] {
        fs::create_dir_all(dir).unwrap_or_else(|e| panic!("mkdir {}: {e}", dir.display()));
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }

    let spec = nobody_spec(guard.id(), Some(&cwd), Some(&log_dir.join("out.log")));

    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");

    for dir in [&cwd, &log_dir] {
        let meta = fs::metadata(dir).expect("stat");
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o700,
            "{}: mode must be untouched",
            dir.display()
        );
        assert_eq!(meta.uid(), 0, "{}: owner must be untouched", dir.display());
    }
}

/// An ancestor that already exists is never touched, even when a deeper, freshly made component under
/// it is handed to the account.
#[skuld::test]
fn install_leaves_a_preexisting_ancestor_directory_untouched(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    // Creation order: see the module doc of `support::service_guard`.
    let base = under_root("/var/lib", &id, "ancestor");
    let _rm = DirGuard::new(base.clone());
    let guard = ServiceGuard::new(&id);
    fs::create_dir(&base).unwrap_or_else(|e| panic!("mkdir {}: {e}", base.display()));
    fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
    let base_meta_before = fs::metadata(&base).expect("stat base before");

    let cwd = base.join("work");
    let spec = nobody_spec(guard.id(), Some(&cwd), None);

    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");

    let base_meta_after = fs::metadata(&base).expect("stat base after");
    assert_eq!(
        base_meta_after.permissions().mode() & 0o777,
        base_meta_before.permissions().mode() & 0o777,
        "the pre-existing ancestor's mode must be untouched"
    );
    assert_eq!(
        base_meta_after.uid(),
        base_meta_before.uid(),
        "the pre-existing ancestor's owner must be untouched"
    );

    let cwd_meta = fs::metadata(&cwd).expect("stat cwd");
    assert!(cwd_meta.is_dir());
    assert_eq!(
        cwd_meta.uid(),
        uid_of("nobody"),
        "the newly-made leaf must be handed over"
    );
}

/// A spec whose `logs` parent is `logs_parent` and whose `cwd` lies under a regular file, so the
/// install fails on the latter while judging it, before it makes what is missing of the former.
fn spec_failing_on_cwd_after_logs_parent(id: &str, base: &Path, logs_parent: &Path) -> DaemonSpec {
    let file = base.join("file");
    fs::write(&file, b"x").unwrap_or_else(|e| panic!("write {}: {e}", file.display()));
    let mut spec = service_fields(mk(id));
    spec.common.logs = Some(logs_parent.join("out.log"));
    spec.common.cwd = Some(file.join("work"));
    ServiceSpec::new(spec).map(DaemonSpec::from).unwrap()
}

#[skuld::test]
fn an_install_refused_on_its_cwd_makes_none_of_the_directories_it_would_have_made(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = support::random_test_id();
    // Creation order: see the module doc of `support::service_guard`.
    let base = under_root("/var/lib", &id, "undo-made");
    let _rm = DirGuard::new(base.clone());
    let guard = ServiceGuard::new(&id);
    fs::create_dir(&base).unwrap_or_else(|e| panic!("mkdir {}: {e}", base.display()));
    let made = base.join("a").join("b");
    let spec = spec_failing_on_cwd_after_logs_parent(guard.id(), &base, &made);

    let err = Systemd::new()
        .install(&spec, false)
        .expect_err("the cwd is under a file");
    support::assert_failed_on_a_path_under_a_file(&err);

    assert!(!base.join("a").exists(), "the refused install made {}", made.display());
    assert!(base.is_dir(), "a directory that existed before must stay");
}

#[skuld::test]
fn an_install_refused_on_its_cwd_makes_no_new_directory_in_one_that_existed_before(
    #[fixture(systemd_group)] _group: &Group,
) {
    let id = support::random_test_id();
    // Creation order: see the module doc of `support::service_guard`.
    let base = under_root("/var/lib", &id, "undo-preexisting");
    let _rm = DirGuard::new(base.clone());
    let guard = ServiceGuard::new(&id);
    let existing = base.join("logs");
    fs::create_dir_all(&existing).unwrap_or_else(|e| panic!("mkdir {}: {e}", existing.display()));
    let made = existing.join("new");
    let spec = spec_failing_on_cwd_after_logs_parent(guard.id(), &base, &made);

    let err = Systemd::new()
        .install(&spec, false)
        .expect_err("the cwd is under a file");
    support::assert_failed_on_a_path_under_a_file(&err);

    assert!(!made.exists(), "the refused install made {}", made.display());
    assert!(existing.is_dir(), "a directory that existed before must stay");
}

/// Makes a file immutable, so the drop-in clearing that follows an update's write cannot remove it.
struct Immutable(PathBuf);

impl Immutable {
    fn new(path: PathBuf) -> Self {
        // No failure after the unit is written works without this in a container, short of a mount,
        // which the lane keeps out of the container's own namespace.
        let run = cmd::run("chattr", &["+i", path.to_str().unwrap()]);
        assert!(
            run.ok(),
            "this test needs `chattr +i` on {}: the file system must support immutable files\n{run}",
            support::SYSTEMD_UNIT_DIR
        );
        Self(path)
    }
}

impl Drop for Immutable {
    fn drop(&mut self) {
        warn_left_behind(cmd::run_cleanup("chattr", &[&["-i", self.0.to_str().unwrap()]], &[]));
    }
}

/// The unit is replaced, then clearing its drop-in fails: the install fails with the new unit in
/// place, so the directories it made for that unit stay.
#[skuld::test]
fn an_install_that_fails_after_writing_the_unit_keeps_its_directories(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    // Creation order: see the module doc of `support::service_guard`.
    let base = under_root("/var/lib", &id, "late-failure");
    let _rm = DirGuard::new(base.clone());
    let guard = ServiceGuard::new(&id);
    let mgr = Systemd::new();
    mgr.install(&mk(guard.id()), false).expect("install");
    write_dropin(guard.id());
    // Declared after the guard, so it drops first: the guard's cleanup needs the drop-in removable.
    let _immutable = Immutable::new(dropin_dir(guard.id()).join("override.conf"));
    let cwd = base.join("work");
    let mut spec = service_fields(mk(guard.id()));
    spec.common.cwd = Some(cwd.clone());
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();

    mgr.install(&spec, true).expect_err("the drop-in cannot be cleared");

    assert!(
        fs::read_to_string(unit_path(guard.id()))
            .expect("read the unit")
            .contains(cwd.to_str().unwrap()),
        "the update was not written"
    );
    assert!(cwd.is_dir(), "the directories of an installed unit must stay");
}

/// The unit cannot be replaced, after the directories for the new `cwd` and `logs` were made and `cwd`
/// handed to the account: none of them is left, and one that existed before stays. This is the case the
/// undo is for: the write fails with the old unit standing, which names none of the new directories.
#[skuld::test]
fn an_install_whose_unit_write_fails_removes_every_directory_it_made(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    // Creation order: see the module doc of `support::service_guard`.
    let base = under_root("/var/lib", &id, "write-fails");
    let _rm = DirGuard::new(base.clone());
    let guard = ServiceGuard::new(&id);
    fs::create_dir(&base).unwrap_or_else(|e| panic!("mkdir {}: {e}", base.display()));
    let mgr = Systemd::new();
    mgr.install(&mk(guard.id()), false).expect("install");
    let old = fs::read_to_string(unit_path(guard.id())).expect("read the unit");
    // Declared after the guard, so it drops first: the guard's cleanup needs the unit removable.
    let _immutable = Immutable::new(unit_path(guard.id()));
    let cwd = base.join("a").join("work");
    let logs = base.join("b").join("c").join("out.log");
    let spec = nobody_spec(guard.id(), Some(&cwd), Some(&logs));

    let err = mgr.install(&spec, true).expect_err("the unit cannot be replaced");

    assert!(
        err.to_string().contains("quarantine"),
        "the install must fail on the unit, not earlier: {err}"
    );
    assert_eq!(
        fs::read_to_string(unit_path(guard.id())).expect("read the unit"),
        old,
        "the write must not have happened"
    );
    for made in [base.join("a"), base.join("b")] {
        assert!(!made.exists(), "the failed install left {}", made.display());
    }
    assert!(base.is_dir(), "a directory that existed before must stay");
}

// Backslashes =========================================================================================================

/// Values that end in backslashes are written so that systemd reads each back exactly, and the
/// directives after them are not swallowed. Read back from the loaded unit, not from the text.
#[skuld::test]
fn values_ending_in_backslashes_read_back_from_systemd_exactly(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    // Creation order: see the module doc of `support::service_guard`. Under a root, since goetia makes
    // the directories and makes none elsewhere.
    let base = under_root("/var/lib", &id, "backslashes");
    let _rm = DirGuard::new(base.clone());
    let guard = ServiceGuard::new(&id);
    let cwd = PathBuf::from(format!("{}/work\\", base.display()));
    let logs = PathBuf::from(format!("{}/log\\\\\\", base.display()));

    let mut spec = service_fields(mk(guard.id()));
    spec.common.name = "Backslash name\\".to_string();
    // The shell ignores the arguments after the script, so the unit starts and stays up.
    spec.common.command = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "exec sleep infinity".to_string(),
        "C:\\".to_string(),
        "a\\\\b".to_string(),
        " a ".to_string(),
    ];
    spec.common.cwd = Some(cwd.clone());
    spec.common.logs = Some(logs);
    spec.common.env = std::collections::BTreeMap::from([
        ("K".to_string(), "C:\\".to_string()),
        ("L".to_string(), " v ".to_string()),
    ]);
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();

    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");

    let unit = format!("{}.service", guard.id());
    let show = |property: &str| {
        cmd::run("systemctl", &["show", "--property", property, "--value", &unit])
            .expect_ok()
            .stdout
            .trim_end_matches('\n')
            .to_string()
    };
    assert_eq!(show("Description"), "Backslash name\\");
    assert_eq!(show("WorkingDirectory"), cwd.to_str().unwrap());
    // `show` prints the environment re-quoted, with each backslash doubled.
    // A quoted word keeps its edge whitespace; `show` joins the arguments with one space.
    assert_eq!(show("Environment"), "\"K=C:\\\\\" \"L= v \"");
    assert!(
        show("ExecStart").contains("argv[]=/bin/sh -c exec sleep infinity C:\\ a\\\\b  a  ;"),
        "{}",
        show("ExecStart")
    );
    // The line after the description and the working directory was not swallowed.
    assert_eq!(show("User"), "0");

    // `show` does not print the `append:` path, so start the unit: systemd creates the file at
    // exactly that path before it execs, in the working directory it could enter only if it read
    // that one back exactly too.
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    let mut entries: Vec<_> = fs::read_dir(&base)
        .unwrap_or_else(|e| panic!("read {}: {e}", base.display()))
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        [
            std::ffi::OsString::from("log\\\\\\"),
            std::ffi::OsString::from("work\\")
        ]
    );
}

/// systemd takes the executable path as written but substitutes `$FOO`/`${FOO}` and collapses `$$`
/// in `argv[0]`, so a path holding `$` must run the right file and still hand the daemon its own
/// path as `argv[0]`. The directory also holds a space and a `%`, which quote and double the word.
#[skuld::test]
fn an_executable_path_with_dollars_runs_with_the_path_as_argv0(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let base = std::env::temp_dir().join(format!("{id}-argv0"));
    let _rm = DirGuard::new(base.clone());
    let guard = ServiceGuard::new(&id);
    let dir = base.join("x${y}$$z$w %q");
    fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir {}: {e}", dir.display()));
    let executable = dir.join("sh");
    std::os::unix::fs::symlink("/bin/sh", &executable).expect("symlink");
    let out = base.join("cmdline");

    let mut spec = service_fields(mk(guard.id()));
    // `mk` restarts on failure: a failing script would restart forever and `start --wait` never return.
    spec.restart = Restart::Never;
    // The shell lists its own argv, one per line, into the file named by its last argument. The
    // trailing `:` stops dash from exec'ing `tr` in the shell's place (it does that to the last
    // command of `-c`), which would make `/proc/$$/cmdline` read `tr`'s argv.
    spec.common.command = vec![
        executable.to_str().unwrap().to_string(),
        "-c".to_string(),
        "tr '\\000' '\\n' < /proc/$$/cmdline > \"$1\"; :".to_string(),
        "sh".to_string(),
        out.to_str().unwrap().to_string(),
    ];
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();

    Systemd::new().install(&spec, false).expect("install");
    // Blocks until the shell has exited, so the file is complete.
    cmd::run("systemctl", &["start", "--wait", &format!("{}.service", guard.id())]).expect_ok();

    let argv = fs::read_to_string(&out).unwrap_or_else(|e| panic!("read {}: {e}", out.display()));
    assert_eq!(
        argv.lines().next(),
        executable.to_str(),
        "argv[0] of the daemon; all of argv:\n{argv}"
    );
}

// A unit `list` could not read is reported, never omitted =============================================================

/// `list` runs unelevated by design, and a unit shipped non-world-readable (those carrying
/// `LoadCredential=` commonly are 0600) is what it meets. Skipping it certifies "no such daemon" off
/// a read that never happened — the id may be a stranger's *or* goetia's own, and the listing cannot
/// tell which. One unreadable unit still must not take down the listing of every other daemon.
#[cfg(feature = "cli")]
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn unelevated_list_reports_a_unit_it_cannot_read_as_undetermined(#[fixture(systemd_group)] _group: &Group) {
    let readable = support::random_test_id();
    let readable_guard = ServiceGuard::new(&readable);
    Systemd::new()
        .install(&mk(readable_guard.id()), false)
        .expect("install");

    let denied = support::random_test_id();
    let denied_guard = ServiceGuard::new(&denied);
    seed_foreign(denied_guard.id());
    fs::set_permissions(unit_path(denied_guard.id()), fs::Permissions::from_mode(0o600)).expect("chmod 0600");

    let listed = support::list_json(run_unelevated);

    // Root reads this fragment fine and finds no marker, which reports nothing at all — so a run
    // whose reader was not unprivileged fails here instead of passing vacuously.
    assert!(
        listed.ids("undetermined").contains(&Some(denied.clone())),
        "{}",
        listed.context
    );
    assert!(
        !listed.ids("daemons").contains(&Some(denied.clone())),
        "goetia never read the marker, so it cannot list the id as one of its own: {}",
        listed.context
    );
    assert!(
        listed.ids("daemons").contains(&Some(readable.clone())),
        "one unreadable unit must not take down the listing: {}",
        listed.context
    );
}

/// The same denial at the same privilege boundary, over a unit goetia *does* own. The end-to-end
/// proof that an unelevated `daemon list` on a populated host stops exiting `0` with the daemon
/// missing from its document.
#[cfg(feature = "cli")]
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn unelevated_list_reports_a_root_only_unit_as_undetermined(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    Systemd::new().install(&mk(guard.id()), false).expect("install");
    fs::set_permissions(unit_path(guard.id()), fs::Permissions::from_mode(0o600)).expect("chmod 0600");

    let listed = support::list_json(run_unelevated);

    // Root reads it, decodes the marker and lists it under `daemons`, so this cannot pass vacuously
    // either.
    assert!(
        listed.ids("undetermined").contains(&Some(id.clone())),
        "{}",
        listed.context
    );
    assert!(
        !listed.ids("daemons").contains(&Some(id.clone())),
        "a fragment goetia could not open is not a daemon it can report the state of: {}",
        listed.context
    );
}

/// The sibling half of the same property, on the path `residue` exists for: **the fragment is not
/// the id**. An `<id>.service.d` goetia cannot read, with no `<id>.service` at all, is an id whose
/// classification never completed — `status` says exactly that, exit `4` — so a listing that
/// enumerates fragments alone leaves it out and lets `show` answer "is not installed", a negative
/// drawn from a read that established nothing.
///
/// Seeded as a *regular file* where the directory belongs: `read_dir` answers `ENOTDIR` for every
/// uid, root's included, so this holds in an elevated binary rather than only below the privilege
/// boundary.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn list_reports_an_id_whose_dropin_it_cannot_read_with_no_fragment_at_all(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _cleanup = seed_unreadable_dropin_enotdir(&id);
    assert!(!unit_path(&id).exists(), "the fragment must really be absent");

    let listed = Systemd::new()
        .list()
        .expect("one unreadable drop-in must not take down the whole listing");

    assert!(
        listed.iter().any(|entry| matches!(
            entry,
            Installed::Undetermined { name: Some(name), .. } if name == &id
        )),
        "the read that would have classified {id} never completed, so omitting it from the \
         enumeration would say it is not there: {listed:?}"
    );
    assert!(
        !listed
            .iter()
            .any(|entry| matches!(entry, Installed::Ours { spec, .. } if spec.common().id.as_str() == id)),
        "nothing was read, so nothing may be claimed: {listed:?}"
    );

    // The two must describe one filesystem state identically — the divergence this closes was
    // `status` answering `4` for the same id `list` left out entirely.
    let err = Systemd::new()
        .status(&Id::try_from(id.clone()).expect("valid id"))
        .expect_err("a drop-in that could not be read leaves the id unclassified");
    assert!(matches!(err, goetia::Error::Undetermined { .. }), "{err:?}");
}

/// `scan_host`'s cross-root pass, and the dedup that pass makes necessary — both through a real
/// `list()`.
///
/// `residue` counts an `<id>.service.d` under **any** of the twelve search roots, so an id whose
/// only trace is one there is an id `status` already answers `4` for. A scan that enumerated
/// `UNIT_DIR` alone never named that id, and `list` therefore omitted it — the negative conclusion
/// `Installed::Undetermined` exists to forbid, and the exact divergence between the two verbs this
/// branch removes. `list_reports_an_id_whose_dropin_it_cannot_read_with_no_fragment_at_all` seeds
/// under `UNIT_DIR`, so it passes with the cross-root pass deleted; this one does not.
///
/// The second half is what the first makes possible: once two roots can name one id, the
/// `BTreeSet` is all that keeps it to a single entry, and `cli::support::partition_installed`
/// debug-asserts one entry per id.
///
/// `/etc/systemd/system.attached` because the two `.control` roots are already taken by
/// `a_control_dropin_is_drift` and `uninstall_refuses_an_id_whose_only_artifact_is_a_control_dropin`
/// — no two tests share a root to clean up. A regular *file* where the directory belongs, so
/// `read_dir` answers `ENOTDIR`: no privilege dissolves that, which is what leaves the id
/// unclassifiable to the elevated binary CI runs.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn list_names_an_id_whose_only_dropin_is_under_another_search_root(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let mgr = Systemd::new();

    // Non-vacuity: nothing is seeded yet, so this id is absent from the listing and no aggregate
    // stands for it either.
    assert!(
        !may_account_for(&mgr.list().expect("list"), &id),
        "the id must start out unaccounted for, or the assertion below proves nothing"
    );

    let (elsewhere_leaf, _elsewhere) = seed_unreadable_dropin_in_root("/etc/systemd/system.attached", &id);
    assert!(!unit_path(&id).exists(), "the fragment must really be absent");
    assert!(
        !dropin_dir(&id).exists(),
        "and so must anything under the unit directory itself"
    );

    let entries = undetermined_for(&mgr.list().expect("list"), &id);
    match entries.as_slice() {
        [reason] => assert!(
            reason.contains(&elsewhere_leaf.display().to_string()),
            "the entry must name the read that did not complete: {reason}"
        ),
        other => panic!("an id named only outside `UNIT_DIR` is one undetermined entry, not {other:?}"),
    }

    // The same id, now named by two roots at once: still one entry.
    let _own = seed_unreadable_dropin_enotdir(&id);

    let entries = undetermined_for(&mgr.list().expect("list"), &id);
    assert_eq!(entries.len(), 1, "two roots naming one id is still one id: {entries:?}");
}

/// The `reason` of every named `undetermined` entry `listed` carries for `id`.
fn undetermined_for(listed: &[Installed], id: &str) -> Vec<String> {
    listed
        .iter()
        .filter_map(|entry| match entry {
            Installed::Undetermined { name, reason } if name.as_deref() == Some(id) => Some(reason.to_string()),
            _ => None,
        })
        .collect()
}

/// The same defect at the privilege boundary where it is routine — an administrator's drop-in
/// shipped `0700` for a unit that lives in `/usr/lib`, met by an unelevated `list` — and stated as
/// the CLI answers it: `show` may never call an id absent on a listing that did not establish
/// absence.
#[cfg(feature = "cli")]
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn unelevated_show_cannot_call_absent_an_id_whose_dropin_it_could_not_read(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    write_unreadable_dropin(guard.id());
    assert!(!unit_path(guard.id()).exists(), "the fragment must really be absent");

    let listed = support::list_json(run_unelevated);

    // Root reads this drop-in fine and reports nothing at all, so a run whose reader was not
    // unprivileged fails here instead of passing vacuously.
    assert!(
        listed.ids("undetermined").contains(&Some(id.clone())),
        "{}",
        listed.context
    );

    let shown = run_unelevated(&["daemon", "show", &id]);
    assert_eq!(
        shown.status.code(),
        Some(4),
        "`not installed` (exit 1) is the negative this listing cannot support: stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&shown.stdout),
        String::from_utf8_lossy(&shown.stderr)
    );
}

/// A *named* `undetermined` entry blocks exactly one negative answer: the one about the id it
/// names. `Installed::Undetermined`'s null-name rule forbids concluding absence while an entry
/// stands for ids it could not separate — and an entry that names its id separates it, so every
/// other id on the host is still answerable.
///
/// The runnable half of the same defect this branch fixes on Windows, where an aggregate entry
/// standing for one denied service dropped the name it was holding and made `show` answer "could
/// not be determined" for every id on the host, permanently, over one stranger's ACL.
#[cfg(feature = "cli")]
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_named_undetermined_entry_blocks_only_its_own_id(#[fixture(systemd_group)] _group: &Group) {
    let denied = support::random_test_id();
    let denied_guard = ServiceGuard::new(&denied);
    seed_foreign(denied_guard.id());
    fs::set_permissions(unit_path(denied_guard.id()), fs::Permissions::from_mode(0o600)).expect("chmod 0600");

    // Never installed, and nothing on this host is at it.
    let absent = support::random_test_id();
    assert!(!unit_path(&absent).exists(), "the absent id must really be absent");

    // Non-vacuity: the unreadable unit really does reach this reader as a named entry. Without it
    // the assertion below would pass on a host with no `undetermined` entry at all.
    let listed = support::list_json(run_unelevated);
    assert!(
        listed.ids("undetermined").contains(&Some(denied.clone())),
        "{}",
        listed.context
    );

    let blocked = run_unelevated(&["daemon", "show", &denied]);
    assert_eq!(
        blocked.status.code(),
        Some(4),
        "the id the entry names is the one that cannot be answered: stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&blocked.stdout),
        String::from_utf8_lossy(&blocked.stderr)
    );

    let answerable = run_unelevated(&["daemon", "show", &absent]);
    assert_eq!(
        answerable.status.code(),
        Some(1),
        "a named entry stands for its own id and no other, so `not installed` is still sound here: \
         stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&answerable.stdout),
        String::from_utf8_lossy(&answerable.stderr)
    );
}

/// One `*.service` whose bytes are not UTF-8 must neither make `list` return `Err` — taking down
/// the listing of every daemon on the host over a file that belongs to none of them — nor leave a
/// standing `undetermined` entry, which is the same regression one exit code further on. The bytes
/// were obtained: goetia writes UTF-8 ini and nothing else, so this file is positively not goetia's
/// and is omitted exactly like an unmarked one. A foreign `Description=Café` saved as Latin-1
/// otherwise gives the whole host a permanent exit `4`.
///
/// The accepted cost, stated where it is paid: a fragment goetia *did* write and something later
/// corrupted now reads as a stranger's. Ownership lives in the marker, and the marker is in the
/// bytes that would not decode.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn list_omits_a_non_utf8_unit_as_foreign_instead_of_reporting_it(#[fixture(systemd_group)] _group: &Group) {
    let readable = support::random_test_id();
    let readable_guard = ServiceGuard::new(&readable);
    Systemd::new()
        .install(&mk(readable_guard.id()), false)
        .expect("install");

    let undecodable = support::random_test_id();
    let undecodable_guard = ServiceGuard::new(&undecodable);
    fs::write(unit_path(undecodable_guard.id()), NON_UTF8_UNIT).expect("seed a non-UTF-8 unit");

    let listed = Systemd::new()
        .list()
        .expect("one undecodable file must not take down the whole listing");

    assert!(
        !may_account_for(&listed, undecodable_guard.id()),
        "bytes that are not the UTF-8 goetia writes are foreign, so the id is neither claimed nor \
         left undetermined: {listed:?}"
    );
    support::assert_own(&listed, &[readable_guard.id()]);

    // The same file through `status`, so the two cannot describe one machine differently. `Foreign`
    // and not `NotInstalled`: something is demonstrably there.
    let err = Systemd::new()
        .status(&Id::try_from(undecodable.clone()).expect("valid id"))
        .expect_err("a fragment goetia did not write is not a daemon it can report the state of");
    assert!(
        matches!(err, goetia::Error::Foreign { .. }),
        "presence is established and ownership is refused: {err:?}"
    );
}

/// `open(2)` on a FIFO with `O_RDONLY` blocks until a writer arrives. `list` opens every
/// `*.service` name in the unit directory, so classifying by type before opening for reading is
/// what keeps one `mkfifo` from wedging the listing for the whole host.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn list_does_not_hang_on_a_fifo_in_the_unit_directory(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let path = unit_path(&id);
    let _cleanup = FileGuard::new(path.clone());
    mkfifo(&path);

    let listed = without_blocking("Systemd::list", || Systemd::new().list()).expect("list");

    assert!(
        !may_account_for(&listed, &id),
        "a FIFO is not a fragment, and nothing about it was left undetermined: {listed:?}"
    );
}

/// Run `goetia <args>` as an unprivileged user.
///
/// The binary is copied to a world-readable temp path first. Running it in
/// place fails on CI with `runuser: failed to execute ...: Permission denied`,
/// because `nobody` cannot traverse the runner's `/home/runner/work/...`
/// checkout — a directory-permission problem several levels above the binary,
/// not something `chmod` on the binary alone fixes.
///
/// `runuser` (util-linux), not `sudo`: invoked by root it never prompts, and
/// it has none of `sudo`'s `requiretty`/PAM-session pitfalls when spawned from
/// a test process with no controlling terminal.
#[cfg(feature = "cli")]
fn run_unelevated(args: &[&str]) -> std::process::Output {
    run_as("nobody", args)
}

/// [`run_unelevated`] as the account `account`.
#[cfg(feature = "cli")]
pub(crate) fn run_as(account: &str, args: &[&str]) -> std::process::Output {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // Per call, not per process: three tests stage a binary now, and skuld runs them concurrently —
    // two sharing one path would have each `remove_file` the copy the other was still executing.
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let staged = std::env::temp_dir().join(format!("goetia-unelevated-{}-{n}", std::process::id()));
    let _staged = FileGuard::new(staged.clone());
    fs::copy(env!("CARGO_BIN_EXE_goetia"), &staged).expect("stage the binary somewhere traversable");
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).expect("chmod 0755");

    let mut argv = vec!["-u", account, "--", staged.to_str().expect("utf-8 temp path")];
    argv.extend_from_slice(args);
    Command::new("runuser").args(&argv).output().expect("spawn runuser")
}

// Tasks ===============================================================================================================

pub(crate) fn timer_path(id: &str) -> PathBuf {
    PathBuf::from(support::SYSTEMD_UNIT_DIR).join(format!("{id}.timer"))
}

pub(crate) fn timer_wants_symlink(id: &str) -> PathBuf {
    PathBuf::from(support::SYSTEMD_UNIT_DIR)
        .join("timers.target.wants")
        .join(format!("{id}.timer"))
}

/// "Starting `<unit>`...": the manager began a run.
pub(crate) const STARTING: &str = "7d4958e842da4a758f6c1cdc7b36dcc5";

/// What the manager's entries are all written by, as `goetia` asks for them: a unit's own process can
/// write an entry with any `MESSAGE_ID` and `UNIT`.
pub(crate) const FROM_PID_1: &str = "_PID=1";

pub(crate) fn unit_of(id: &str) -> String {
    format!("{id}.service")
}

/// The entries `journalctl` holds for `args`, after a `--sync`, as JSON objects.
fn journalctl_entries(args: &[&str]) -> Vec<Value> {
    cmd::run("journalctl", &["--sync"]).expect_ok();
    let mut all = vec!["-a", "-o", "json", "--no-pager"];
    all.extend_from_slice(args);
    cmd::run("journalctl", &all)
        .expect_ok()
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("journalctl JSON `{line}`: {e}")))
        .collect()
}

/// The manager's own entries holding `matches`, oldest first: `goetia`'s `Scope::Manager`, which reads
/// the system journal (`--system`) and only what PID 1 wrote ([`FROM_PID_1`]).
///
/// `matches` hold no `+`: `_PID=1` is added once, and a `+` would split the query into halves of which
/// only the last has it. A query of two scopes is two calls.
pub(crate) fn manager_entries<S: AsRef<str>>(matches: &[S]) -> Vec<Value> {
    let mut args = vec!["--system"];
    args.extend(matches.iter().map(AsRef::as_ref));
    assert!(
        !args.contains(&"+"),
        "a `+` in a manager query ({args:?}) would leave `_PID=1` out of a half"
    );
    args.push(FROM_PID_1);
    journalctl_entries(&args)
}

/// The entries holding `matches` in every journal file the reader may open, oldest first: `goetia`'s
/// `Scope::Output`. A unit's own output is in the journal of the uid it runs as, which `--system` would
/// hide, and `matches` select it (`_SYSTEMD_UNIT=`, `_TRANSPORT=`).
pub(crate) fn output_entries<S: AsRef<str>>(matches: &[S]) -> Vec<Value> {
    let args: Vec<&str> = matches.iter().map(AsRef::as_ref).collect();
    journalctl_entries(&args)
}

pub(crate) fn field<'a>(entry: &'a Value, name: &str) -> Option<&'a str> {
    entry.get(name)?.as_str()
}

/// The matches of the manager's `Starting` entries of `id`'s unit, which `goetia` reads `last-run` from;
/// read with [`manager_entries`], which adds `_PID=1`.
pub(crate) fn starting_matches(id: &str) -> [String; 2] {
    [format!("UNIT={}", unit_of(id)), format!("MESSAGE_ID={STARTING}")]
}

/// The invocation of every run of `id`'s unit the manager started, oldest first: [`starting_matches`],
/// read from the manager's entries.
pub(crate) fn started_invocations(id: &str) -> Vec<String> {
    manager_entries(&starting_matches(id))
        .iter()
        .map(|entry| {
            field(entry, "INVOCATION_ID")
                .expect("a Starting entry has an invocation")
                .to_string()
        })
        .collect()
}

/// When the manager started the one run of `id`'s unit: the realtime of its one `Starting` entry,
/// which `goetia` reports as `last_run`. Panics unless the unit has exactly one such entry.
pub(crate) fn started_at(id: &str) -> SystemTime {
    let starting = manager_entries(&starting_matches(id));
    let [entry] = starting.as_slice() else {
        panic!("a unit run once has one Starting entry: {starting:?}");
    };
    let micros = field(entry, "__REALTIME_TIMESTAMP").unwrap_or_else(|| panic!("no __REALTIME_TIMESTAMP in {entry:?}"));
    let micros: u64 = micros
        .parse()
        .unwrap_or_else(|e| panic!("__REALTIME_TIMESTAMP {micros:?} of {entry:?}: {e}"));
    SystemTime::UNIX_EPOCH + Duration::from_micros(micros)
}

/// Blocks until the journal holds a `Starting` entry for a run of `id`'s unit. Each turn syncs journald
/// and reads [`started_invocations`] (one query); the wait ends on the entry itself and has no cap.
#[cfg(feature = "cli")]
pub(crate) fn wait_for_started(id: &str) {
    wait::until_paced(Duration::from_millis(100), || !started_invocations(id).is_empty());
}

/// The states of a timer the tests tell apart, from its `ActiveState` and `SubState`.
#[derive(Debug, PartialEq)]
pub(crate) enum TimerState {
    /// `active/waiting`: armed, with a next elapse.
    Waiting,
    /// `active/running`: from its fire until the run it started has ended. It has no next elapse then.
    Running,
    /// `active/elapsed`: no time of its schedule is left.
    Elapsed,
    /// Any other `ActiveState/SubState`.
    Other(String),
}

/// One state of a timer, as the manager held it at one instant.
#[derive(Debug, PartialEq)]
pub(crate) struct TimerRead {
    pub(crate) state: TimerState,
    /// `NextElapseUSecRealtime`, to the microsecond.
    pub(crate) next: Option<SystemTime>,
    /// `LastTriggerUSec`, to the microsecond: `None` for a timer that remembers no elapse. Starting a
    /// timer loads it from the stamp, and a run made up for a missed time sets it, so `None` after an arm
    /// is the proof that neither happened, with no wait for a run that did not come.
    pub(crate) last_trigger: Option<SystemTime>,
}

const SYSTEMD1: &str = "org.freedesktop.systemd1";

/// `busctl --system --json=short <args>`'s reply: its `data`.
fn busctl(args: &[&str]) -> Value {
    let mut busctl = Command::new("busctl");
    busctl.args(["--system", "--json=short"]).args(args);
    let run = cmd::run_command(&mut busctl).expect_ok();
    let reply: Value = serde_json::from_str(&run.stdout).unwrap_or_else(|e| panic!("{e}: {run}"));
    reply.get("data").cloned().unwrap_or_else(|| panic!("no data in {run}"))
}

/// `id`'s timer as the manager's bus object, read over the bus by hand. This is the independent check
/// of goetia's `Busctl` (the unit's object path, the `0` and `NEVER` readings of no time), so it shares
/// none of its code.
struct TimerObject {
    unit: String,
    path: String,
}

impl TimerObject {
    /// Asks the manager where it keeps `id`'s timer, loading it for the answer.
    fn load(id: &str) -> TimerObject {
        let unit = format!("{id}.timer");
        let reply = busctl(&[
            "call",
            SYSTEMD1,
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "LoadUnit",
            "s",
            &unit,
        ]);
        let path = reply[0]
            .as_str()
            .unwrap_or_else(|| panic!("LoadUnit {unit} answered {reply}"))
            .to_string();
        TimerObject { unit, path }
    }

    /// The timer, from one `GetAll` of every interface's properties, so its state and its times are of
    /// one instant. `systemctl show` would print the times to the second.
    ///
    /// Panics on a waiting timer with no next elapse: it would never fire.
    fn read(&self) -> TimerRead {
        let TimerObject { unit, path } = self;
        let all = busctl(&[
            "call",
            SYSTEMD1,
            path,
            "org.freedesktop.DBus.Properties",
            "GetAll",
            "s",
            "",
        ]);
        let property = |name: &str| &all[0][name]["data"];
        let text = |name: &str| {
            property(name)
                .as_str()
                .unwrap_or_else(|| panic!("no {name} of {unit} in {all}"))
        };
        // The manager answers `0` or `USEC_INFINITY` for no time.
        let time = |name: &str| {
            let micros = property(name)
                .as_u64()
                .unwrap_or_else(|| panic!("no {name} of {unit} in {all}"));
            (micros != 0 && micros != u64::MAX).then(|| SystemTime::UNIX_EPOCH + Duration::from_micros(micros))
        };
        let state = match (text("ActiveState"), text("SubState")) {
            ("active", "waiting") => TimerState::Waiting,
            ("active", "running") => TimerState::Running,
            ("active", "elapsed") => TimerState::Elapsed,
            (active, sub) => TimerState::Other(format!("{active}/{sub}")),
        };
        let read = TimerRead {
            state,
            next: time("NextElapseUSecRealtime"),
            last_trigger: time("LastTriggerUSec"),
        };
        assert!(
            !(read.state == TimerState::Waiting && read.next.is_none()),
            "{unit} waits with no next elapse: {read:?}"
        );
        read
    }
}

/// `id`'s timer, read once by [`TimerObject`], which reads the bus by hand and not through goetia's
/// `Busctl`: it is the independent check of `Busctl`.
pub(crate) fn timer_read(id: &str) -> TimerRead {
    TimerObject::load(id).read()
}

/// The first status of `id` that `accept` takes, and `id`'s timer as [`timer_read`] found it just after
/// that read. `accept` gets each status with the timer reads just before and just after it; the wait
/// has no cap.
fn status_between_timer_reads(
    mgr: &dyn ServiceManager,
    id: &Id,
    mut accept: impl FnMut(&TaskStatus, &TimerRead, &TimerRead) -> bool,
) -> (TaskStatus, TimerRead) {
    let timer = TimerObject::load(id.as_str());
    let mut before = timer.read();
    let status = status_until(mgr, id, |status| {
        let after = timer.read();
        let accepted = accept(status, &before, &after);
        before = after;
        accepted
    });
    (status, before)
}

/// The status of `id`, and `id`'s timer as [`timer_read`] found it both just before and just after that
/// status read. A status read the timer changed under is made again; the wait has no cap.
pub(crate) fn status_in_steady_timer(mgr: &dyn ServiceManager, id: &Id) -> (TaskStatus, TimerRead) {
    status_between_timer_reads(mgr, id, |_, before, after| before == after)
}

/// The status of `id`'s armed timer once it reports a next run and `ready` accepts it. For a read right
/// after an `enable` of a schedule that can come due while the test runs: a timer whose run is in flight
/// has no next run, so a read of none is not yet an answer.
///
/// Each status comes from [`status_between_timer_reads`]. A read of none is legitimate when the timer was
/// `active/running` (the wait goes on) or changed under the read (the run ended between the timer's read
/// and goetia's). It is goetia's wrong answer when the timer was `active/waiting` for the same next
/// elapse at both ends of the read: the test fails naming it, and does not wait for a next run that
/// will not come. A timer in any other state will not arm again, and the test fails naming it.
fn armed_status_where(mgr: &dyn ServiceManager, id: &Id, ready: impl Fn(&TaskStatus) -> bool) -> TaskStatus {
    let (status, _) = status_between_timer_reads(mgr, id, |status, before, after| {
        if status.next_run.is_none() {
            for read in [before, after] {
                assert!(
                    matches!(read.state, TimerState::Running | TimerState::Waiting),
                    "the timer of {id} is {read:?} and will not arm again: {status:?}"
                );
            }
            assert!(
                !(before == after && after.state == TimerState::Waiting),
                "goetia read no next run of a timer that was waiting for {:?} before and after the read: {status:?}",
                after.next
            );
        }
        status.next_run.is_some() && ready(status)
    });
    status
}

/// [`armed_status_where`] with nothing more asked of the status.
pub(crate) fn armed_status(mgr: &dyn ServiceManager, id: &Id) -> TaskStatus {
    armed_status_where(mgr, id, |_| true)
}

/// [`armed_status_where`] for a task whose run has ended: the status carries its result too, and the
/// result and the timer's next run are separate reads, either of which can come first.
pub(crate) fn armed_status_with_result(mgr: &dyn ServiceManager, id: &Id) -> TaskStatus {
    armed_status_where(mgr, id, |status| status.last_result.is_some())
}

/// A task that exits with `code` the moment it starts, and runs daily at 03:30.
pub(crate) fn exiting(id: &str, code: i32) -> DaemonSpec {
    goetia::testing::task(
        id,
        vec!["/bin/sh".to_string(), "-c".to_string(), format!("exit {code}")],
        Some("30 3 * * *"),
    )
}

/// The whole life of a task against the real manager: installed idle and unarmed, enabled (its
/// timer armed, its own unit never enabled), run to its end (read back from the journal), disabled,
/// and uninstalled with nothing left behind.
#[skuld::test]
fn a_task_is_installed_armed_run_reported_and_uninstalled(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let spec = exiting(&id, 3);
    let task_id = spec.common().id.clone();
    let mgr = Systemd::new();

    let outcome = mgr.install(&spec, false).expect("install");
    assert!(matches!(outcome, Outcome::Create), "{outcome:?}");
    assert!(unit_path(&id).exists() && timer_path(&id).exists());
    let status = task_status(&mgr, &task_id);
    assert_eq!(status.common.state, State::Idle, "{status:?}");
    assert!(!status.common.enabled, "install never enables: {status:?}");
    assert_eq!(status.next_run, None, "{status:?}");
    assert_eq!((status.last_run, status.last_result), (None, None), "{status:?}");
    assert!(
        matches!(mgr.install(&spec, false), Ok(Outcome::UpToDate)),
        "a task that was just installed is up to date"
    );

    mgr.enable(&task_id).expect("enable");
    let status = armed_status(&mgr, &task_id);
    assert!(status.common.enabled, "{status:?}");
    assert!(
        status.next_run.is_some(),
        "an armed timer has a next elapse: {status:?}"
    );
    assert!(
        timer_wants_symlink(&id).exists(),
        "the timer is linked into timers.target"
    );
    assert!(
        fs::symlink_metadata(wants_symlink(&id)).is_err(),
        "the task's own unit is never enabled"
    );

    // `systemctl start` of a oneshot returns when its program has exited, so this waits on the run.
    let run = cmd::run("systemctl", &["start", &format!("{id}.service")]);
    assert!(!run.ok(), "the run exits 3, which fails the start: {run}");
    cmd::run("journalctl", &["--sync"]).expect_ok();
    let status = armed_status_with_result(&mgr, &task_id);
    assert_eq!(
        status.common.state,
        State::Idle,
        "a failed run is a result, not a state: {status:?}"
    );
    assert_eq!(status.last_result, Some(Exit::Code(3)), "{status:?}");
    assert!(status.last_run.is_some(), "{status:?}");
    assert!(
        status.common.enabled && status.next_run.is_some(),
        "the run left the schedule armed: {status:?}"
    );

    mgr.disable(&task_id).expect("disable");
    let status = task_status(&mgr, &task_id);
    assert!(!status.common.enabled, "{status:?}");
    assert_eq!(status.next_run, None, "{status:?}");
    assert!(!timer_wants_symlink(&id).exists());

    mgr.enable(&task_id).expect("enable again");
    mgr.uninstall(&task_id, RunInFlight::Stop).expect("uninstall");
    assert!(!unit_path(&id).exists(), "the job must be gone");
    assert!(!timer_path(&id).exists(), "the timer must be gone");
    assert!(
        fs::symlink_metadata(timer_wants_symlink(&id)).is_err(),
        "the timer's `.wants` symlink must be gone"
    );
}

/// A service that becomes a task must not keep the boot link that would run the task at every boot,
/// and a task that becomes a service must not keep its timer.
#[skuld::test]
fn a_retyped_daemon_keeps_nothing_of_the_old_kind_that_still_acts(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let service = mk(&id);
    let task = exiting(&id, 0);
    let daemon_id = service.common().id.clone();
    let mgr = Systemd::new();
    mgr.install(&service, false).expect("install the service");
    mgr.enable(&daemon_id).expect("enable the service");
    assert!(
        fs::symlink_metadata(wants_symlink(&id)).is_ok(),
        "the service is enrolled at boot"
    );

    let outcome = mgr.install(&task, false).expect("install the task over the service");

    assert!(matches!(outcome, Outcome::Update { .. }), "{outcome:?}");
    assert!(
        fs::symlink_metadata(wants_symlink(&id)).is_err(),
        "the old boot link would run the task at every boot"
    );
    assert!(timer_path(&id).exists());
    let status = task_status(&mgr, &daemon_id);
    assert!(!status.common.enabled, "a retype drops arming: {status:?}");

    mgr.enable(&daemon_id).expect("enable the task");
    assert!(timer_wants_symlink(&id).exists());

    let outcome = mgr.install(&service, false).expect("install the service over the task");

    assert!(matches!(outcome, Outcome::Update { .. }), "{outcome:?}");
    assert!(!timer_path(&id).exists(), "the timer would start a service's job");
    assert!(
        fs::symlink_metadata(timer_wants_symlink(&id)).is_err(),
        "the timer's link is gone with it"
    );
    let active = cmd::run("systemctl", &["is-active", &format!("{id}.timer")]);
    assert!(!active.ok(), "the timer is not running: {active}");
}

// stop-action =========================================================================================================

/// One property of the unit as `systemctl show` reports it.
fn show_property(id: &str, name: &str) -> String {
    let [value] = show_properties(&unit_of(id), [name]);
    value
}

#[skuld::test]
fn the_units_stop_signal_and_timeout_are_what_systemd_runs(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let usr1 = "sigusr1".parse::<StopSignal>().unwrap();
    let spec = support::stopping_by(
        mk(guard.id()),
        support::tasks::sh("exec /bin/sleep infinity"),
        StopAction {
            send_signal: usr1,
            timeout: Some(Duration::from_secs(7)),
        },
    );
    Systemd::new().install(&spec, false).expect("install");

    // SIGUSR1 is 10 on Linux, which is how systemd reports it.
    assert_eq!(show_property(guard.id(), "KillSignal"), "10");
    assert_eq!(show_property(guard.id(), "TimeoutStopUSec"), "7s");
}

#[skuld::test]
fn no_timeout_is_an_infinite_stop_timeout_for_systemd(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let spec = support::stopping_by(
        mk(guard.id()),
        support::tasks::sh("exec /bin/sleep infinity"),
        StopAction {
            send_signal: StopSignal::Terminate,
            timeout: None,
        },
    );
    Systemd::new().install(&spec, false).expect("install");

    assert_eq!(show_property(guard.id(), "TimeoutStopUSec"), "infinity");
    assert_eq!(show_property(guard.id(), "KillSignal"), "15");
}

/// A daemon that saves and exits on the signal it is asked with ends cleanly: `stop` returns `Ok`, and
/// the unit's result is `success`, not a kill.
#[skuld::test]
fn a_daemon_that_answers_the_stop_signal_ends_cleanly(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let listener = support::ConnectBack::listen();
    let spec = support::stopping_by(
        mk(guard.id()),
        listener.sh_after("trap 'exit 0' USR1", "/bin/sleep infinity & wait"),
        StopAction {
            send_signal: "sigusr1".parse::<StopSignal>().unwrap(),
            timeout: Some(Duration::from_secs(30)),
        },
    );
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    listener.accept("the daemon to have installed its trap");

    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");

    assert_eq!(show_property(guard.id(), "Result"), "success");
    assert_eq!(show_property(guard.id(), "ExecMainStatus"), "0");
}

/// A daemon that ignores the stop signal is killed once the timeout has passed, and the stop reports
/// stopped: the timeout is the grace, not a wait that fails.
#[skuld::test]
fn a_daemon_that_ignores_the_stop_signal_is_killed_after_the_timeout(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let listener = support::ConnectBack::listen();
    let spec = support::stopping_by(
        mk(guard.id()),
        listener.sh_after("trap '' TERM", "exec /bin/sleep infinity"),
        StopAction {
            send_signal: StopSignal::Terminate,
            timeout: Some(Duration::from_secs(2)),
        },
    );
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    listener.accept("the daemon to be ignoring SIGTERM");

    mgr.stop(&spec.common().id, Some(Budget::Bounded(Duration::from_secs(60))))
        .expect("stop");

    let status = mgr.status(&spec.common().id).expect("status");
    assert_ne!(status.common().state, State::Running, "{status:?}");
    assert_eq!(show_property(guard.id(), "Result"), "timeout");
}

/// `kill` ends the daemon at once, however it traps: no grace to wait out. The daemon reports in after
/// its `trap`, so the stop meets a run that ignores `SIGTERM` and `SIGINT`: it ends by the kill itself
/// (status 9), and not by systemd's stop timeout, which the unit has by default and which is far longer
/// than the stop's own bound.
#[skuld::test]
fn kill_ends_a_daemon_that_ignores_everything_at_once(#[fixture(systemd_group)] _group: &Group) {
    let id = support::random_test_id();
    let guard = ServiceGuard::new(&id);
    let listener = support::ConnectBack::listen();
    let spec = support::stopping_by(
        mk(guard.id()),
        listener.sh_after("trap '' TERM INT", "exec /bin/sleep infinity"),
        StopAction {
            send_signal: StopSignal::Kill,
            timeout: None,
        },
    );
    let mgr = Systemd::new();
    mgr.install(&spec, false).expect("install");
    // No `TimeoutStopSec=` is written, so systemd's own default bounds a process the kernel holds.
    assert_eq!(show_property(guard.id(), "KillSignal"), "9");
    assert_ne!(show_property(guard.id(), "TimeoutStopUSec"), "infinity");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    listener.accept("the daemon to be ignoring SIGTERM and SIGINT");

    // `Budget::DEFAULT` is shorter than systemd's default stop timeout: a stop that had to wait that out
    // would not return `Ok`.
    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");

    let status = mgr.status(&spec.common().id).expect("status");
    assert_ne!(status.common().state, State::Running, "{status:?}");
    assert_eq!(show_property(guard.id(), "ExecMainStatus"), "9", "the run was killed");
    assert_ne!(
        show_property(guard.id(), "Result"),
        "timeout",
        "the stop timeout did not end it"
    );
}
