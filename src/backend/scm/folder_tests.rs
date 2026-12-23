use std::cell::{Cell, RefCell};
use std::fs;
use std::path::Path;

use super::*;
use crate::backend::scm::default_log::{self, Naming};
use crate::backend::scm::runs::Runs;
use crate::backend::scm::shim::acl::{
    CheckPermissions, DEFAULT_LOG_ACCESS, FolderCheck, Judged, account_name, is_as_wanted, read_path,
};
use crate::backend::scm::sid::{administrators, sid_from_parts};
use crate::backend::scm::test_support::{NarrowedDacl, effective_rights, set_dacl, set_owner};
use crate::spec::Id;
use crate::testing::groups::{Group, scm_group};
use crate::testing::{printed_statements, run_printed_commands};

fn enabled() -> FolderCheck {
    FolderCheck::new(CheckPermissions::Enable)
}

/// A `Goetia` that is there and is not as goetia makes it (here inheriting, as goetia made it before it was protected,
/// and owned by this account, as a standard user can make it in `%ProgramData%`) is refused as not as made, naming
/// it, under the real judgement: the rights it holds for being made otherwise are not
/// what is reported. Nothing is made in it.
#[skuld::test]
fn a_goetia_folder_that_is_there_and_is_not_as_made_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let goetia = goetia_folder(dir.path());
    fs::create_dir(&goetia).unwrap();

    let refused = make_goetia_folders(dir.path(), |path| enabled().judge(path)).unwrap_err();

    let Error::FolderNotAsMade { path, .. } = &refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert_eq!(path, &goetia);
    assert_eq!(fs::read_dir(&goetia).unwrap().count(), 0, "nothing was made in it");
}

/// A `Goetia` made as goetia made it before it was protected (owned by Administrators, inheriting what `%ProgramData%`
/// gives) is refused as not as made under the real judgement, for the read-only judgement too. Naming Administrators
/// as an owner needs an elevated token.
#[skuld::test]
fn a_goetia_folder_made_the_old_inheriting_way_is_refused_as_not_as_made(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let goetia = goetia_folder(dir.path());
    Descriptor::from_sddl("O:BA")
        .unwrap()
        .create_each(std::slice::from_ref(&goetia), &Judged::Unjudged)
        .unwrap();

    for making in [Making::Make, Making::Nothing] {
        let refused = goetia_folders(dir.path(), |path| enabled().judge(path), making).unwrap_err();
        assert!(
            matches!(&refused, Error::FolderNotAsMade { path, .. } if path == &goetia),
            "{making:?}: {refused:?}"
        );
    }
    assert_eq!(fs::read_dir(&goetia).unwrap().count(), 0, "nothing was made in it");
}

/// Makes `Goetia` under `program_data` as an install does. Naming Administrators as its owner needs an elevated token.
fn make_goetia_as_an_install_does(program_data: &Path) {
    Descriptor::for_folder()
        .unwrap()
        .create_each(&[goetia_folder(program_data)], &Judged::Unjudged)
        .unwrap();
}

/// A `Goetia` that is as goetia makes it, in a folder an untrusted account owns (the temporary folder, the test
/// account's own), is refused for that folder: what is judged of a folder that is there is judged after it is held to
/// how it is made. Naming Administrators as an owner needs an elevated token.
#[skuld::test]
fn a_goetia_folder_as_made_in_an_unsafe_folder_is_refused_naming_that_folder(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    make_goetia_as_an_install_does(dir.path());

    let refused = make_goetia_folders(dir.path(), |path| enabled().judge(path)).unwrap_err();

    let Error::FolderUnsafe { path, .. } = &refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert_eq!(fs::canonicalize(path).unwrap(), fs::canonicalize(dir.path()).unwrap());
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
        Ok(Judged::Unjudged)
    })
    .unwrap_err();

    let Error::FolderNotAsMade { path, .. } = &refused else {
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

    let refused = make_goetia_folders(dir.path(), |_| Ok(Judged::Unjudged)).unwrap_err();

    let Error::FolderNotAsMade { path, .. } = &refused else {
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
        Ok(Judged::Unjudged)
    })
    .unwrap_err();

    let Error::FolderNotAsMade { path, .. } = &refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert_eq!(path, &logs);
}

/// A folder that is there, on a volume that keeps no ACLs (the named-pipe file system's root), is refused for the
/// volume, where deleting it would not help, before it is held to how goetia makes it.
#[skuld::test]
fn a_folder_that_is_there_on_a_volume_that_keeps_no_acls_is_refused_for_the_volume() {
    let refused = ensure_as_made(
        Path::new(r"\\.\pipe\"),
        &Descriptor::for_folder().unwrap(),
        Making::Make,
        &|_| Ok(Judged::Unjudged),
    )
    .unwrap_err();

    assert!(matches!(refused, Error::FolderUnsafe { .. }), "{refused:?}");
}

fn owner_and_protection_of(folder: &Path) -> (Vec<u8>, bool) {
    let security = read_path(folder).unwrap();
    (security.owner, security.protected)
}

/// A missing folder is judged before it is made and after; one that is there, as on a second call, is held as made
/// and then judged once. Making the folders names Administrators as their owner, which only an elevated token may.
#[skuld::test]
fn the_folders_are_made_owned_by_administrators_and_protected_and_each_is_judged_before_and_after(
    #[fixture(scm_group)] _group: &Group,
) {
    let dir = tempfile::tempdir().unwrap();
    let (goetia, logs) = (goetia_folder(dir.path()), logs_folder(dir.path()));
    let judged = RefCell::new(Vec::new());
    let judge = |path: &Path| {
        judged.borrow_mut().push(path.to_path_buf());
        Ok(Judged::Unjudged)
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
        *judged.borrow(),
        [goetia, logs],
        "a second call adopts what it made, judging each once it is held as made"
    );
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

    // Nobody but SYSTEM may read its owner, even its owner (an `OWNER RIGHTS` entry replaces what an owner may do).
    let unreadable = NarrowedDacl::new(&folder, "D:P(A;;FA;;;SY)(A;;WD;;;OW)");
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
        .create_each(std::slice::from_ref(&goetia), &Judged::Unjudged)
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

// the command a refusal prints ========================================================================================

const USERS: &str = "S-1-5-32-545";
const SYSTEM: &str = "S-1-5-18";

/// The parts of a refusal of goetia's own folder that are there whatever differs.
const TAMPERED: &str = "make sure the folder has not been tampered with";
const OLDER: &str = "An older goetia may have made the folder this way, or somebody changed it.";

/// What a refusal lists of a folder whose permissions the test's account may not read.
const MAY_NOT_BE_READ: &str = "  - its permissions do not let goetia read them or the owner, so goetia cannot say \
     what else differs. A folder goetia made lets every administrator read them: if you did not run goetia as an \
     administrator, do that first";

/// Permissions that let Administrators and the owner read the attributes, and not the owner or the permissions.
const NOT_READABLE: &str = "D:P(A;OICI;FA;;;SY)(A;;0x80;;;BA)(A;;0x80;;;OW)";

fn name(authority: u8, subauthorities: &[u32]) -> String {
    account_name(&sid_from_parts(authority, subauthorities))
}

fn users() -> String {
    name(5, &[32, 545])
}

fn runs_under(program_data: &Path) -> Runs {
    Runs::of(program_data, &Id::try_from("frpc").unwrap())
}

/// The refusal of a task's install, which sees to `Goetia`, `logs` and `runs`, as the CLI prints it.
fn refusal(program_data: &Path) -> String {
    let refused = runs_under(program_data)
        .ensure_roots(&FolderCheck::new(CheckPermissions::Disable))
        .unwrap_err();
    assert!(matches!(refused, Error::FolderNotAsMade { .. }), "{refused:?}");
    refused.report().to_string()
}

/// Runs the one command `text` prints in `cmd`, as a line typed at its prompt.
fn run_printed_command_in_cmd(text: &str) {
    use std::os::windows::process::CommandExt as _;

    let [command] = printed_statements(text)[..] else {
        panic!("one command is printed: {text}");
    };
    // With `/S`, `cmd` takes away the outer quotes and runs the rest as it is.
    let ran = std::process::Command::new("cmd")
        .raw_arg(format!("/D /S /C \"{command}\""))
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "`{command}`: {}\n{}{}",
        ran.status,
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
}

/// A shell a person may paste the command into, and how a test does.
type Shell = (&'static str, fn(&str));

const SHELLS: [Shell; 2] = [
    ("cmd", run_printed_command_in_cmd),
    ("PowerShell", run_printed_commands),
];

/// Runs the command `folder`'s refusal prints in `shell`, and asserts that it names `folder`, that the next install
/// then passes, and that the file [`write_kept`] put in the folder is as it was.
fn assert_the_printed_command_mends(program_data: &Path, folder: &Path, (shell, run): Shell, start: &str) {
    let case = format!("{start}, in {shell}");
    let said = refusal(program_data);
    assert!(
        said.contains(&format!("refusing {}:", folder.display())),
        "{case}: {said}"
    );

    run(&said);

    runs_under(program_data)
        .ensure_roots(&FolderCheck::new(CheckPermissions::Disable))
        .unwrap_or_else(|e| panic!("{case}: {}\nafter: {said}", e.report()));
    assert_eq!(
        fs::read_to_string(folder.join(KEPT)).unwrap_or_else(|e| panic!("{case}: {e}")),
        "a line",
        "{case}"
    );
}

const KEPT: &str = "kept.log";

fn write_kept(folder: &Path) {
    fs::write(folder.join(KEPT), "a line").unwrap();
}

/// Makes `folder` with Administrators as its owner and what its parent passes on, as goetia 0.4.0 made `Goetia`.
fn make_inheriting(folder: &Path) {
    Descriptor::from_sddl("O:BA")
        .unwrap()
        .create_each(&[folder.to_path_buf()], &Judged::Unjudged)
        .unwrap();
}

fn grant_users_modify(folder: &Path) {
    let ran = std::process::Command::new("icacls")
        .arg(folder)
        .args(["/grant", &format!("*{USERS}:(OI)(CI)M")])
        .output()
        .unwrap();
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stdout));
}

/// A way `Goetia` can differ from how goetia makes it.
struct Start {
    name: &'static str,
    /// Whether the folder is made as goetia 0.4.0 made it, or as an install makes it now.
    inheriting: bool,
    /// What is changed of the folder then. The guard gives the test its access back.
    change: fn(&Path) -> Option<NarrowedDacl>,
    /// What the refusal says of it, a line each.
    said: Vec<String>,
}

impl Start {
    /// Makes `Goetia` this way under `program_data`, with a file in it.
    fn make(&self, program_data: &Path) -> Option<NarrowedDacl> {
        let goetia = goetia_folder(program_data);
        if self.inheriting {
            make_inheriting(&goetia);
        } else {
            make_goetia_as_an_install_does(program_data);
        }
        write_kept(&goetia);
        (self.change)(&goetia)
    }
}

fn starts() -> Vec<Start> {
    let (users, administrators, everyone) = (users(), name(5, &[32, 544]), name(1, &[0]));
    let all = "(this folder and everything in it)";
    let inherits =
        "  - inheritance is on: the folder takes permissions from the folder it is in; goetia turns that off";
    let owned_by_users = format!("  - owner: {users}; goetia sets {administrators}");
    let only_reads =
        |name: &str| format!("  - should not be there: {name} allowed: read permissions (this folder only)");
    let (administrators_only_read, owner_only_reads) = (only_reads(&administrators), only_reads(&name(3, &[4])));
    let users_modify = format!("  - should not be there: {users} allowed: modify {all}");
    let no_everyone = format!("  - missing: {everyone} allowed: read and execute {all}");
    vec![
        Start {
            name: "made by goetia 0.4.0",
            inheriting: true,
            change: |_| None,
            said: vec![inherits.to_string(), no_everyone.clone()],
        },
        Start {
            name: "made by another account",
            inheriting: true,
            change: |goetia| {
                set_owner(goetia, USERS);
                None
            },
            said: vec![owned_by_users.clone(), inherits.to_string()],
        },
        Start {
            name: "another owner alone",
            inheriting: false,
            change: |goetia| {
                set_owner(goetia, USERS);
                None
            },
            said: vec![owned_by_users.clone()],
        },
        Start {
            name: "an entry too many",
            inheriting: false,
            change: |goetia| {
                grant_users_modify(goetia);
                None
            },
            said: vec![users_modify.clone()],
        },
        Start {
            name: "inherited entries and one of its own",
            inheriting: true,
            change: |goetia| {
                grant_users_modify(goetia);
                None
            },
            said: vec![inherits.to_string(), users_modify],
        },
        Start {
            name: "an entry missing",
            inheriting: false,
            change: |goetia| Some(NarrowedDacl::new(goetia, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")),
            said: vec![no_everyone],
        },
        Start {
            name: "a deny entry",
            inheriting: false,
            change: |goetia| {
                Some(NarrowedDacl::new(
                    goetia,
                    "D:P(D;;0x2;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;WD)",
                ))
            },
            said: vec![format!(
                "  - should not be there: {administrators} denied: create files (this folder only)"
            )],
        },
        Start {
            name: "an entry of an account that does not exist",
            inheriting: false,
            change: |goetia| {
                Some(NarrowedDacl::new(
                    goetia,
                    "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;WD)(A;OICI;FA;;;S-1-5-21-1-2-3-1001)",
                ))
            },
            said: vec![format!(
                "  - should not be there: S-1-5-21-1-2-3-1001 allowed: full control {all}"
            )],
        },
        Start {
            name: "no permissions at all",
            inheriting: false,
            change: |goetia| Some(NarrowedDacl::new(goetia, "D:NO_ACCESS_CONTROL")),
            said: vec!["  - the folder has no permission list, so every account has full control".to_string()],
        },
        Start {
            name: "administrators can only read the permissions",
            inheriting: false,
            change: |goetia| {
                set_owner(goetia, USERS);
                Some(NarrowedDacl::new(goetia, "D:P(A;OICI;FA;;;BU)(A;;RC;;;BA)"))
            },
            said: vec![owned_by_users.clone(), administrators_only_read.clone()],
        },
        Start {
            name: "administrators and the owner can only read the permissions",
            inheriting: false,
            change: |goetia| {
                set_owner(goetia, USERS);
                Some(NarrowedDacl::new(goetia, "D:P(A;OICI;FA;;;SY)(A;;RC;;;BA)(A;;RC;;;OW)"))
            },
            said: vec![owned_by_users.clone(), administrators_only_read, owner_only_reads],
        },
        Start {
            name: "SYSTEM's alone",
            inheriting: false,
            change: |goetia| {
                set_owner(goetia, SYSTEM);
                Some(NarrowedDacl::new(goetia, "D:P(A;OICI;FA;;;SY)"))
            },
            said: vec![MAY_NOT_BE_READ.to_string()],
        },
        Start {
            name: "administrators and the owner, another account, may not read the permissions",
            inheriting: false,
            change: |goetia| {
                set_owner(goetia, USERS);
                Some(NarrowedDacl::new(goetia, NOT_READABLE))
            },
            said: vec![MAY_NOT_BE_READ.to_string()],
        },
        Start {
            name: "administrators, who own it, may not read the permissions",
            inheriting: false,
            change: |goetia| Some(NarrowedDacl::new(goetia, NOT_READABLE)),
            said: vec![MAY_NOT_BE_READ.to_string()],
        },
        Start {
            name: "another owner and an entry of a kind goetia does not know",
            inheriting: false,
            change: |goetia| {
                set_owner(goetia, USERS);
                // An entry for one property of a directory service's object: type 5.
                Some(NarrowedDacl::new(
                    goetia,
                    "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;WD)\
                     (OA;;FR;bf967aba-0de6-11d0-a285-00aa003049e2;;BU)",
                ))
            },
            said: vec![
                owned_by_users,
                "  - should not be there: an entry of a kind goetia does not know (type 5)".to_string(),
            ],
        },
    ]
}

/// The refusal of a `Goetia` that is not as made says each thing that differs, where it can come from, to look for
/// tampering, and last the one command to run.
#[skuld::test]
fn a_refusal_says_what_differs_and_prints_one_command(#[fixture(scm_group)] _group: &Group) {
    for start in starts() {
        let dir = tempfile::tempdir().unwrap();
        let _access = start.make(dir.path());

        let said = refusal(dir.path());

        for line in &start.said {
            assert!(
                said.lines().any(|l| l == line),
                "{}: no `{line}` in: {said}",
                start.name
            );
        }
        assert!(said.contains(OLDER), "{}: {said}", start.name);
        assert!(said.contains(TAMPERED), "{}: {said}", start.name);
        let printed = printed_statements(&said);
        assert_eq!(printed.len(), 1, "{}: {said}", start.name);
        assert!(said.ends_with(printed[0]), "{}: {said}", start.name);
    }
}

/// What differs is all the refusal lists: the rest of the folder is as goetia makes it.
#[skuld::test]
fn a_refusal_lists_nothing_that_is_as_made(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    make_goetia_as_an_install_does(dir.path());
    set_owner(&goetia_folder(dir.path()), USERS);

    let said = refusal(dir.path());

    assert_eq!(said.lines().filter(|l| l.starts_with("  - ")).count(), 1, "{said}");
}

/// The command, pasted into either shell, makes `Goetia` pass from every way it can differ, and keeps what is in it.
#[skuld::test]
fn the_printed_command_makes_goetias_folder_pass_from_every_start(#[fixture(scm_group)] _group: &Group) {
    for shell in SHELLS {
        for start in starts() {
            let dir = tempfile::tempdir().unwrap();
            let _access = start.make(dir.path());
            assert_the_printed_command_mends(dir.path(), &goetia_folder(dir.path()), shell, start.name);
        }
    }
}

/// `logs` and `runs` each get their own permissions back, `logs` with nothing for Everyone.
#[skuld::test]
fn the_printed_command_makes_logs_and_runs_pass(#[fixture(scm_group)] _group: &Group) {
    for shell in SHELLS {
        for folder in ["logs", "runs"] {
            let dir = tempfile::tempdir().unwrap();
            runs_under(dir.path())
                .ensure_roots(&FolderCheck::new(CheckPermissions::Disable))
                .unwrap();
            let folder = goetia_folder(dir.path()).join(folder);
            fs::remove_dir(&folder).unwrap();
            make_inheriting(&folder);
            write_kept(&folder);
            grant_users_modify(&folder);
            set_owner(&folder, USERS);
            assert_the_printed_command_mends(dir.path(), &folder, shell, &folder.display().to_string());
        }
    }
}

/// What the refusal of `logs` says of the daemons whose logs are in it.
const INSTALL_DAEMONS_AGAIN: &str = "cannot open its log in this folder after the command until you run \
     `goetia daemon install` for it again";

/// The logs goetia 0.3 made inherit what their account may do from the folders above. The command for `Goetia` takes
/// that away, as does the one for `logs`, whose refusal says so; the daemon's next install lets the account append.
#[skuld::test]
fn a_log_an_older_goetia_made_is_its_accounts_again_after_an_install(#[fixture(scm_group)] _group: &Group) {
    let id = Id::try_from("frpc").unwrap();
    let account = sid_from_parts(5, &[19]);
    for shell in SHELLS {
        let dir = tempfile::tempdir().unwrap();
        // The entry `CREATOR OWNER` becomes on what LocalService makes, which this test cannot run as.
        let inherited = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;LS)(A;OICI;FRFX;;;BU)";
        set_dacl(&Descriptor::from_sddl(inherited).unwrap(), dir.path()).unwrap();
        let logs = logs_folder(dir.path());
        fs::create_dir_all(&logs).unwrap();
        write_kept(&logs);
        let log = default_log::path_in(&logs, id.as_str());
        fs::write(&log, "a line").unwrap();
        let may = || effective_rights(&log, &mut account.clone());
        assert_eq!(may() & DEFAULT_LOG_ACCESS, DEFAULT_LOG_ACCESS, "{}: before", shell.0);

        // The refusal of `Goetia`, then of `logs`.
        (shell.1)(&refusal(dir.path()));
        assert_ne!(
            may() & DEFAULT_LOG_ACCESS,
            DEFAULT_LOG_ACCESS,
            "{}: after Goetia's",
            shell.0
        );
        let said = refusal(dir.path());
        assert!(said.contains(INSTALL_DAEMONS_AGAIN), "{said}");
        assert_the_printed_command_mends(dir.path(), &logs, shell, "logs of an older goetia");
        assert_eq!(may() & DEFAULT_LOG_ACCESS, 0, "{}: after the one for logs", shell.0);

        default_log::ensure(dir.path(), &id, &Naming::alike(std::slice::from_ref(&account))).unwrap();
        assert_eq!(may(), DEFAULT_LOG_ACCESS, "{}: after the install", shell.0);
        assert_eq!(fs::read_to_string(&log).unwrap(), "a line");
    }
}

/// Only `logs` holds daemons' logs, and only the inherited permissions of a log change with the folder's: another owner
/// alone takes nothing from them. Where goetia may not read the permissions it cannot tell, and says it.
#[skuld::test]
fn only_a_refusal_of_logs_whose_logs_inherit_otherwise_says_to_install_again(#[fixture(scm_group)] _group: &Group) {
    type Change = fn(&Path) -> Option<NarrowedDacl>;
    let owner: Change = |folder| {
        set_owner(folder, USERS);
        None
    };
    let entry: Change = |folder| {
        grant_users_modify(folder);
        None
    };
    let unreadable: Change = |folder| Some(NarrowedDacl::new(folder, NOT_READABLE));
    for (folder, change, says_it) in [
        ("logs", owner, false),
        ("logs", entry, true),
        ("logs", unreadable, true),
        ("runs", entry, false),
        ("runs", unreadable, false),
        ("", entry, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        runs_under(dir.path())
            .ensure_roots(&FolderCheck::new(CheckPermissions::Disable))
            .unwrap();
        // `components` drops the separator that joining an empty name leaves.
        let changed: std::path::PathBuf = goetia_folder(dir.path()).join(folder).components().collect();
        let _access = change(&changed);

        let said = refusal(dir.path());

        assert!(said.contains(&format!("refusing {}:", changed.display())), "{said}");
        assert_eq!(said.contains(INSTALL_DAEMONS_AGAIN), says_it, "{said}");
    }
}

/// A path with what either shell expands, or ends a string at, is given to the command as it is: cmd's `%NAME%`,
/// PowerShell's `$name` and backtick, its quotes, and a letter that is not ASCII.
#[skuld::test]
fn the_printed_command_names_a_path_a_shell_would_change_as_it_is(#[fixture(scm_group)] _group: &Group) {
    for shell in SHELLS {
        let dir = tempfile::tempdir().unwrap();
        let program_data = dir
            .path()
            .join("%TEMP% $x `n [1] it's  \u{2018}q\u{2019} \u{201c}é\u{201d} & ^");
        fs::create_dir(&program_data).unwrap();
        make_inheriting(&goetia_folder(&program_data));
        write_kept(&goetia_folder(&program_data));
        assert_the_printed_command_mends(&program_data, &goetia_folder(&program_data), shell, "a path to quote");
    }
}

/// The command would give the link its permissions, or the file, and make no folder: neither refusal prints it.
#[skuld::test]
fn a_link_or_a_file_in_the_folders_place_is_refused_with_no_command() {
    let dir = tempfile::tempdir().unwrap();
    let goetia = goetia_folder(dir.path());
    let target = tempfile::tempdir().unwrap();
    crate::backend::scm::shim::acl::acl_tests::windows::junction(&goetia, target.path());

    let said = refusal(dir.path());
    assert!(printed_statements(&said).is_empty(), "a link: {said}");
    assert!(said.contains("delete the folder"), "a link: {said}");
    fs::remove_dir(&goetia).unwrap();

    fs::write(&goetia, "").unwrap();
    let said = refusal(dir.path());
    assert!(printed_statements(&said).is_empty(), "a file: {said}");
}

/// A link or a file is told from a folder where its permissions may not be read too.
#[skuld::test]
fn a_link_or_a_file_whose_permissions_may_not_be_read_is_refused_with_no_command() {
    let dir = tempfile::tempdir().unwrap();
    let goetia = goetia_folder(dir.path());
    let target = tempfile::tempdir().unwrap();
    crate::backend::scm::shim::acl::acl_tests::windows::junction(&goetia, target.path());

    let unreadable = NarrowedDacl::new(&goetia, NOT_READABLE);
    let said = refusal(dir.path());
    assert!(printed_statements(&said).is_empty(), "a link: {said}");
    assert!(said.contains("delete the folder"), "a link: {said}");
    drop(unreadable);
    fs::remove_dir(&goetia).unwrap();

    fs::write(&goetia, "").unwrap();
    let _unreadable = NarrowedDacl::new(&goetia, NOT_READABLE);
    let said = refusal(dir.path());
    assert!(printed_statements(&said).is_empty(), "a file: {said}");
    assert!(said.contains("delete the folder"), "a file: {said}");
}

/// The refusal of `Goetia\<changed>` that `change` changes after it was found as made, while `Goetia\<judged>` is
/// judged. An empty name is `Goetia` itself.
fn refusal_of_a_folder_changed_while_judged(
    program_data: &Path,
    (judged, changed): (&str, &str),
    change: impl Fn(&Path),
) -> String {
    make_goetia_folders(program_data, |_| Ok(Judged::Unjudged)).unwrap();
    // `components` drops the separator that joining an empty name leaves.
    let under = |name: &str| -> std::path::PathBuf { goetia_folder(program_data).join(name).components().collect() };
    let (judged, changed) = (under(judged), under(changed));

    let refused = make_goetia_folders(program_data, |path| {
        if path != judged {
            return Ok(Judged::Unjudged);
        }
        change(&changed);
        enabled().judge(path)
    })
    .unwrap_err();

    let said = refused.report().to_string();
    assert!(said.contains(&format!("refusing {}:", changed.display())), "{said}");
    assert_eq!(printed_statements(&said).len(), 1, "{said}");
    said
}

const JUDGED_AND_CHANGED: [(&str, &str); 3] = [("", ""), ("logs", ""), ("logs", "logs")];

/// A folder of goetia's that another account takes over after it was found as made, while it or one in it is judged,
/// is refused with what differs and the command too.
#[skuld::test]
fn a_folder_changed_while_it_is_judged_is_refused_with_the_command(#[fixture(scm_group)] _group: &Group) {
    for folders in JUDGED_AND_CHANGED {
        let dir = tempfile::tempdir().unwrap();

        let said = refusal_of_a_folder_changed_while_judged(dir.path(), folders, |changed| set_owner(changed, USERS));

        assert!(said.contains(&format!("  - owner: {};", users())), "{said}");
    }
}

/// So is one whose permissions may no longer be read.
#[skuld::test]
fn a_folder_made_unreadable_while_it_is_judged_is_refused_with_the_command(#[fixture(scm_group)] _group: &Group) {
    for folders in JUDGED_AND_CHANGED {
        let dir = tempfile::tempdir().unwrap();
        let narrowed = RefCell::new(None);

        let said = refusal_of_a_folder_changed_while_judged(dir.path(), folders, |changed| {
            *narrowed.borrow_mut() = Some(NarrowedDacl::new(changed, NOT_READABLE));
        });

        assert!(said.lines().any(|line| line == MAY_NOT_BE_READ), "{said}");
    }
}
