//! The stock shim's provisioning, against the real file system and SCM: `EmbeddedStockShim` places
//! the shim this crate builds, and `Scm::install` repairs, refuses or accepts what it finds.
//!
//! Everything here writes under `%ProgramFiles%` or sets an owner (Administrators), which needs an
//! elevated token, and runs on CI only. The tests that use the default folder own
//! `%ProgramFiles%\Goetia` for their length: each empties it first and removes it after, and
//! `UNIT_DIR_EXCLUSIVE` keeps them from running beside each other.

use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use goetia::backend::scm::manager::Scm;
use goetia::decide::Outcome;
use goetia::error::Error;
use goetia::manager::{Budget, RunInFlight, ServiceManager as _, State};
use goetia::shim::{
    CheckPermissions, EmbeddedStockShim, FolderCheck, HostCommand, ShimProvider, StandaloneShim, SweepFailure,
};
use goetia::spec::{DaemonFields, DaemonSpec, Protocol, ServiceFields, ServiceSpec, StopAction, StopSignal, User};
use goetia::testing::{Ace, FakeProvider, command, service_fields, units_until_nul, wide_null};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GENERIC_ALL, GetLastError, HANDLE, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, INHERIT_ONLY_ACE, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
};
use windows_sys::Win32::System::Threading::{CreateMutexW, MUTEX_ALL_ACCESS, ReleaseMutex, WaitForSingleObject};

use crate::common::{
    LogDir, ShimGuard, ShimProcess, UNIT_DIR_EXCLUSIVE, embedded_manager, embedded_shim, fixture_command,
    fixture_command_with_exe, manager, other_shim_bytes, preshutdown_of, shim_bytes, simple_spec,
};
use crate::install_helper::INSTALL_AS;
use crate::simple::seed_foreign;
use crate::support::cleanup::{self, DirGuard};
use crate::support::read_goetia::ReadGoetia;
use crate::support::windows_tasks::{marker_of, task_spec, uninstall_leaving_records};
use crate::support::{
    self, ConnectBack, Group, LocalUserGuard, RecordingPrompt, ServiceGuard, WorldReadableExe, install_lock, scm_group,
};

// Folders and files ===================================================================================================

/// `%ProgramFiles%\Goetia`, emptied of an earlier run's leftovers, and removed when the guard drops.
/// Made before anything is written into it.
pub(crate) fn default_folder() -> (PathBuf, DirGuard) {
    let exe = embedded_shim(None).preview().expect("locate the default folder").exe;
    let folder = exe.parent().expect("the shim has a folder").to_path_buf();
    cleanup::remove_or_warn(&folder, true);
    let guard = DirGuard::new(folder.clone());
    (folder, guard)
}

/// A temp folder the test owns, and a folder two levels into it that `provide` must create.
fn temp_shim_folder() -> (DirGuard, PathBuf) {
    let root = DirGuard::new(tempfile::tempdir().expect("tempdir for the shim folder").keep());
    let folder = root.path().join("shims").join("here");
    (root, folder)
}

/// Where the stock shim goes in `folder`.
fn shim_in(folder: &Path) -> PathBuf {
    embedded_shim(Some(folder.to_path_buf()))
        .preview()
        .expect("preview")
        .exe
}

/// The shim files `folder` holds that a repair set aside or a crash left half written.
fn stale_files(folder: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(folder)
        .unwrap_or_else(|e| panic!("read {}: {e}", folder.display()))
        .map(|entry| entry.expect("directory entry").path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy().to_lowercase();
            name.starts_with("goetia-shim-") && name.ends_with(".stale.exe")
        })
        .collect()
}

/// Grants `Users` a right on a path that the permission check refuses, and takes the grant back on
/// drop.
struct Doctored(PathBuf);

impl Doctored {
    const USERS: &'static str = "*S-1-5-32-545";

    /// The right to change `folder`'s permissions.
    fn new(folder: &Path) -> Self {
        Self::grant(folder, "WDAC")
    }

    /// `rights` (as `icacls` spells them) on `path`.
    fn grant(path: &Path, rights: &str) -> Self {
        let doctored = Self(path.to_path_buf());
        let path = path.to_string_lossy();
        support::cmd::run("icacls", &[&path, "/grant", &format!("{}:({rights})", Self::USERS)]).expect_ok();
        doctored
    }
}

impl Drop for Doctored {
    fn drop(&mut self) {
        let path = self.0.to_string_lossy();
        cleanup::warn_left_behind(support::cmd::run_cleanup(
            "icacls",
            &[&[&path, "/remove:g", Self::USERS]],
            &[],
        ));
    }
}

/// `%ProgramFiles%\Goetia` made by goetia (installing a service of its own into it), and then given
/// `Users` the right to change its permissions. The folder is goetia's, owned by Administrators, so
/// the folder check reaches the grant: a folder the test made itself is owned by the runner's
/// account, which the check refuses as an owner before it reads any grant.
///
/// Fields drop in order: the grant is taken back, the service uninstalled (which sweeps the folder
/// away), and the folder removed if anything is left.
struct DoctoredFolder {
    folder: PathBuf,
    _grant: Doctored,
    _service: ShimGuard,
    _dir: DirGuard,
}

impl DoctoredFolder {
    fn new(logs: &LogDir) -> Self {
        let (folder, dir) = default_folder();
        let id = support::random_test_id();
        let service = ShimGuard::new(&id);
        let spec = simple_spec(&id, fixture_command("report", &["1"]), logs);
        embedded_manager(None, CheckPermissions::Enable)
            .install(&spec, false)
            .expect("install, which makes the default folder");
        let grant = Doctored::new(&folder);
        Self {
            folder,
            _grant: grant,
            _service: service,
            _dir: dir,
        }
    }

    /// What the folder holds, by path.
    fn contents(&self) -> Vec<PathBuf> {
        let mut found: Vec<_> = std::fs::read_dir(&self.folder)
            .unwrap_or_else(|e| panic!("read {}: {e}", self.folder.display()))
            .flatten()
            .map(|entry| entry.path())
            .collect();
        found.sort();
        found
    }
}

// Reading permissions =================================================================================================

const FILE_SDDL: &str = "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFX;;;WD)";
const FOLDER_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;WD)";

/// The owner and DACL of `descriptor` as SDDL.
fn sddl_of(descriptor: PSECURITY_DESCRIPTOR) -> String {
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: `descriptor` is live, and `text` is a valid out-pointer.
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut text,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(ok, 0, "write a descriptor as SDDL: {}", std::io::Error::last_os_error());
    // SAFETY: `text` is a NUL-terminated string that stays live until it is freed, once, below.
    unsafe {
        let sddl = String::from_utf16_lossy(units_until_nul(text));
        LocalFree(text.cast());
        sddl
    }
}

/// The owner and DACL of the file or folder `path`, as SDDL.
fn security_of(path: &Path) -> String {
    let wide = wide_null(path).unwrap();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated; the out-pointer for the descriptor is a valid lvalue and
    // the others are not asked for.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    assert_eq!(status, 0, "read the permissions of {}: error {status}", path.display());
    let sddl = sddl_of(descriptor);
    // SAFETY: allocated by `GetNamedSecurityInfoW`, freed once, after the last read.
    unsafe { LocalFree(descriptor) };
    sddl
}

/// `sddl` as the system writes it, so that two spellings of one descriptor are equal.
fn normalised(sddl: &str) -> String {
    let wide = wide_null(sddl).unwrap();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated; the descriptor out-pointer is valid and the size is not asked for.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(ok, 0, "read `{sddl}` as SDDL: {}", std::io::Error::last_os_error());
    let normal = sddl_of(descriptor);
    // SAFETY: allocated by the call above, freed once, after the last read.
    unsafe { LocalFree(descriptor) };
    normal
}

/// Fails unless `path` is owned by Administrators, has a protected DACL, and has exactly the entries
/// of `expected`.
#[track_caller]
fn assert_security(path: &Path, expected: &str) {
    let split = |sddl: &str| {
        let (owner, dacl) = sddl.split_once("D:").unwrap_or_else(|| panic!("no DACL in `{sddl}`"));
        let (flags, entries) = dacl.split_at(dacl.find('(').unwrap_or(dacl.len()));
        (owner.to_string(), flags.to_string(), entries.to_string())
    };
    let actual = security_of(path);
    let (owner, flags, entries) = split(&actual);
    let (want_owner, _, want_entries) = split(&normalised(expected));
    assert_eq!(owner, want_owner, "owner of {}: `{actual}`", path.display());
    assert!(
        flags.contains('P'),
        "the DACL of {} is not protected: `{actual}`",
        path.display()
    );
    assert_eq!(entries, want_entries, "entries of {}: `{actual}`", path.display());
}

#[track_caller]
fn assert_stock_file(path: &Path) {
    assert_security(path, FILE_SDDL);
}

#[track_caller]
fn assert_stock_folder(path: &Path) {
    assert_security(path, FOLDER_SDDL);
}

// Provisioning into a folder the test owns ============================================================================

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn provide_creates_the_file_with_the_protected_dacl(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);

    mgr.install(&spec, false).expect("install");

    let file = shim_in(&folder);
    assert_eq!(std::fs::read(&file).expect("read the placed shim"), shim_bytes());
    assert_stock_file(&file);
    // The folders `provide` made, both of them.
    assert_stock_folder(&folder);
    assert_stock_folder(folder.parent().unwrap());
    assert!(stale_files(&folder).is_empty());
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn provide_is_idempotent(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    mgr.install(&spec, false).expect("install");
    let file = shim_in(&folder);
    let placed = std::fs::metadata(&file).unwrap().modified().unwrap();

    let again = mgr.install(&spec, false).expect("install again");

    assert!(matches!(again, Outcome::UpToDate), "{again:?}");
    assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), placed);
    assert!(stale_files(&folder).is_empty());
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn provide_repairs_wrong_bytes(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    mgr.install(&spec, false).expect("install");
    let file = shim_in(&folder);
    std::fs::write(&file, b"not the shim").expect("overwrite the shim");

    mgr.install(&spec, false).expect("install over a wrong file");

    assert_eq!(std::fs::read(&file).unwrap(), shim_bytes());
    assert_stock_file(&file);
    let aside = stale_files(&folder);
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert_eq!(std::fs::read(&aside[0]).unwrap(), b"not the shim");
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn provide_replaces_a_loose_dacl(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    mgr.install(&spec, false).expect("install");
    let file = shim_in(&folder);
    let path = file.to_string_lossy();
    support::cmd::run("icacls", &[&path, "/grant", "*S-1-5-32-545:(F)"]).expect_ok();

    mgr.install(&spec, false).expect("install over a loose file");

    assert_eq!(std::fs::read(&file).unwrap(), shim_bytes());
    assert_stock_file(&file);
    let aside = stale_files(&folder);
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert!(
        security_of(&aside[0]).contains(";;;BU)"),
        "the file set aside is the loose one: {}",
        security_of(&aside[0])
    );
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn provide_repairs_a_file_that_denies_reading(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    mgr.install(&spec, false).expect("install");
    let file = shim_in(&folder);
    // Administrators, which this test runs as, may not read the file's data: opening it is refused.
    let path = file.to_string_lossy();
    support::cmd::run("icacls", &[&path, "/deny", "*S-1-5-32-544:(RD)"]).expect_ok();
    assert!(std::fs::File::open(&file).is_err(), "the denial must refuse an open");

    let again = mgr.install(&spec, false).expect("install over a file nobody can read");

    assert!(matches!(again, Outcome::UpToDate), "{again:?}");
    assert_eq!(std::fs::read(&file).unwrap(), shim_bytes());
    assert_stock_file(&file);
    let aside = stale_files(&folder);
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert!(
        security_of(&aside[0]).contains("(D;"),
        "the file set aside is the one with the denial: {}",
        security_of(&aside[0])
    );
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn provide_replaces_a_directory_at_the_shim_s_name(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    mgr.install(&spec, false).expect("install");
    let file = shim_in(&folder);
    std::fs::remove_file(&file).expect("delete the shim");
    std::fs::create_dir(&file).expect("put a folder at its name");
    std::fs::write(file.join("inside"), b"x").expect("fill it");

    let again = mgr
        .install(&spec, false)
        .expect("install over a folder at the shim's name");

    assert!(matches!(again, Outcome::UpToDate), "{again:?}");
    assert_eq!(std::fs::read(&file).unwrap(), shim_bytes());
    assert_stock_file(&file);
    let aside = stale_files(&folder);
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert!(aside[0].join("inside").is_file(), "the folder was set aside whole");
}

// Provisioning into %ProgramFiles%\Goetia =============================================================================

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn install_provisions_under_program_files(#[fixture(scm_group)] _group: &Group) {
    let (folder, _folder_guard) = default_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let started = ConnectBack::listen();
    let mgr = embedded_manager(None, CheckPermissions::Enable);
    let spec = simple_spec(&id, fixture_command("report", &[&started.port().to_string()]), &logs);

    mgr.install(&spec, false).expect("install into the default folder");

    let file = embedded_shim(None).preview().unwrap().exe;
    assert_eq!(file.parent(), Some(folder.as_path()));
    assert_eq!(std::fs::read(&file).unwrap(), shim_bytes());
    assert_stock_file(&file);
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the daemon to report in under the shim placed in Program Files");
    assert_eq!(
        mgr.status(&spec.common().id).expect("status").common().state,
        State::Running
    );
    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn install_repairs_deleted_shim(#[fixture(scm_group)] _group: &Group) {
    let (_folder, _folder_guard) = default_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let mgr = embedded_manager(None, CheckPermissions::Enable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    mgr.install(&spec, false).expect("install");
    let file = embedded_shim(None).preview().unwrap().exe;
    std::fs::remove_file(&file).expect("delete the shim");

    let again = mgr.install(&spec, false).expect("install again");

    assert!(matches!(again, Outcome::UpToDate), "{again:?}");
    assert_eq!(std::fs::read(&file).unwrap(), shim_bytes());
    assert_stock_file(&file);
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn install_repairs_tampered_shim(#[fixture(scm_group)] _group: &Group) {
    let (folder, _folder_guard) = default_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let mgr = embedded_manager(None, CheckPermissions::Enable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    mgr.install(&spec, false).expect("install");
    let file = embedded_shim(None).preview().unwrap().exe;
    std::fs::write(&file, b"not the shim").expect("overwrite the shim");

    let again = mgr.install(&spec, false).expect("install again");

    assert!(matches!(again, Outcome::UpToDate), "{again:?}");
    assert_eq!(std::fs::read(&file).unwrap(), shim_bytes());
    assert_stock_file(&file);
    let aside = stale_files(&folder);
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert_eq!(std::fs::read(&aside[0]).unwrap(), b"not the shim");
}

// The folder check ====================================================================================================

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn install_refuses_doctored_folder(#[fixture(scm_group)] _group: &Group) {
    let logs = LogDir::new();
    let doctored = DoctoredFolder::new(&logs);
    let before = doctored.contents();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let mgr = embedded_manager(None, CheckPermissions::Enable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);

    match mgr.install(&spec, false) {
        Err(Error::FolderUnsafe {
            path, account, right, ..
        }) => {
            assert_eq!(path, doctored.folder);
            assert_eq!(right, goetia::testing::CHANGE_PERMISSIONS_OF);
            assert!(account.ends_with("Users"), "{account}");
        }
        other => panic!("a folder Users can change the permissions of must be refused, got {other:?}"),
    }

    let query = support::cmd::run("sc.exe", &["query", &id]);
    assert!(!query.ok(), "nothing may be registered:\n{query}");
    assert_eq!(doctored.contents(), before, "nothing may be written to the folder");
}

/// A host file `Users` can write to is refused though its folder is goetia's: whoever can write to
/// it controls what runs as `LocalSystem`.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn install_refuses_a_host_file_users_can_write_to(#[fixture(scm_group)] _group: &Group) {
    let logs = LogDir::new();
    let (folder, _dir) = default_folder();
    let first_id = support::random_test_id();
    let _first = ShimGuard::new(&first_id);
    let first = simple_spec(&first_id, fixture_command("report", &["1"]), &logs);
    embedded_manager(None, CheckPermissions::Enable)
        .install(&first, false)
        .expect("install, which makes the default folder and the file");
    let host = shim_in(&folder);
    let _grant = Doctored::grant(&host, "W");
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    let standalone = |check| Scm::with_shim(StandaloneShim::new(host.clone(), vec![]), check);

    match standalone(CheckPermissions::Enable).install(&spec, false) {
        Err(Error::FolderUnsafe {
            path, account, right, ..
        }) => {
            assert_eq!(path, host);
            assert_eq!(right, goetia::testing::WRITE_TO);
            assert!(account.ends_with("Users"), "{account}");
        }
        other => panic!("a host file Users can write to must be refused, got {other:?}"),
    }
    let query = support::cmd::run("sc.exe", &["query", &id]);
    assert!(!query.ok(), "nothing may be registered:\n{query}");
    standalone(CheckPermissions::Disable)
        .install(&spec, false)
        .expect("with the check off the same host is accepted");
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn install_checks_the_folder_before_the_marker(#[fixture(scm_group)] _group: &Group) {
    let logs = LogDir::new();
    let doctored = DoctoredFolder::new(&logs);
    let folder = doctored.folder.clone();
    let host = folder.join("host.exe");
    std::fs::write(&host, b"not a goetia host").expect("write a host with no marker");
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    let standalone = |check| Scm::with_shim(StandaloneShim::new(host.clone(), vec![]), check);

    // Both checks would refuse this host; the folder's wins.
    match standalone(CheckPermissions::Enable).install(&spec, false) {
        Err(Error::FolderUnsafe { path, .. }) => assert_eq!(path, folder),
        other => panic!("the folder check must come first, got {other:?}"),
    }
    // Without it, the marker is what refuses: the folder check was what answered above.
    match standalone(CheckPermissions::Disable).install(&spec, false) {
        Err(Error::ShimMarkerMissing { path }) => assert_eq!(path, host),
        other => panic!("the marker check must refuse with the folder check off, got {other:?}"),
    }
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn disable_skips_the_folder_check(#[fixture(scm_group)] _group: &Group) {
    let logs = LogDir::new();
    let doctored = DoctoredFolder::new(&logs);
    let folder = doctored.folder.clone();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let mgr = embedded_manager(None, CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);

    let outcome = mgr
        .install(&spec, false)
        .expect("install into a folder the check would refuse");

    assert!(matches!(outcome, Outcome::Create), "{outcome:?}");
    assert_eq!(std::fs::read(shim_in(&folder)).unwrap(), shim_bytes());
}

// The accounts ========================================================================================================

/// Installs a `protocol: plain` service with `install`, which is given its id, the daemon's
/// executable, and the port the daemon reports in on; starts it, waits for the daemon's report,
/// and stops it. `label` names the account in a failure.
fn runs_as(label: &str, mgr: &Scm, install: impl FnOnce(&str, &str, u16)) {
    runs_as_then(label, mgr, install, |_| {});
}

/// [`runs_as`], then `after_stop` with the id, while the service's guard still holds what it left.
fn runs_as_then(label: &str, mgr: &Scm, install: impl FnOnce(&str, &str, u16), after_stop: impl FnOnce(&str)) {
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    // Held until the service has stopped: the daemon's account cannot run the build tree's binary.
    let exe = WorldReadableExe::new(&id);
    let started = ConnectBack::listen();
    install(&id, &exe.path_str(), started.port());

    let id = goetia::spec::Id::try_from(id.as_str()).expect("a test id is an Id");
    // Unbounded: the subject is whether the account can run the shim, and a first logon under a
    // new account builds a profile, which outruns any fixed number.
    mgr.start(&id, Budget::Unbounded)
        .unwrap_or_else(|e| panic!("{label}: start: {}", e.report()));
    started.accept(&format!("the daemon to report in as {label}"));
    assert_eq!(
        mgr.status(&id).expect("status").common().state,
        State::Running,
        "{label}"
    );
    mgr.stop(&id, Some(Budget::DEFAULT))
        .unwrap_or_else(|e| panic!("{label}: stop: {}", e.report()));
    after_stop(id.as_str());
}

/// A virtual account's SID resolves only once its service exists, which is when the install makes the
/// default log it appends to: the daemon's output of a service with no `logs:` lands in `<id>.log`.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn the_output_of_a_virtual_account_service_lands_in_its_default_log(#[fixture(scm_group)] _group: &Group) {
    const MARKER: &str = "goetia-virtual-account-log-probe";
    let (_folder, _folder_guard) = default_folder();
    let mgr = embedded_manager(None, CheckPermissions::Enable);

    runs_as_then(
        r"NT SERVICE\<id>",
        &mgr,
        |id, exe, port| {
            let base = support::base_fields(
                id,
                fixture_command_with_exe(exe, "write-log", &[&port.to_string(), MARKER]),
            );
            let spec = ServiceSpec::new(ServiceFields {
                common: DaemonFields {
                    user: User::Name(format!(r"NT SERVICE\{id}")),
                    ..base.common
                },
                protocol: Protocol::Plain,
                ..base
            })
            .map(DaemonSpec::from)
            .unwrap();
            mgr.install(&spec, false)
                .unwrap_or_else(|e| panic!("install as a virtual account: {}", e.report()));
        },
        |id| {
            let log = support::shim_default_log(&support::program_data(), id);
            let written = std::fs::read_to_string(&log).unwrap_or_else(|e| panic!("read {}: {e}", log.display()));
            assert!(
                written.matches(MARKER).count() >= 2,
                "the daemon's stdout and stderr are in {}:\n{written}",
                log.display()
            );
        },
    );
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn every_account_type_runs_the_shim(#[fixture(scm_group)] _group: &Group) {
    let (_folder, _folder_guard) = default_folder();
    // A daemon's own log folder is changeable by its own account and no other, so each account has a folder; they
    // are kept until the test ends, after every service has stopped.
    let folders = std::cell::RefCell::new(Vec::new());
    let mgr = embedded_manager(None, CheckPermissions::Enable);

    let as_user = |label: &str, user: fn(&str) -> User| {
        runs_as(label, &mgr, |id, exe, port| {
            let user = user(id);
            let logs = match &user {
                User::Name(account) => LogDir::for_account(account),
                _ => LogDir::new(),
            };
            let spec = ServiceSpec::new({
                let base = service_fields(simple_spec(
                    id,
                    fixture_command_with_exe(exe, "report", &[&port.to_string()]),
                    &logs,
                ));
                ServiceFields {
                    common: DaemonFields { user, ..base.common },
                    ..base
                }
            })
            .map(DaemonSpec::from)
            .unwrap();
            folders.borrow_mut().push(logs);
            mgr.install(&spec, false)
                .unwrap_or_else(|e| panic!("{label}: install: {}", e.report()));
        });
    };
    as_user("LocalSystem", |_| User::Root);
    as_user("LocalService", |_| User::Name("LocalService".to_string()));
    as_user("NetworkService", |_| User::Name("NetworkService".to_string()));
    as_user("NT SERVICE\\<id>", |id| User::Name(format!(r"NT SERVICE\{id}")));

    // A local account needs a password in the installing process's environment: a child.
    // <=14 chars: longer ones make `net user ... /add` prompt about pre-Windows-2000 compatibility.
    let password = "Goetia!Test12";
    let account = format!("gt{:08x}", rand::random::<u32>());
    let _user = LocalUserGuard::create(&account, password);
    let logs = LogDir::for_account(&account);
    runs_as("a local user", &mgr, |id, exe, port| {
        let output = Command::new(support::current_exe_str())
            .arg(INSTALL_AS)
            .args([id, &account, exe])
            .arg(logs.path_for(id))
            .arg(port.to_string())
            .env("GOETIA_SERVICE_PASSWORD", password)
            .output()
            .expect("spawn the install helper");
        assert!(
            output.status.success(),
            "install as a local user failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    });
}

// The pre-shutdown time ===============================================================================================

/// A `protocol: plain` service of `user` whose stop is `stop_action`, never started.
fn plain_stopping_by(id: &str, user: User, stop_action: StopAction, logs: &LogDir) -> DaemonSpec {
    let command = fixture_command("report", &["1"]);
    let plain = simple_spec(id, command.clone(), logs);
    support::run_as(support::stopping_by(plain, command, stop_action), user)
}

fn stopping(send_signal: StopSignal, timeout: Option<u64>) -> StopAction {
    StopAction {
        send_signal,
        timeout: timeout.map(Duration::from_secs),
    }
}

/// The pre-shutdown time is part of the registration: after an `install` it reads back as the stop action's longest wait
/// (`timeout` and the teardown's 10 s; the largest value for no `timeout`; the teardown's 10 s for `kill`), for every
/// account the suite runs a shim as, and an `install` with another `timeout` changes it. A local user is installed by
/// a child, which holds its password, with the default stop action.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn every_account_type_gets_the_preshutdown_time_of_its_stop_action(#[fixture(scm_group)] _group: &Group) {
    let (_folder, _folder_guard) = default_folder();
    let logs = LogDir::new();
    let mgr = embedded_manager(None, CheckPermissions::Enable);
    let secs = Duration::from_secs;

    let as_user = |label: &str, user: fn(&str) -> User| {
        let id = support::random_test_id();
        let _guard = ShimGuard::new(&id);
        for (stop_action, expected) in [
            (StopAction::default(), secs(40)),
            (stopping(StopSignal::Terminate, Some(90)), secs(100)),
            (
                stopping(StopSignal::Terminate, None),
                Duration::from_millis(u64::from(u32::MAX)),
            ),
            (stopping(StopSignal::Kill, None), secs(10)),
            (StopAction::default(), secs(40)),
        ] {
            let spec = plain_stopping_by(&id, user(&id), stop_action, &logs);
            mgr.install(&spec, false)
                .unwrap_or_else(|e| panic!("{label}: install: {}", e.report()));
            assert_eq!(preshutdown_of(&id), expected, "{label}: {stop_action:?}");
        }
    };
    as_user("LocalSystem", |_| User::Root);
    as_user("LocalService", |_| User::Name("LocalService".to_string()));
    as_user("NetworkService", |_| User::Name("NetworkService".to_string()));
    as_user("NT SERVICE\\<id>", |id| User::Name(format!(r"NT SERVICE\{id}")));

    // <=14 chars: longer ones make `net user ... /add` prompt about pre-Windows-2000 compatibility.
    let password = "Goetia!Test12";
    let account = format!("gt{:08x}", rand::random::<u32>());
    let _user = LocalUserGuard::create(&account, password);
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let exe = WorldReadableExe::new(&id);
    let output = Command::new(support::current_exe_str())
        .arg(INSTALL_AS)
        .args([&id, &account, &exe.path_str()])
        .arg(logs.path_for(&id))
        .arg("1")
        .env("GOETIA_SERVICE_PASSWORD", password)
        .output()
        .expect("spawn the install helper");
    assert!(
        output.status.success(),
        "install as a local user failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(preshutdown_of(&id), secs(40), "a local user");
}

/// goetia does not run a `protocol: native` service's stop, so it sets none: a new native service keeps Windows'
/// default whatever its `timeout`. A plain service that becomes native has the value it set put back to that default,
/// once, and becomes plain again with its own.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_native_service_gets_no_preshutdown_time_and_a_plain_one_that_becomes_native_loses_its_own(
    #[fixture(scm_group)] _group: &Group,
) {
    let (_folder, _folder_guard) = default_folder();
    let logs = LogDir::new();
    let mgr = embedded_manager(None, CheckPermissions::Enable);
    let secs = Duration::from_secs;
    let default = secs(10);
    let native = |id: &str, timeout: u64| {
        ServiceSpec::new(ServiceFields {
            stop_action: stopping(StopSignal::Terminate, Some(timeout)),
            ..support::base_fields(id, fixture_command("report", &["1"]))
        })
        .map(DaemonSpec::from)
        .unwrap()
    };

    let fresh = support::random_test_id();
    let _fresh_guard = ShimGuard::new(&fresh);
    mgr.install(&native(&fresh, 120), false)
        .expect("install a native service");
    assert_eq!(
        preshutdown_of(&fresh),
        default,
        "a new native service keeps the default"
    );

    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let plain = plain_stopping_by(&id, User::Root, StopAction::default(), &logs);
    mgr.install(&plain, false).expect("install as plain");
    assert_eq!(preshutdown_of(&id), secs(40), "plain");
    mgr.install(&native(&id, 120), false).expect("install as native");
    assert_eq!(
        preshutdown_of(&id),
        default,
        "the value goetia set is put back when the service becomes native"
    );
    assert_eq!(
        mgr.install(&native(&id, 120), false).expect("install as native again"),
        Outcome::UpToDate,
        "a native service's value is not read, so it is no drift"
    );
    mgr.install(&plain, false).expect("install as plain again");
    assert_eq!(preshutdown_of(&id), secs(40), "plain again");
}

// What `begin_install` checks of a provider ===========================================================================

/// The install renders from the `preview`, so the registration names that host. A provider
/// whose `provide` places another (the sibling shim upgraded while the install waited on the lock,
/// or a `preview` and `provide` that disagree) provides a file the registration does not name:
/// refused as a mismatch, with nothing registered. This install fails before anything is
/// registered, so nothing needs a guard but the temp dir.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn install_refuses_a_host_other_than_the_one_rendered(#[fixture(scm_group)] _group: &Group) {
    let dir = DirGuard::new(tempfile::tempdir().expect("tempdir").keep());
    let logs = LogDir::new();
    let spec = simple_spec(&support::random_test_id(), fixture_command("report", &["1"]), &logs);
    let (rendered, provided) = (dir.path().join("rendered.exe"), dir.path().join("provided.exe"));
    let (provider, calls) = FakeProvider::new(command(&rendered), command(&provided));
    let mgr = Scm::with_shim(provider, CheckPermissions::Disable);

    match mgr.install(&spec, false) {
        Err(Error::ShimHostMismatch {
            rendered: said,
            provided: gave,
        }) => assert_eq!((*said, *gave), (command(rendered), command(provided))),
        other => panic!("a host other than the one the registration names must be refused, got {other:?}"),
    }
    assert_eq!(*calls.lock().unwrap(), ["preview", "sweep", "provide"]);
    assert!(
        matches!(mgr.status(&spec.common().id), Err(Error::NotInstalled { .. })),
        "a refused install registered the service"
    );
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn install_refuses_a_host_with_no_marker(#[fixture(scm_group)] _group: &Group) {
    let dir = DirGuard::new(tempfile::tempdir().expect("tempdir").keep());
    let logs = LogDir::new();
    let spec = simple_spec(&support::random_test_id(), fixture_command("report", &["1"]), &logs);
    let exe = dir.path().join("host.exe");
    std::fs::write(&exe, b"not a goetia host").unwrap();
    let (provider, calls) = FakeProvider::new(command(&exe), command(&exe));
    let mgr = Scm::with_shim(provider, CheckPermissions::Disable);

    match mgr.install(&spec, false) {
        Err(Error::ShimMarkerMissing { path }) => assert_eq!(path, exe),
        other => panic!("a file without the marker is no host, got {other:?}"),
    }
    // Previewed once for the render, before anything is written; then swept and provided, and what
    // was provided is checked against the render.
    assert_eq!(*calls.lock().unwrap(), ["preview", "sweep", "provide"]);
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn install_refuses_a_host_named_by_a_relative_path(#[fixture(scm_group)] _group: &Group) {
    let logs = LogDir::new();
    let spec = simple_spec(&support::random_test_id(), fixture_command("report", &["1"]), &logs);
    let (provider, _) = FakeProvider::new(command(r"bin\host.exe"), command(r"bin\host.exe"));
    let mgr = Scm::with_shim(provider, CheckPermissions::Disable);

    match mgr.install(&spec, false) {
        Err(Error::ShimPathRelative { path }) => assert_eq!(path, PathBuf::from(r"bin\host.exe")),
        other => panic!("a relative host must be refused, got {other:?}"),
    }
}

/// The password of a real account is asked before the install takes the install lock, for a service and a task alike,
/// so no install on the machine waits while a person types: the asking thread does not hold it, and the prompt is asked
/// before the provider's `sweep`, the first call an install makes of it under the lock. The provider then provides a
/// host the render does not name, which fails the install before anything is registered. With nobody to ask, the install
/// is refused at that point: nothing is swept or provided for it.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn the_password_is_asked_before_the_install_lock_is_taken(#[fixture(scm_group)] _group: &Group) {
    use goetia::spec::{DaemonFields, TaskFields, TaskSpec};
    assert!(
        std::env::var_os("GOETIA_SERVICE_PASSWORD").is_none(),
        "precondition: this process holds no password, so the prompt is asked"
    );
    let user = LocalUserGuard::create_random();
    let dir = DirGuard::new(tempfile::tempdir().expect("tempdir").keep());
    let id = support::random_test_id();
    let common = DaemonFields {
        user: User::Name(user.name().to_owned()),
        ..support::base_fields(&id, fixture_command("report", &["1"])).common
    };
    let service = ServiceSpec::new(ServiceFields {
        common: common.clone(),
        protocol: Protocol::Plain,
        ..support::base_fields(&id, Vec::new())
    })
    .map(DaemonSpec::from)
    .unwrap();
    let task = TaskSpec::new(TaskFields {
        common,
        schedule: None,
        stop_action: Default::default(),
    })
    .map(DaemonSpec::from)
    .unwrap();

    for spec in [service, task] {
        let (rendered, provided) = (dir.path().join("rendered.exe"), dir.path().join("provided.exe"));
        let (provider, calls) = FakeProvider::new(command(&rendered), command(&provided));
        let mgr =
            Scm::with_shim(provider, CheckPermissions::Disable).with_password_prompt(RecordingPrompt::new(&calls));

        let failed = mgr.install(&spec, false);
        assert!(matches!(failed, Err(Error::ShimHostMismatch { .. })), "{failed:?}");
        assert_eq!(
            *calls.lock().unwrap(),
            ["preview", RecordingPrompt::ASK, "sweep", "provide"],
            "{}",
            spec.kind()
        );

        let (provider, calls) = FakeProvider::new(command(&rendered), command(&provided));
        let refused = Scm::with_shim(provider, CheckPermissions::Disable).install(&spec, false);
        assert!(matches!(refused, Err(Error::PasswordRequired { .. })), "{refused:?}");
        assert_eq!(*calls.lock().unwrap(), ["preview"], "{}: nobody to ask", spec.kind());
    }
}

/// A host the provider placed that is a link of any kind (a file symlink, a symlink flagged as a directory) is
/// refused as a link, and a missing one as missing, before anything is registered and with the permission check off.
/// Making a symlink needs the elevated token these tests run with.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn install_refuses_a_host_that_is_a_link_or_missing(#[fixture(scm_group)] _group: &Group) {
    let dir = DirGuard::new(tempfile::tempdir().expect("tempdir").keep());
    let logs = LogDir::new();
    let real = dir.path().join("real.exe");
    std::fs::write(&real, b"MZ").unwrap();
    let (file_link, dir_link, missing) = (
        dir.path().join("file-link.exe"),
        dir.path().join("dir-link.exe"),
        dir.path().join("missing.exe"),
    );
    std::os::windows::fs::symlink_file(&real, &file_link).expect("make a file symlink");
    std::os::windows::fs::symlink_dir(&real, &dir_link).expect("make a symlink flagged as a directory");

    for host in [&file_link, &dir_link, &missing] {
        let spec = simple_spec(&support::random_test_id(), fixture_command("report", &["1"]), &logs);
        let (provider, calls) = FakeProvider::new(command(host), command(host));
        let mgr = Scm::with_shim(provider, CheckPermissions::Disable);

        let refused = mgr
            .install(&spec, false)
            .map(drop)
            .expect_err("the host must be refused");

        let named = match &refused {
            Error::ShimHostLink { path } => host != &missing && path == host,
            Error::ShimHostMissing { path } => host == &missing && path == host,
            _ => false,
        };
        assert!(named, "{}: {refused:?}", host.display());
        assert_eq!(*calls.lock().unwrap(), ["preview", "sweep", "provide"]);
        assert!(
            matches!(mgr.status(&spec.common().id), Err(Error::NotInstalled { .. })),
            "{}: a refused install registered the service",
            host.display()
        );
    }
}

// The install lock ====================================================================================================

/// What an install running on its own thread reports to the test.
enum Event {
    /// The provider is inside `provide`, so the install holds the lock.
    Provided,
    Installed(goetia::error::Result<Outcome>),
}

/// The stock shim of this crate through `StandaloneShim`, held in `provide` until the test lets it
/// go.
struct Gated {
    inner: StandaloneShim,
    events: Mutex<mpsc::Sender<Event>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl ShimProvider for Gated {
    fn preview(&self) -> goetia::error::Result<HostCommand> {
        self.inner.preview()
    }

    fn folder(&self) -> goetia::error::Result<Option<PathBuf>> {
        self.inner.folder()
    }

    fn provide(&self, folders: &FolderCheck) -> goetia::error::Result<HostCommand> {
        self.events
            .lock()
            .unwrap()
            .send(Event::Provided)
            .expect("the test is listening");
        // A test that ends early drops its sender, which lets the provider go as a send does.
        let _ = self.release.lock().unwrap().recv();
        self.inner.provide(folders)
    }

    fn sweep(&self, referenced: &[PathBuf], folders: &FolderCheck) -> Result<(), SweepFailure> {
        self.inner.sweep(referenced, folders)
    }
}

/// Runs an install of `spec`, which has the shim as its host, on its own thread, and calls `meanwhile` while the
/// install is stopped inside the provider's `provide`, where the lock is held. The install is then let go. Returns
/// what `meanwhile` returned and how the install ended. A `meanwhile` that panics lets the install go too (the
/// closure owns `release`, which is dropped as it unwinds, before the scope waits for the install thread), so the
/// test fails instead of hanging.
fn install_held_in_provide<T>(spec: &DaemonSpec, meanwhile: impl FnOnce() -> T) -> (T, goetia::error::Result<Outcome>) {
    let (events, happened) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let provider = Gated {
        inner: StandaloneShim::new(PathBuf::from(env!("CARGO_BIN_EXE_goetia-shim")), vec![]),
        events: Mutex::new(events.clone()),
        release: Mutex::new(released),
    };
    let mgr = Scm::with_shim(provider, CheckPermissions::Disable);

    std::thread::scope(|scope| {
        let release = release;
        scope.spawn(|| {
            let installed = mgr.install(spec, false);
            let _ = events.send(Event::Installed(installed));
        });
        match happened.recv().expect("the install reports") {
            Event::Provided => {}
            Event::Installed(result) => panic!("the install ended before `provide`: {result:?}"),
        }
        let returned = meanwhile();
        release.send(()).expect("the provider is waiting");
        match happened.recv().expect("the install reports") {
            Event::Installed(result) => (returned, result),
            Event::Provided => panic!("`provide` ran twice"),
        }
    })
}

/// Calls `probe` with the lock, opened while an install holds it ([`install_held_in_provide`]). The install must then
/// succeed. Returns the lock.
fn probing_the_lock_during_an_install(probe: impl FnOnce(&OwnedHandle)) -> OwnedHandle {
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    let (lock, installed) = install_held_in_provide(&spec, || {
        let lock = install_lock::open().unwrap_or_else(|e| panic!("open the install lock: {e}"));
        probe(&lock);
        lock
    });
    installed.unwrap_or_else(|e| panic!("install: {}", e.report()));
    lock
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn lock_is_exclusive(#[fixture(scm_group)] _group: &Group) {
    let lock = probing_the_lock_during_an_install(|lock| {
        // A zero-timeout wait reads whether the mutex is held and waits for nothing.
        // SAFETY: `lock` is a live handle with `SYNCHRONIZE`.
        let held = unsafe { WaitForSingleObject(lock.as_raw_handle(), 0) };
        assert_eq!(held, WAIT_TIMEOUT, "an install in `provide` must hold the lock");
    });

    // The install has ended, so the lock is free. This thread takes it, and gives it back.
    // SAFETY: as above.
    let free = unsafe { WaitForSingleObject(lock.as_raw_handle(), 0) };
    assert_eq!(free, WAIT_OBJECT_0, "a finished install must release the lock");
    // SAFETY: taken by this thread just above.
    assert_ne!(unsafe { ReleaseMutex(lock.as_raw_handle()) }, 0);
}

/// What a `goetia` that has to wait for the install lock writes first.
const WAITS_FOR_THE_LOCK: &str = r"Waiting for the install lock `Global\goetia-shim` to be released.";

/// A directory with a manifest of `id` as a `protocol: native` service.
fn native_service_manifest(id: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a manifest directory");
    std::fs::write(
        dir.path().join("goetia.yaml"),
        format!(
            "id: {id}\ncommand: ['C:\\Windows\\System32\\cmd.exe', '/c', 'exit 0']\nuser: system\nprotocol: native\n"
        ),
    )
    .expect("write goetia.yaml");
    dir
}

/// A `goetia` that has to wait for the lock an install holds says so on stderr before it waits, in colour where
/// `--color` asks for it, and then takes the lock and ends. Each child is an `uninstall` of an id that is not installed,
/// which takes the lock for its sweep and, as that is a success for an absent id, exits `0`. The install is let go only
/// once every child's note has been read, so no child can have finished without waiting.
///
/// A child that ends without the note fails the assertion. One that waits without saying so hangs the test:
/// the probe waits on the child's stderr, the child on the lock, the lock on the probe. Nothing the test can
/// observe without a timer tells that from a child that has not reached the lock yet, so the CI watchdog
/// ends it.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_goetia_waiting_for_the_install_lock_says_so_on_stderr(#[fixture(scm_group)] _group: &Group) {
    const PLAIN: &str = "[INFO]";
    const STYLED: &str = "\x1b[1m\x1b[36m[INFO]\x1b[0m";
    // stderr is a pipe, which `auto` does not colour.
    const COLOURS: [(&str, &str); 3] = [("auto", PLAIN), ("always", STYLED), ("never", PLAIN)];
    let mut waiting = Vec::new();
    probing_the_lock_during_an_install(|_lock| {
        for (color, label) in COLOURS {
            let id = support::random_test_id();
            let mut child = ReadGoetia::spawn(&["--color", color, "daemon", "uninstall", &id]);
            let said = child.read_up_to(WAITS_FOR_THE_LOCK);
            waiting.push((color, child, said, format!("{label} {WAITS_FOR_THE_LOCK}")));
        }
    });

    // The install has let go, so each child gets the lock and ends.
    assert_eq!(waiting.len(), COLOURS.len(), "the probe ran");
    for (color, child, said, note) in waiting {
        assert_eq!(said, note, "--color={color}");
        let (code, after) = child.end();
        assert_eq!(
            code,
            Some(0),
            "--color={color}: the child must end as an uninstall of an absent id that succeeds; it said after the \
             note: {after:?}"
        );
    }
}

// An install over a deleted service ===================================================================================

/// A service can be deleted at the id while an install waits for the lock, after the install's first look. An install
/// that turns a task into a service waits for that one too, and then reads the id again: a task switched off meanwhile
/// is a conflict, and stays.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_task_changed_while_an_install_waits_for_a_deleted_service_is_read_again(#[fixture(scm_group)] _group: &Group) {
    let logs = LogDir::new();
    let (id, holder) = (support::random_test_id(), support::random_test_id());
    // The holder's guard takes the install lock to uninstall, so it has to drop after the waiting install has ended.
    let _guards = (ShimGuard::new(&id), ShimGuard::new(&holder));
    let task = task_spec(
        &goetia::spec::Id::try_from(id.as_str()).expect("a test id is an Id"),
        vec![support::current_exe_str()],
        Some("30 3 * * *"),
        User::Root,
        None,
    );
    manager().install(&task, false).expect("install the task");
    let dir = native_service_manifest(&id);
    let manifest = dir.path().to_str().expect("a UTF-8 path");
    let holder = simple_spec(&holder, fixture_command("report", &["1"]), &logs);

    let ((mut child, kept), held) = install_held_in_provide(&holder, || {
        let mut child = ReadGoetia::spawn(&["daemon", "install", "-f", manifest]);
        child.read_up_to(WAITS_FOR_THE_LOCK);
        seed_foreign(&id);
        let kept = support::opened_elsewhere(&id);
        support::cmd::run("sc.exe", &["delete", &id]).expect_ok();
        (child, kept)
    });
    held.unwrap_or_else(|e| panic!("the install that held the lock: {}", e.report()));
    child.read_up_to(&format!(
        "Waiting for Windows to finish removing the old service `{id}`."
    ));
    let name = format!(r"\Goetia\{id}");
    support::cmd::run("schtasks.exe", &["/change", "/tn", &name, "/disable"]).expect_ok();
    drop(kept);
    let (code, after) = child.end();

    assert_eq!(code, Some(5), "a conflict; it said after the notice: {after:?}");
    support::cmd::run("schtasks.exe", &["/query", "/tn", &name]).expect_ok();
    let service = support::cmd::run("sc.exe", &["query", &id]);
    assert_eq!(service.code, Some(1060), "no service: {service}");
}

/// `goetia daemon install` right after `goetia daemon uninstall`, while another program has the old service open: it
/// says that it waits, and installs once the program closes the service. The handle is closed only once the notice has
/// been read, so the install cannot have found the service gone.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE])]
fn an_install_says_that_it_waits_for_a_deleted_service_and_then_installs(#[fixture(scm_group)] _group: &Group) {
    let id = support::random_test_id();
    let _guard = ServiceGuard::new(&id);
    let dir = native_service_manifest(&id);
    let manifest = dir.path().to_str().expect("a UTF-8 path");
    let install = ["daemon", "install", "-f", manifest];
    let goetia = |args: &[&str]| support::cmd::run(env!("CARGO_BIN_EXE_goetia"), args).expect_ok();
    goetia(&install);
    let kept = support::opened_elsewhere(&id);
    goetia(&["daemon", "uninstall", &id]);

    let mut child = ReadGoetia::spawn(&install);
    child.read_up_to(&format!(
        "Waiting for Windows to finish removing the old service `{id}`."
    ));
    drop(kept);
    let (code, after) = child.end();

    assert_eq!(code, Some(0), "it said after the notice: {after:?}");
    // Exits 0 only when what is installed is what the manifest says; a deleted service is not installed to it.
    goetia(&["daemon", "diff", "-f", manifest]);
}

/// The DACL of the kernel object `handle` (open with `READ_CONTROL`): whether it is protected, and
/// its entries as the library reads them.
fn dacl_of(handle: HANDLE) -> (bool, Vec<Ace>) {
    let dacl = goetia::testing::kernel_object_dacl(handle, Path::new("the lock"))
        .unwrap_or_else(|e| panic!("read the permissions of the lock: {}", e.report()));
    let entries = dacl
        .aces
        .expect("the lock has a NULL DACL, which grants everyone every right");
    (dacl.protected, entries)
}

/// The lock is for SYSTEM and Administrators alone, each with a plain allow entry that applies to
/// the lock itself and grants every right the mutex has, in a DACL that inherits nothing.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn lock_is_for_system_and_administrators_only(#[fixture(scm_group)] _group: &Group) {
    probing_the_lock_during_an_install(|lock| {
        let (protected, entries) = dacl_of(lock.as_raw_handle());

        assert!(protected, "the lock's DACL must not inherit: {entries:?}");
        let mut trustees: Vec<String> = entries
            .iter()
            .map(|entry| goetia::testing::shown_sid(&entry.trustee))
            .collect();
        trustees.sort();
        assert_eq!(
            trustees,
            ["S-1-5-18", "S-1-5-32-544"],
            "SYSTEM and Administrators alone: {entries:?}"
        );
        for entry in &entries {
            let who = goetia::testing::shown_sid(&entry.trustee);
            assert!(entry.allow, "{who} is allowed, not denied");
            assert!(!entry.conditional, "{who}'s entry has a condition: {entry:?}");
            assert_eq!(
                entry.flags & INHERIT_ONLY_ACE as u8,
                0,
                "{who}'s entry grants nothing to the lock itself: {entry:?}"
            );
            // The kernel stores a generic right as the object's own mask: all of the mutex's rights.
            let full = entry.mask & GENERIC_ALL != 0 || entry.mask & MUTEX_ALL_ACCESS == MUTEX_ALL_ACCESS;
            assert!(
                full,
                "{who} has {:#x}, not every right of the mutex ({MUTEX_ALL_ACCESS:#x})",
                entry.mask
            );
        }
    });
}

/// The lock's name, made now as the user the test runs as, owned by that user, with a DACL of
/// `dacl` (SDDL ACEs). It closes when the handle drops, which is when the name goes.
fn lock_made_by_this_user(dacl: &str) -> OwnedHandle {
    let whoami = support::cmd::run("whoami", &["/user", "/fo", "csv", "/nh"]).expect_ok();
    let sid = whoami
        .stdout
        .trim()
        .rsplit('"')
        .nth(1)
        .unwrap_or_else(|| panic!("no SID in {whoami}"))
        .to_string();
    let sddl = wide_null(format!("O:{sid}D:{dacl}")).unwrap();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated; `descriptor` is a valid out-pointer, freed below.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(
        converted,
        0,
        "build the descriptor: {}",
        std::io::Error::last_os_error()
    );
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let name = wide_null(install_lock::NAME).unwrap();
    // SAFETY: `attributes` points at `descriptor`, live for the call; `name` is NUL-terminated.
    let raw = unsafe { CreateMutexW(&attributes, 0, name.as_ptr()) };
    // SAFETY: read straight after the call; `descriptor` is freed once, after its last use.
    let (existed, created) = unsafe {
        let last = GetLastError();
        let created = std::io::Error::last_os_error();
        LocalFree(descriptor);
        (last == ERROR_ALREADY_EXISTS, created)
    };
    assert!(!raw.is_null(), "create the lock as {sid}: {created}");
    assert!(!existed, "`{}` existed before this test made it", install_lock::NAME);
    // SAFETY: a valid handle `CreateMutexW` just returned and nothing else owns.
    unsafe { OwnedHandle::from_raw_handle(raw) }
}

/// The error an install ends with when the lock this user made with `dacl` is there.
fn error_of_refused_lock(dacl: &str) -> Error {
    let _foreign = lock_made_by_this_user(dacl);

    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let mgr = embedded_manager(Some(folder), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);

    mgr.install(&spec, false)
        .expect_err("the lock someone else made is refused")
}

/// A mutex of the lock's name that an account other than SYSTEM, Administrators and TrustedInstaller
/// owns (here, the user the test runs as) is refused before any wait, naming that account.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_lock_someone_else_created_first_is_refused(#[fixture(scm_group)] _group: &Group) {
    match error_of_refused_lock("(A;;GA;;;WD)") {
        Error::ShimLockForeign { account } => assert!(!account.is_empty(), "the refusal names the owner"),
        other => panic!("expected the foreign lock to be refused: {other:?}"),
    }
}

/// A lock whose DACL admits SYSTEM alone denies an elevated caller the open: the refusal says access
/// was denied to a token with Administrators enabled, not that the owner is untrusted, and the owner
/// is read through `READ_CONTROL`, which an owner always has.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_lock_that_denies_administrators_is_refused_as_inaccessible(#[fixture(scm_group)] _group: &Group) {
    match error_of_refused_lock("(A;;GA;;;SY)") {
        Error::ShimLockDenied { owner } => assert!(
            owner.as_deref().is_some_and(|owner| !owner.is_empty()),
            "the refusal names the owner: {owner:?}"
        ),
        other => panic!("expected the lock that denies Administrators to be refused: {other:?}"),
    }
}

// The sweep at install ================================================================================================

/// What a shim file of another build is named: a valid name nothing is registered under.
fn stray_shim_in(folder: &Path) -> PathBuf {
    let stray = folder.join(format!("goetia-shim-{}.exe", "ab".repeat(32)));
    std::fs::create_dir_all(folder).expect("create the folder");
    std::fs::write(&stray, b"left behind").expect("write the stray file");
    stray
}

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn install_sweeps_what_nothing_references(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let stray = stray_shim_in(&folder);
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);

    mgr.install(&spec, false).expect("install");

    assert!(!stray.exists(), "a shim file nothing references is swept");
    assert!(shim_in(&folder).is_file());
}

/// Service B runs a file other than the one the next install provides, as one installed by another
/// goetia version does: the install keeps it, and the two services run side by side.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn other_versions_shim_is_kept(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let (b_id, a_id) = (support::random_test_id(), support::random_test_id());
    let (_b_guard, _a_guard) = (ShimGuard::new(&b_id), ShimGuard::new(&a_id));
    let (b_started, a_started) = (ConnectBack::listen(), ConnectBack::listen());
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let b_spec = simple_spec(
        &b_id,
        fixture_command("report", &[&b_started.port().to_string()]),
        &logs,
    );
    mgr.install(&b_spec, false).expect("install B");
    // B's file is another valid name for the same host: what another version's build is.
    let theirs = folder.join(format!("goetia-shim-{}.exe", "cd".repeat(32)));
    std::fs::copy(shim_in(&folder), &theirs).expect("copy the shim to a second name");
    support::cmd::run(
        "sc.exe",
        &["config", &b_id, "binPath=", &format!("\"{}\"", theirs.display())],
    )
    .expect_ok();

    let a_spec = simple_spec(
        &a_id,
        fixture_command("report", &[&a_started.port().to_string()]),
        &logs,
    );
    mgr.install(&a_spec, false).expect("install A");

    assert!(theirs.is_file(), "the file a registered service runs is not swept");
    mgr.start(&b_spec.common().id, Budget::DEFAULT).expect("start B");
    mgr.start(&a_spec.common().id, Budget::DEFAULT).expect("start A");
    b_started.accept("B to report in from the other file");
    a_started.accept("A to report in from the file the install provided");
    // B's host is not the one this goetia provides, so installing it again changes it back.
    let again = mgr.install(&b_spec, false).expect("install B again");
    assert!(matches!(again, Outcome::Update { .. }), "{again:?}");
}

// Uninstall ===========================================================================================================

#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_leaves_nothing(#[fixture(scm_group)] _group: &Group) {
    let (folder, _folder_guard) = default_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let started = ConnectBack::listen();
    let mgr = embedded_manager(None, CheckPermissions::Enable);
    let spec = simple_spec(&id, fixture_command("report", &[&started.port().to_string()]), &logs);
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the daemon to report in under the shim in Program Files");

    // The shim is running its own file, which cannot be deleted while it does.
    mgr.uninstall(&spec.common().id, RunInFlight::Stop).expect("uninstall");

    assert!(
        !folder.exists(),
        "no shim file and no default folder is left: {:?}",
        std::fs::read_dir(&folder).map(|d| d.flatten().map(|e| e.path()).collect::<Vec<_>>())
    );
    support::scm_wait::wait_for_record_gone(&id);
    assert!(matches!(mgr.status(&spec.common().id), Err(Error::NotInstalled { .. })));
}

/// The shim file of a service that `--no-stop` left running stays while the run uses it. The `uninstall` that ends the
/// run waits for its process and removes the file.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_of_a_service_left_running_takes_its_shim_file(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let started = ConnectBack::listen();
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &[&started.port().to_string()]), &logs);
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the service to report in");
    let running = ShimProcess::attach(&id);
    let file = shim_in(&folder);
    mgr.uninstall(&spec.common().id, RunInFlight::Leave)
        .expect("uninstall --no-stop");
    assert!(!running.has_exited(), "the run is left");
    assert!(file.is_file(), "with the file it runs");

    mgr.uninstall(&spec.common().id, RunInFlight::Stop).expect("uninstall");

    assert!(!file.exists(), "the uninstall that ended the run removes its file");
    assert!(running.has_exited(), "once the shim's process is gone");
    support::scm_wait::wait_for_record_gone(&id);
}

/// A stopped service has no run to leave: `--no-stop` removes its shim file too.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_no_stop_uninstall_of_a_stopped_service_takes_its_shim_file(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    mgr.install(&spec, false).expect("install");
    let file = shim_in(&folder);
    assert!(file.is_file(), "the install placed the file");

    mgr.uninstall(&spec.common().id, RunInFlight::Leave)
        .expect("uninstall --no-stop");

    assert!(!file.exists(), "nothing runs the file, so the uninstall removes it");
    support::scm_wait::wait_for_record_gone(&id);
}

/// A program that answers its stop with `uninstall --no-stop` of its own service is not held up by the `uninstall` that
/// stops it: that one holds the install lock and waits for the program. Both end, and the service is gone.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_service_can_uninstall_itself_with_no_stop_while_an_uninstall_stops_it(#[fixture(scm_group)] _group: &Group) {
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let (started, reported) = (ConnectBack::listen(), ConnectBack::listen());
    let mgr = manager();
    let command = fixture_command(
        "uninstall-on-stop",
        &[
            &started.port().to_string(),
            &reported.port().to_string(),
            env!("CARGO_BIN_EXE_goetia"),
            &id,
        ],
    );
    let spec = support::stopping_by(
        simple_spec(&id, command.clone(), &logs),
        command,
        stopping(StopSignal::CtrlC, None),
    );
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the program to install its handler and report in");

    let (code, said) = ReadGoetia::spawn(&["daemon", "uninstall", &id]).end();

    assert_eq!(code, Some(0), "the uninstall that stopped the service said: {said:?}");
    // The service has stopped, so its program has reported.
    assert_eq!(
        reported.accept_value("what the program's own uninstall did"),
        "exited: 0",
        "the program's `uninstall --no-stop` ends by itself and has nothing to say"
    );
    support::scm_wait::wait_for_record_gone(&id);
}

/// A re-provided service still runs the file it started from. Another service's uninstall leaves
/// that file alone, and its own waits for its process and then takes both files. Both files are kept as well once
/// `--no-stop` has left the service running: SCM has it, with the second file, until it stops.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_keeps_a_running_old_shim(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let (a_id, b_id) = (support::random_test_id(), support::random_test_id());
    let (_a_guard, _b_guard) = (ShimGuard::new(&a_id), ShimGuard::new(&b_id));
    let started = ConnectBack::listen();
    let first = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let second = Scm::with_shim(
        EmbeddedStockShim::new(Some(other_shim_bytes()), Some(folder.clone())),
        CheckPermissions::Disable,
    );
    let a_spec = simple_spec(&a_id, fixture_command("report", &[&started.port().to_string()]), &logs);
    first.install(&a_spec, false).expect("install A on the first file");
    let old = shim_in(&folder);
    first.start(&a_spec.common().id, Budget::DEFAULT).expect("start A");
    started.accept("A to report in");
    let running = ShimProcess::attach(&a_id);

    // A moves to the second file and keeps running the first.
    let moved = second.install(&a_spec, false).expect("install A on the second file");
    assert!(matches!(moved, Outcome::Update { .. }), "{moved:?}");
    let new = EmbeddedStockShim::new(Some(other_shim_bytes()), Some(folder.clone()))
        .preview()
        .expect("preview")
        .exe;
    assert!(old.is_file() && new.is_file(), "both files exist: {old:?} {new:?}");
    let b_spec = simple_spec(&b_id, fixture_command("report", &["1"]), &logs);
    for left in [false, true] {
        if left {
            second
                .uninstall(&a_spec.common().id, RunInFlight::Leave)
                .expect("uninstall --no-stop A");
        }
        second.install(&b_spec, false).expect("install B on the second file");

        second
            .uninstall(&b_spec.common().id, RunInFlight::Stop)
            .expect("uninstall B");

        assert!(old.is_file(), "the file A's process runs is kept, A left {left}");
        assert!(new.is_file(), "the file A is registered with is kept, A left {left}");
    }
    second
        .uninstall(&a_spec.common().id, RunInFlight::Stop)
        .expect("uninstall A");
    assert!(running.has_exited(), "uninstall returns once A's process is gone");
    assert!(!old.exists() && !new.exists(), "nothing references either file now");
}

/// Two services on one file: uninstalling one returns without waiting for the other, whose process
/// runs the file, and leaves the file and the process alone.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_of_one_of_two_on_a_file_returns(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let (a_id, b_id) = (support::random_test_id(), support::random_test_id());
    let (_a_guard, _b_guard) = (ShimGuard::new(&a_id), ShimGuard::new(&b_id));
    let started = ConnectBack::listen();
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let a_spec = simple_spec(&a_id, fixture_command("report", &["1"]), &logs);
    let b_spec = simple_spec(&b_id, fixture_command("report", &[&started.port().to_string()]), &logs);
    mgr.install(&a_spec, false).expect("install A");
    mgr.install(&b_spec, false).expect("install B");
    mgr.start(&b_spec.common().id, Budget::DEFAULT).expect("start B");
    started.accept("B to report in");
    let running = ShimProcess::attach(&b_id);

    mgr.uninstall(&a_spec.common().id, RunInFlight::Stop)
        .expect("uninstall A, which does not wait for B");

    assert!(shim_in(&folder).is_file(), "B still runs the file");
    assert!(!running.has_exited(), "B keeps running");
    assert_eq!(
        mgr.status(&b_spec.common().id).expect("status").common().state,
        State::Running
    );
}

/// `stop` returns once the service's process has exited, not when SCM first reports `STOPPED`, which
/// the shim does before it exits.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn stop_returns_after_the_services_process_has_exited(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let started = ConnectBack::listen();
    let mgr = embedded_manager(Some(folder), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &[&started.port().to_string()]), &logs);
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the service to report in");
    let running = ShimProcess::attach(&id);

    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");

    assert!(
        running.has_exited(),
        "`stop` returned while the shim's process was still running"
    );
}

/// `stop` and then `uninstall`: the process is already gone, so the uninstall finds the file free and
/// removes it.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_right_after_stop_leaves_no_file(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let started = ConnectBack::listen();
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &[&started.port().to_string()]), &logs);
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the service to report in");
    let file = shim_in(&folder);
    mgr.stop(&spec.common().id, Some(Budget::DEFAULT)).expect("stop");

    mgr.uninstall(&spec.common().id, RunInFlight::Stop).expect("uninstall");

    assert!(
        !file.exists(),
        "nothing runs the file, so the uninstall's sweep removes it"
    );
}

/// `stop` that does not wait, then `uninstall` at once: the service may report `STOPPED` with no pid
/// while its process is still exiting, and then the uninstall holds no process and does not wait for
/// it. It succeeds whether or not the file is still in use; a file the process still ran is the next
/// sweep's, once the process has exited.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_right_after_an_unwaited_stop_succeeds_and_the_next_sweep_takes_the_file(
    #[fixture(scm_group)] _group: &Group,
) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let started = ConnectBack::listen();
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &[&started.port().to_string()]), &logs);
    mgr.install(&spec, false).expect("install");
    mgr.start(&spec.common().id, Budget::DEFAULT).expect("start");
    started.accept("the service to report in");
    let running = ShimProcess::attach(&id);
    let file = shim_in(&folder);
    mgr.stop(&spec.common().id, Some(Budget::Immediate))
        .expect("request the stop");

    mgr.uninstall(&spec.common().id, RunInFlight::Stop).expect("uninstall");

    running.wait_for_exit();
    support::scm_wait::wait_for_record_gone(&id);
    let retry = mgr.uninstall(&spec.common().id, RunInFlight::Stop);
    assert!(matches!(retry, Err(Error::NotInstalled { .. })), "{retry:?}");
    assert!(!file.exists(), "the sweep after the process exited removes it");
}

/// A service B that was updated to another file and not restarted still runs the first. Uninstalling
/// A, the last service registered with the first file, does not wait for B's process and leaves it
/// alone; the file is skipped without an error, as B's image references it.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_does_not_wait_for_an_updated_service_still_on_the_old_file(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let (a_id, b_id) = (support::random_test_id(), support::random_test_id());
    let (_a_guard, _b_guard) = (ShimGuard::new(&a_id), ShimGuard::new(&b_id));
    let started = ConnectBack::listen();
    let first = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let second = Scm::with_shim(
        EmbeddedStockShim::new(Some(other_shim_bytes()), Some(folder.clone())),
        CheckPermissions::Disable,
    );
    let a_spec = simple_spec(&a_id, fixture_command("report", &["1"]), &logs);
    let b_spec = simple_spec(&b_id, fixture_command("report", &[&started.port().to_string()]), &logs);
    first.install(&a_spec, false).expect("install A on the first file");
    first.install(&b_spec, false).expect("install B on the first file");
    let old = shim_in(&folder);
    first.start(&b_spec.common().id, Budget::DEFAULT).expect("start B");
    started.accept("B to report in");
    let running = ShimProcess::attach(&b_id);
    let moved = second.install(&b_spec, false).expect("install B on the second file");
    assert!(matches!(moved, Outcome::Update { .. }), "{moved:?}");

    second
        .uninstall(&a_spec.common().id, RunInFlight::Stop)
        .expect("uninstall A, which does not wait for B");

    assert!(old.is_file(), "B's process still runs the first file");
    assert!(!running.has_exited(), "B keeps running");
}

/// A service registered in the default folder, by a manager whose provider uses another: its uninstall
/// sweeps the default folder too.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_sweeps_the_default_folder_when_it_is_not_the_providers(#[fixture(scm_group)] _group: &Group) {
    let (default, _default_guard) = default_folder();
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let theirs = embedded_manager(None, CheckPermissions::Enable);
    let ours = embedded_manager(Some(folder), CheckPermissions::Disable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    theirs.install(&spec, false).expect("install in the default folder");
    assert!(default.is_dir());

    ours.uninstall(&spec.common().id, RunInFlight::Stop).expect("uninstall");

    assert!(!default.exists(), "the default folder is swept, and removed once empty");
}

/// A service registered in a folder that is neither the default nor the provider's, such as a
/// consumer installer's own: its uninstall leaves the folder alone.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_leaves_a_folder_that_is_neither_the_default_nor_the_providers(#[fixture(scm_group)] _group: &Group) {
    let (_default, _default_guard) = default_folder();
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let id = support::random_test_id();
    let _guard = ShimGuard::new(&id);
    let theirs = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    let ours = embedded_manager(None, CheckPermissions::Enable);
    let spec = simple_spec(&id, fixture_command("report", &["1"]), &logs);
    theirs.install(&spec, false).expect("install under the other folder");

    ours.uninstall(&spec.common().id, RunInFlight::Stop).expect("uninstall");

    assert!(
        shim_in(&folder).is_file(),
        "a file in a folder goetia does not own is not swept"
    );
}

/// `uninstall` of an id that is not installed is the retry of a sweep that failed.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_retry_sweeps(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let stray = stray_shim_in(&folder);
    let mgr = embedded_manager(Some(folder), CheckPermissions::Disable);
    let id = goetia::spec::Id::try_from(support::random_test_id().as_str()).expect("a test id is an Id");

    let result = mgr.uninstall(&id, RunInFlight::Stop);

    assert!(matches!(result, Err(Error::NotInstalled { .. })), "{result:?}");
    assert!(!stray.exists(), "the retry sweeps");
}

/// The retry checks the folder as the manager is built to: the provider's sweep takes no setting of
/// its own. A folder in the temp directory gives its owner's account rights over it, so a manager
/// that checks refuses it and sweeps nothing.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn uninstall_retry_checks_the_folder_as_the_manager_does(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let stray = stray_shim_in(&folder);
    let mgr = embedded_manager(Some(folder), CheckPermissions::Enable);
    let id = goetia::spec::Id::try_from(support::random_test_id().as_str()).expect("a test id is an Id");

    let result = mgr.uninstall(&id, RunInFlight::Stop);

    assert!(matches!(result, Err(Error::FolderUnsafe { .. })), "{result:?}");
    assert!(stray.exists(), "a refused folder is not swept");
}

/// A dead service's own sweep that fails does not keep what a task left at the id: the run records and the removal's
/// marker go all the same, and the sweep is not made, and does not fail, a second time.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_failed_sweep_of_a_dead_service_leaves_no_records_of_a_task(#[fixture(scm_group)] _group: &Group) {
    let (_root, folder) = temp_shim_folder();
    let logs = LogDir::new();
    let name = support::random_test_id();
    let _guard = ShimGuard::new(&name);
    let spec = simple_spec(&name, fixture_command("report", &["1"]), &logs);
    let id = &spec.common().id;
    let _marker = cleanup::FileGuard::new(marker_of(id));
    let mgr = embedded_manager(Some(folder.clone()), CheckPermissions::Disable);
    mgr.install(&spec, false).expect("install the service");
    let kept = support::opened_elsewhere(id.as_str());
    let task = task_spec(id, fixture_command("report", &["1"]), None, User::Root, None);
    mgr.install(&task, false).expect("change it to a task");
    drop(uninstall_leaving_records(&mgr, id));
    // The folder is there to be refused: the uninstall of the task may have removed it once it was empty.
    let stray = stray_shim_in(&folder);
    let checking = embedded_manager(Some(folder), CheckPermissions::Enable);

    let result = checking.uninstall(id, RunInFlight::Stop);

    kept.query_status().expect("the handle keeps the service's record");
    assert!(stray.exists(), "precondition: a refused folder is not swept");
    assert!(
        !support::task_records(id.as_str()).exists(),
        "the task's records are left: {result:?}"
    );
    assert!(!marker_of(id).exists(), "the removal's marker is left: {result:?}");
    let failed = result.expect_err("the sweep was refused");
    // Two failures would be an `Error::Both`, which is its own cause.
    assert!(matches!(failed.cause(), Error::FolderUnsafe { .. }), "{failed:?}");
}

/// A dead service's own failure is told at once, whatever holds a task's run records at the id: those are left, with a
/// notice, and the next `uninstall` removes them.
///
/// It is a child process, so that one that waited instead is caught by its first line and does not hang the test. The
/// `goetia` program sweeps the default folder and checks it, so a grant on that folder is what its sweep refuses.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE], serial = UNIT_DIR_EXCLUSIVE)]
fn a_failed_sweep_of_a_dead_service_is_told_without_a_wait_for_held_records(#[fixture(scm_group)] _group: &Group) {
    let (folder, _folder_guard) = default_folder();
    let logs = LogDir::new();
    let name = support::random_test_id();
    let _guard = ShimGuard::new(&name);
    let spec = simple_spec(&name, fixture_command("report", &["1"]), &logs);
    let id = &spec.common().id;
    let _marker = cleanup::FileGuard::new(marker_of(id));
    let mgr = embedded_manager(None, CheckPermissions::Disable);
    mgr.install(&spec, false).expect("install the service");
    let kept = support::opened_elsewhere(id.as_str());
    let task = task_spec(id, fixture_command("report", &["1"]), None, User::Root, None);
    mgr.install(&task, false).expect("change it to a task");
    let held = uninstall_leaving_records(&mgr, id);
    // The folder is there to be refused: the uninstall of the task may have removed it once it was empty.
    let stray = stray_shim_in(&folder);
    let _grant = Doctored::new(&folder);

    let mut child = ReadGoetia::spawn(&["daemon", "uninstall", id.as_str()]);
    let said = child.next_line();
    drop(held);
    let (code, after) = child.end();

    kept.query_status().expect("the handle keeps the service's record");
    assert!(stray.exists(), "precondition: a refused folder is not swept");
    assert!(
        said.contains("run records of") && said.contains("were left"),
        "`uninstall` did not leave the held records; it said: {said:?}, then {after:?}"
    );
    assert!(
        support::task_records(id.as_str()).is_dir() && marker_of(id).exists(),
        "the records it said it left are gone"
    );
    assert_eq!(code, Some(1), "it said: {said:?}, then {after:?}");
    let folder = folder.display().to_string();
    assert!(
        after.iter().any(|line| line.contains(&folder)),
        "the sweep's failure is not told; it said: {said:?}, then {after:?}"
    );

    mgr.uninstall(id, RunInFlight::Stop)
        .unwrap_or_else(|e| panic!("uninstall: {}", e.report()));

    assert!(
        !support::task_records(id.as_str()).exists() && !marker_of(id).exists(),
        "`uninstall` succeeded and left the task's records"
    );
}
