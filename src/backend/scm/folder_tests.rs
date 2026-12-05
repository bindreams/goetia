use std::cell::{Cell, RefCell};
use std::fs;
use std::path::Path;

use super::*;
use crate::backend::scm::shim::acl::{CheckPermissions, FolderCheck, is_as_wanted, read_path};
use crate::backend::scm::sid::administrators;
use crate::testing::cleanup;
use crate::testing::groups::{Group, scm_group};

fn enabled() -> FolderCheck {
    FolderCheck::new(CheckPermissions::Enable)
}

/// A `Goetia` folder that is there before goetia makes one is refused when its owner is not trusted (the
/// folder here is the test account's own), and nothing is made in it: a standard user can create it in
/// `%ProgramData%`, and put a link in it.
#[skuld::test]
fn a_goetia_folder_that_is_there_and_is_not_safe_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let goetia = goetia_folder(dir.path());
    fs::create_dir(&goetia).unwrap();

    let refused = make_goetia_folders(dir.path(), |path| enabled().check(path)).unwrap_err();

    let Error::FolderUnsafe { path, .. } = &refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert_eq!(path, &goetia);
    assert_eq!(fs::read_dir(&goetia).unwrap().count(), 0, "nothing was made in it");
}

/// A `Goetia` that is there and is not as goetia makes it (here inheriting, as goetia made it before it was protected,
/// and owned by this account) is refused, naming it, and nothing is made in it, though it passes the judgement.
#[skuld::test]
fn a_goetia_folder_that_is_there_and_is_not_as_made_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let goetia = goetia_folder(dir.path());
    fs::create_dir(&goetia).unwrap();

    let refused = make_goetia_folders(dir.path(), |_| Ok(())).unwrap_err();

    let Error::FolderNotAsMade { path } = &refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert_eq!(path, &goetia);
    assert_eq!(fs::read_dir(&goetia).unwrap().count(), 0, "nothing was made in it");
}

/// A `Goetia` made as goetia made it before it was protected (owned by Administrators, inheriting what `%ProgramData%`
/// gives) is refused as not as made, for the read-only judgement too. Naming Administrators as an owner needs an
/// elevated token.
#[skuld::test]
fn a_goetia_folder_made_the_old_inheriting_way_is_refused_as_not_as_made(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let goetia = goetia_folder(dir.path());
    Descriptor::from_sddl("O:BA")
        .unwrap()
        .create_each(std::slice::from_ref(&goetia))
        .unwrap();

    for making in [Making::Make, Making::Nothing] {
        let refused = goetia_folders(dir.path(), |_| Ok(()), making).unwrap_err();
        assert!(
            matches!(&refused, Error::FolderNotAsMade { path } if path == &goetia),
            "{making:?}: {refused:?}"
        );
    }
    assert_eq!(fs::read_dir(&goetia).unwrap().count(), 0, "nothing was made in it");
}

/// Makes `Goetia` under `program_data` as an install does. Naming Administrators as its owner needs an elevated token.
fn make_goetia_as_an_install_does(program_data: &Path) {
    Descriptor::for_folder()
        .unwrap()
        .create_each(&[goetia_folder(program_data)])
        .unwrap();
}

/// The logs folder is judged as `Goetia` is: one that is there and is not safe is refused, and the
/// refusal names it.
#[skuld::test]
fn a_logs_folder_that_is_there_and_is_not_safe_is_refused(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let logs = logs_folder(dir.path());
    make_goetia_as_an_install_does(dir.path());
    fs::create_dir(&logs).unwrap();

    // `Goetia` passes, as an elevated install's folder does; only the logs folder is judged by the check.
    let refused = make_goetia_folders(
        dir.path(),
        |path| {
            if path == logs { enabled().check(path) } else { Ok(()) }
        },
    )
    .unwrap_err();

    let Error::FolderUnsafe { path, .. } = &refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert_eq!(path, &logs);
}

/// A `Goetia` folder that a standard user makes after the first judgement, which saw it missing, and before
/// goetia looks for what is missing, is refused, not adopted, as `logs` is.
#[skuld::test]
fn a_goetia_folder_that_appears_after_the_first_judgement_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let goetia = goetia_folder(dir.path());
    let judged_goetia = Cell::new(false);

    let refused = make_goetia_folders(dir.path(), |path| {
        if path == goetia && !judged_goetia.replace(true) {
            fs::create_dir(&goetia).unwrap();
        }
        Ok(())
    })
    .unwrap_err();

    let Error::FolderNotAsMade { path } = &refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert_eq!(path, &goetia);
}

/// The logs folder is goetia's alone to make: one that is there and is not as goetia makes it (a standard
/// user can make it first, and the folder of an earlier goetia inherits what `%ProgramData%` gives) is
/// refused, naming it, and left as it is. `Goetia` is as an install makes it.
#[skuld::test]
fn a_logs_folder_that_is_there_and_is_not_as_made_is_refused_and_left_alone(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let logs = logs_folder(dir.path());
    make_goetia_as_an_install_does(dir.path());
    fs::create_dir(&logs).unwrap();

    let refused = make_goetia_folders(dir.path(), |_| Ok(())).unwrap_err();

    let Error::FolderNotAsMade { path } = &refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert_eq!(path, &logs);
    assert_eq!(fs::read_dir(&logs).unwrap().count(), 0, "nothing was made in it");
}

/// A logs folder that a standard user makes after goetia found it missing is refused, not adopted.
#[skuld::test]
fn a_logs_folder_that_appears_after_the_first_judgement_is_refused(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let logs = logs_folder(dir.path());
    make_goetia_as_an_install_does(dir.path());
    let judged_logs = Cell::new(false);

    let refused = make_goetia_folders(dir.path(), |path| {
        if path == logs && !judged_logs.replace(true) {
            fs::create_dir(&logs).unwrap();
        }
        Ok(())
    })
    .unwrap_err();

    let Error::FolderNotAsMade { path } = &refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert_eq!(path, &logs);
}

fn owner_and_protection_of(folder: &Path) -> (Vec<u8>, bool) {
    let security = read_path(folder).unwrap();
    (security.owner, security.protected)
}

/// Making the folders names Administrators as their owner, which only an elevated token may.
#[skuld::test]
fn the_folders_are_made_owned_by_administrators_and_protected_and_each_is_judged_before_and_after(
    #[fixture(scm_group)] _group: &Group,
) {
    let dir = tempfile::tempdir().unwrap();
    let (goetia, logs) = (goetia_folder(dir.path()), logs_folder(dir.path()));
    let judged = RefCell::new(Vec::new());
    let judge = |path: &Path| {
        judged.borrow_mut().push(path.to_path_buf());
        Ok(())
    };

    make_goetia_folders(dir.path(), judge).unwrap();

    assert_eq!(
        *judged.borrow(),
        [goetia.clone(), goetia.clone(), logs.clone(), logs.clone()]
    );
    for folder in [&goetia, &logs] {
        let (owner, _) = owner_and_protection_of(folder);
        assert_eq!(
            owner,
            administrators(),
            "{}: named, whatever the creator's own default",
            folder.display()
        );
    }
    let wanted = Descriptor::for_folder().unwrap().wanted().unwrap();
    assert!(
        is_as_wanted(&read_path(&goetia).unwrap(), &wanted),
        "Goetia is protected: nobody else may add to it or change its attributes"
    );
    let wanted = Descriptor::for_logs().unwrap().wanted().unwrap();
    assert!(
        is_as_wanted(&read_path(&logs).unwrap(), &wanted),
        "logs is protected, and SYSTEM and Administrators alone have entries"
    );
    judged.borrow_mut().clear();
    make_goetia_folders(dir.path(), judge).unwrap();
    assert_eq!(
        judged.borrow().len(),
        4,
        "a second call adopts what it made, judging it"
    );
}

/// A folder with a DACL that lets nobody but SYSTEM read its owner, even its own owner (an `OWNER RIGHTS` entry
/// replaces what an owner may do), until it is dropped. The handle that sets it is opened before, and restores a DACL
/// that gives the owner full control, so the test's directory can be removed.
struct OwnerUnreadable(fs::File);

impl OwnerUnreadable {
    fn new(folder: &Path) -> Self {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, READ_CONTROL, WRITE_DAC};

        let handle = fs::OpenOptions::new()
            .access_mode(WRITE_DAC | READ_CONTROL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(folder)
            .unwrap();
        let guard = OwnerUnreadable(handle);
        Descriptor::from_sddl("D:P(A;;FA;;;SY)(A;;WD;;;OW)")
            .unwrap()
            .set_dacl_of(&guard.0)
            .unwrap();
        guard
    }
}

impl Drop for OwnerUnreadable {
    fn drop(&mut self) {
        cleanup::warn_left_behind(cleanup::retrying(|| {
            match Descriptor::from_sddl("D:P(A;OICI;FA;;;OW)").map(|full| full.set_dacl_of(&self.0)) {
                Ok(Ok(())) => None,
                failed => Some(format!("restore the permissions of a test folder: {failed:?}")),
            }
        }));
    }
}

/// Whose a folder is, read from the folder itself: nothing there is missing; a link (to nowhere too), a file, a
/// directory the test's own (untrusted) account owns, and one that may not be opened (access denied) are not goetia's.
#[skuld::test]
fn the_ownership_of_a_folder_is_read_from_the_folder_itself() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Goetia");
    assert_eq!(ownership(&folder).unwrap(), FolderOwnership::Missing);

    let target = tempfile::tempdir().unwrap();
    crate::backend::scm::shim::acl::acl_tests::windows::junction(&folder, target.path());
    assert_eq!(ownership(&folder).unwrap(), FolderOwnership::Foreign, "a link");
    drop(target);
    assert_eq!(
        ownership(&folder).unwrap(),
        FolderOwnership::Foreign,
        "a link to nowhere"
    );
    fs::remove_dir(&folder).unwrap();

    fs::write(&folder, "").unwrap();
    assert_eq!(ownership(&folder).unwrap(), FolderOwnership::Foreign, "a file");
    fs::remove_file(&folder).unwrap();

    fs::create_dir(&folder).unwrap();
    assert_eq!(
        ownership(&folder).unwrap(),
        FolderOwnership::Foreign,
        "the test's own account owns it"
    );

    let unreadable = OwnerUnreadable::new(&folder);
    assert_eq!(
        ownership(&folder).unwrap(),
        FolderOwnership::Foreign,
        "it may not be opened"
    );
    drop(unreadable);
}

/// A folder made as an install makes `Goetia`, owned by Administrators, is goetia's; made a link in place, keeping
/// that owner, it is not. Naming Administrators as an owner needs an elevated token.
#[skuld::test]
fn a_folder_administrators_own_is_goetias_unless_it_is_a_link(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let goetia = goetia_folder(dir.path());
    Descriptor::for_folder()
        .unwrap()
        .create_each(std::slice::from_ref(&goetia))
        .unwrap();

    assert_eq!(ownership(&goetia).unwrap(), FolderOwnership::Goetias);

    let target = tempfile::tempdir().unwrap();
    crate::backend::scm::test_support::make_mount_point(&goetia, target.path());
    assert_eq!(ownership(&goetia).unwrap(), FolderOwnership::Foreign);
}

#[skuld::test]
fn locate_error_names_the_folder() {
    // The facility of a Win32 error, and `E_FAIL`.
    for hresult in [0x8007_0057_u32 as i32, 0x8000_4005_u32 as i32] {
        match locate_error("%ProgramFiles%", hresult) {
            Error::Os { what, path, source } => {
                assert_eq!(what, "locate %ProgramFiles%");
                assert_eq!(path, None);
                assert!(!source.to_string().is_empty());
            }
            other => panic!("expected an OS error, got {other:?}"),
        }
    }
}
