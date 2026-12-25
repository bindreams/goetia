use std::cell::{Cell, RefCell};
use std::fs;
use std::path::Path;

use super::*;
use crate::backend::scm::default_log::{self, Naming};
use crate::backend::scm::runs::Runs;
use crate::backend::scm::shim::acl::acl_tests::windows::junction;
use crate::backend::scm::shim::acl::{
    CheckPermissions, DEFAULT_LOG_ACCESS, FolderCheck, Judged, account_name, is_as_wanted, read_path,
};
use crate::backend::scm::sid::{administrators, sid_from_parts};
use crate::backend::scm::test_support::{
    NarrowedDacl, effective_rights, make_mount_point, set_dacl, set_owner, set_reparse_point,
};
use crate::elevation::test_support::process_user_sid;
use crate::spec::Id;
use crate::testing::groups::{Group, own_folders, scm_group};
use crate::testing::{printed_statements, run_printed_commands};

fn enabled() -> FolderCheck {
    FolderCheck::new(CheckPermissions::Enable)
}

/// A `Goetia` that is there and is not as goetia makes it (here inheriting, as goetia made it before it was protected,
/// and owned by this account, as a standard user can make it in `%ProgramData%`) is refused as not as made, naming
/// it, under the real judgement, not as unsafe. Nothing is made in it.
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

/// Reading the permissions of a folder on a volume that keeps no ACLs (the named-pipe file system's root) refuses it for
/// the volume, so that it is not held to how goetia makes it: deleting it would not help.
#[skuld::test]
fn a_folder_that_is_there_on_a_volume_that_keeps_no_acls_is_refused_for_the_volume() {
    let root = Path::new(r"\\.\pipe\");

    let refused = read_permissions(&open_to_read_permissions(root).unwrap(), root).unwrap_err();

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
fn the_ownership_of_a_folder_is_read_from_the_folder_itself(#[fixture(own_folders)] _own: &()) {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Goetia");
    assert_eq!(ownership(&folder).unwrap(), FolderOwnership::Missing);

    let target = tempfile::tempdir().unwrap();
    junction(&folder, target.path());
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
    make_mount_point(&goetia, target.path());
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

/// What a refusal says to do before a command that gives the folder goetia's owner and permissions.
const TAMPERED: &str = "make sure the folder has not been tampered with";

/// What a refusal says to do before a command that moves the folder aside.
const STOP_DAEMONS: &str = "First stop every daemon that goetia installed";

/// What a refusal says of a folder goetia can read, whatever differs.
const OLDER: &str = "An older goetia may have made the folder this way, or somebody changed it.";

/// What a refusal says of a folder whose permissions the test's account may not read.
const MAY_NOT_BE_READ: &str = "goetia may not read its owner and permissions (access denied)";

/// What a refusal says of a link or a file, whose way out is no command.
const NO_FOLDER: &str = "it is a link or not a folder";

/// What a refusal says to do once a link or a file that hid what goetia keeps for the daemons is deleted.
const REINSTALL: &str = "install every daemon again";

/// Goetia's own permissions and an entry for one property of a directory service's object: type 5.
const WITH_AN_UNKNOWN_ENTRY: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;WD)\
     (OA;;FR;bf967aba-0de6-11d0-a285-00aa003049e2;;BU)";

/// What a refusal lists of that entry.
const UNKNOWN_ENTRY: &str = "- should not be there: an entry of a kind goetia does not know (type 5)";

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

/// Runs the one command `text` prints in `cmd`, as a line typed at its prompt. How it went.
fn printed_command_in_cmd(text: &str) -> std::process::Output {
    use std::os::windows::process::CommandExt as _;

    let [command] = printed_statements(text)[..] else {
        panic!("one command is printed: {text}");
    };
    // With `/S`, `cmd` takes away the outer quotes and runs the rest as it is.
    std::process::Command::new("cmd")
        .raw_arg(format!("/D /S /C \"{command}\""))
        .output()
        .unwrap()
}

/// [`printed_command_in_cmd`], which must succeed.
fn run_printed_command_in_cmd(text: &str) {
    let ran = printed_command_in_cmd(text);
    assert!(
        ran.status.success(),
        "{text}: {}\n{}{}",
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

/// The one folder a printed command moved `folder` to.
fn moved_aside(folder: &Path) -> PathBuf {
    let prefix = format!("{}.old-", folder.file_name().unwrap().to_str().unwrap());
    let moved: Vec<PathBuf> = fs::read_dir(folder.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.file_name().unwrap().to_string_lossy().starts_with(&prefix))
        .collect();
    let [moved] = &moved[..] else {
        panic!("one folder {prefix}* beside {}: {moved:?}", folder.display());
    };
    moved.clone()
}

/// Runs the command `folder`'s refusal prints in `shell`, and asserts that it names `folder`, that the next install
/// then passes, and that the file [`write_kept`] put in the folder is as it was: in the folder, or, where the command
/// `moves` it aside, in the folder it moved it to.
fn assert_the_printed_command_mends(program_data: &Path, folder: &Path, moves: bool, (shell, run): Shell, start: &str) {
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
    let kept_in = if moves {
        moved_aside(folder)
    } else {
        folder.to_path_buf()
    };
    assert_eq!(
        fs::read_to_string(kept_in.join(KEPT)).unwrap_or_else(|e| panic!("{case}: {e}")),
        "a line",
        "{case}"
    );
}

const KEPT: &str = "kept.log";

fn write_kept(folder: &Path) {
    fs::write(folder.join(KEPT), "a line").unwrap();
}

/// The permissions `%ProgramData%` has on a stock Windows, which goetia 0.4.0's `Goetia` inherits. `AI` with `AR` marks
/// them as ones that pass on inheritance, as the real ones are: without it Windows can report the folder as protected.
const STOCK_PROGRAM_DATA: &str =
    "D:PARAI(A;OICIIO;GA;;;CO)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)(A;CI;DCLCRPCR;;;BU)";

/// Makes `folder` with Administrators as its owner and what its parent passes on, as goetia 0.4.0 made `Goetia`.
fn make_inheriting(folder: &Path) {
    Descriptor::from_sddl("O:BA")
        .unwrap()
        .create_each(&[folder.to_path_buf()], &Judged::Unjudged)
        .unwrap();
}

/// Makes `own`, one of the folders in `goetia`, as an install does. Its path.
fn make_as_an_install_does(own: OwnFolder, goetia: &Path) -> PathBuf {
    let folder = own.path(goetia.parent().unwrap());
    own.descriptor()
        .unwrap()
        .create_each(std::slice::from_ref(&folder), &Judged::Unjudged)
        .unwrap();
    folder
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
    /// Whether the folder is made as goetia 0.4.0 made it in a stock `%ProgramData%`, or as an install makes it now.
    inheriting: bool,
    /// What is changed of the folder then. The guard gives the test its access back.
    change: fn(&Path) -> Option<NarrowedDacl>,
    /// What the refusal says of it, a line each; `None` where goetia may not read the permissions.
    said: Option<Vec<String>>,
    remedy: Remedy,
}

/// What the command a refusal prints does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Remedy {
    /// It gives the folder goetia's owner and permissions.
    TakeOver,
    /// It moves the folder aside as it is.
    Move,
    /// It takes the folder for the person who runs it, as Administrators may not rename it as it is, and moves it aside.
    TakeAndMove,
}

impl Start {
    /// Makes `Goetia` this way under `program_data`, with a file in it.
    fn make(&self, program_data: &Path) -> Option<NarrowedDacl> {
        let goetia = goetia_folder(program_data);
        if self.inheriting {
            set_dacl(&Descriptor::from_sddl(STOCK_PROGRAM_DATA).unwrap(), program_data).unwrap();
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
    let creator_owner = name(3, &[0]);
    let all = "(this folder and everything in it)";
    let inherits = "- inheritance is on: the folder takes permissions from the folder it is in; goetia turns that off";
    let owner_is_users = format!("- owner: {users}; goetia sets {administrators}");
    let only_reads = |name: &str| format!("- should not be there: {name} allowed: read permissions (this folder only)");
    let (administrators_only_read, owner_only_reads) = (only_reads(&administrators), only_reads(&name(3, &[4])));
    let users_modify = format!("- should not be there: {users} allowed: modify {all}");
    let no_everyone = format!("- missing: {everyone} allowed: read and execute {all}");
    vec![
        Start {
            name: "made by goetia 0.4.0",
            inheriting: true,
            change: |_| None,
            said: Some(vec![
                inherits.to_string(),
                format!(
                    "- should not be there: {creator_owner} allowed: full control (everything in it, not the folder \
                     itself)"
                ),
                format!("- should not be there: {users} allowed: read and execute {all}"),
                format!(
                    "- should not be there: {users} allowed: create files, create folders, write extended \
                     attributes, write attributes (this folder and the folders in it)"
                ),
                no_everyone.clone(),
            ]),
            remedy: Remedy::TakeOver,
        },
        Start {
            name: "made by goetia 0.4.0, with its logs and runs",
            inheriting: true,
            change: |goetia| {
                make_as_an_install_does(OwnFolder::Logs, goetia);
                make_as_an_install_does(OwnFolder::Runs, goetia);
                None
            },
            said: Some(vec![inherits.to_string()]),
            remedy: Remedy::TakeOver,
        },
        Start {
            name: "made by goetia 0.4.0, and SYSTEM's since",
            inheriting: true,
            change: |goetia| {
                set_owner(goetia, SYSTEM);
                None
            },
            said: Some(vec![
                format!("- owner: {}; goetia sets {administrators}", name(5, &[18])),
                inherits.to_string(),
            ]),
            remedy: Remedy::Move,
        },
        Start {
            name: "made by another account",
            inheriting: true,
            change: |goetia| {
                set_owner(goetia, USERS);
                None
            },
            said: Some(vec![owner_is_users.clone(), inherits.to_string()]),
            remedy: Remedy::Move,
        },
        Start {
            name: "another owner alone",
            inheriting: false,
            change: |goetia| {
                set_owner(goetia, USERS);
                None
            },
            said: Some(vec![owner_is_users.clone()]),
            remedy: Remedy::Move,
        },
        Start {
            name: "an entry too many",
            inheriting: false,
            change: |goetia| {
                grant_users_modify(goetia);
                None
            },
            said: Some(vec![users_modify.clone()]),
            remedy: Remedy::Move,
        },
        Start {
            name: "inherited entries and one of its own",
            inheriting: true,
            change: |goetia| {
                grant_users_modify(goetia);
                None
            },
            said: Some(vec![inherits.to_string(), users_modify]),
            remedy: Remedy::Move,
        },
        Start {
            name: "an entry missing",
            inheriting: false,
            change: |goetia| Some(NarrowedDacl::new(goetia, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")),
            said: Some(vec![no_everyone.clone()]),
            remedy: Remedy::TakeOver,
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
            said: Some(vec![format!(
                "- should not be there: {administrators} denied: create files (this folder only)"
            )]),
            remedy: Remedy::TakeOver,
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
            said: Some(vec![format!(
                "- should not be there: S-1-5-21-1-2-3-1001 allowed: full control {all}"
            )]),
            remedy: Remedy::Move,
        },
        Start {
            name: "no permissions at all",
            inheriting: false,
            change: |goetia| Some(NarrowedDacl::new(goetia, "D:NO_ACCESS_CONTROL")),
            said: Some(vec![
                "- the folder has no permission list, so every account has full control".to_string(),
            ]),
            remedy: Remedy::Move,
        },
        Start {
            name: "administrators can only read the permissions",
            inheriting: false,
            change: |goetia| {
                set_owner(goetia, USERS);
                Some(NarrowedDacl::new(goetia, "D:P(A;OICI;FA;;;BU)(A;;RC;;;BA)"))
            },
            said: Some(vec![owner_is_users.clone(), administrators_only_read.clone()]),
            remedy: Remedy::Move,
        },
        Start {
            name: "administrators and the owner can only read the permissions",
            inheriting: false,
            change: |goetia| {
                set_owner(goetia, USERS);
                Some(NarrowedDacl::new(goetia, "D:P(A;OICI;FA;;;SY)(A;;RC;;;BA)(A;;RC;;;OW)"))
            },
            said: Some(vec![owner_is_users.clone(), administrators_only_read, owner_only_reads]),
            remedy: Remedy::TakeAndMove,
        },
        Start {
            name: "SYSTEM's alone",
            inheriting: false,
            change: |goetia| {
                set_owner(goetia, SYSTEM);
                Some(NarrowedDacl::new(goetia, "D:P(A;OICI;FA;;;SY)"))
            },
            said: None,
            remedy: Remedy::TakeAndMove,
        },
        Start {
            name: "administrators and the owner, another account, may not read the permissions",
            inheriting: false,
            change: |goetia| {
                set_owner(goetia, USERS);
                Some(NarrowedDacl::new(goetia, NOT_READABLE))
            },
            said: None,
            remedy: Remedy::TakeAndMove,
        },
        Start {
            name: "administrators, who own it, may not read the permissions",
            inheriting: false,
            change: |goetia| Some(NarrowedDacl::new(goetia, NOT_READABLE)),
            said: None,
            remedy: Remedy::TakeAndMove,
        },
        Start {
            name: "another owner and an entry of a kind goetia does not know",
            inheriting: false,
            change: |goetia| {
                set_owner(goetia, USERS);
                Some(NarrowedDacl::new(goetia, WITH_AN_UNKNOWN_ENTRY))
            },
            said: Some(vec![owner_is_users, UNKNOWN_ENTRY.to_string()]),
            remedy: Remedy::Move,
        },
        Start {
            name: "an entry of a kind goetia does not know",
            inheriting: false,
            change: |goetia| Some(NarrowedDacl::new(goetia, WITH_AN_UNKNOWN_ENTRY)),
            said: Some(vec![UNKNOWN_ENTRY.to_string()]),
            remedy: Remedy::Move,
        },
        Start {
            name: "made by goetia 0.4.0, with logs that users can add to",
            inheriting: true,
            change: |goetia| {
                make_inheriting(&goetia.join("logs"));
                None
            },
            said: Some(vec![inherits.to_string()]),
            remedy: Remedy::Move,
        },
        Start {
            name: "made by goetia 0.4.0, with runs that another account owns",
            inheriting: true,
            change: |goetia| {
                set_owner(&make_as_an_install_does(OwnFolder::Runs, goetia), USERS);
                None
            },
            said: Some(vec![inherits.to_string()]),
            remedy: Remedy::Move,
        },
        Start {
            name: "made by goetia 0.4.0, with logs whose files another account may change",
            inheriting: true,
            change: |goetia| {
                let logs = make_as_an_install_does(OwnFolder::Logs, goetia);
                let for_files = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OIIO;FA;;;BU)";
                set_dacl(&Descriptor::from_sddl(for_files).unwrap(), &logs).unwrap();
                None
            },
            said: Some(vec![inherits.to_string()]),
            remedy: Remedy::Move,
        },
        Start {
            name: "mended by hand, with logs that inherit and hold another account's file",
            inheriting: false,
            change: |goetia| {
                let mended = NarrowedDacl::new(goetia, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
                let logs = goetia.join("logs");
                make_inheriting(&logs);
                write_kept(&logs);
                set_owner(&logs.join(KEPT), USERS);
                Some(mended)
            },
            said: Some(vec![no_everyone.clone()]),
            remedy: Remedy::Move,
        },
    ]
}

/// The refusal of a `Goetia` that is not as made says each thing that differs, where it can come from, what to do before
/// the command, and last the one command to run.
#[skuld::test]
fn a_refusal_says_what_differs_and_prints_one_command(#[fixture(scm_group)] _group: &Group) {
    for start in starts() {
        let dir = tempfile::tempdir().unwrap();
        let _access = start.make(dir.path());

        let said = refusal(dir.path());

        for line in start.said.iter().flatten() {
            assert!(
                said.lines().any(|l| l.trim_start() == line),
                "{}: no `{line}` in: {said}",
                start.name
            );
        }
        let readable = start.said.is_some();
        assert_eq!(said.contains(MAY_NOT_BE_READ), !readable, "{}: {said}", start.name);
        assert_eq!(
            said.contains(OLDER),
            readable,
            "{}: no older goetia made a folder administrators may not read: {said}",
            start.name
        );
        let printed = printed_statements(&said);
        assert_eq!(printed.len(), 1, "{}: {said}", start.name);
        let moves = start.remedy != Remedy::TakeOver;
        assert_eq!(printed[0].contains("::Move("), moves, "{}: {said}", start.name);
        assert_eq!(
            printed[0].contains("takeown"),
            start.remedy != Remedy::Move,
            "{}: a folder is moved as it is where that works, so that a failed move changes nothing: {said}",
            start.name
        );
        assert_eq!(said.contains(STOP_DAEMONS), moves, "{}: {said}", start.name);
        assert_eq!(said.contains(TAMPERED), !moves, "{}: {said}", start.name);
        assert!(said.ends_with(printed[0]), "{}: {said}", start.name);
    }
}

/// `logs` in a refused `Goetia` whose permissions may not be read may be another account's. The command is not run: the
/// guard's handle is in `Goetia`, and Windows renames no folder while something in it is open.
#[skuld::test]
fn a_goetia_folder_with_logs_that_may_not_be_read_is_to_be_moved_aside(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    set_dacl(&Descriptor::from_sddl(STOCK_PROGRAM_DATA).unwrap(), dir.path()).unwrap();
    make_inheriting(&goetia_folder(dir.path()));
    let logs = logs_folder(dir.path());
    make_inheriting(&logs);
    let _unreadable = NarrowedDacl::new(&logs, NOT_READABLE);

    let said = refusal(dir.path());

    assert!(printed_statements(&said)[0].contains("::Move("), "{said}");
}

/// What differs is all the refusal lists: the rest of the folder is as goetia makes it.
#[skuld::test]
fn a_refusal_lists_nothing_that_is_as_made(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    make_goetia_as_an_install_does(dir.path());
    set_owner(&goetia_folder(dir.path()), USERS);

    let said = refusal(dir.path());

    assert_eq!(
        said.lines().filter(|l| l.trim_start().starts_with("- ")).count(),
        1,
        "{said}"
    );
}

/// After the command, pasted into either shell, the next install passes from every way `Goetia` can differ, and what was
/// in it is kept.
#[skuld::test]
fn the_printed_command_makes_goetias_folder_pass_from_every_start(#[fixture(scm_group)] _group: &Group) {
    for shell in SHELLS {
        for start in starts() {
            let dir = tempfile::tempdir().unwrap();
            let _access = start.make(dir.path());
            let moves = start.remedy != Remedy::TakeOver;
            assert_the_printed_command_mends(dir.path(), &goetia_folder(dir.path()), moves, shell, start.name);
        }
    }
}

/// `logs` and `runs` refused alone are moved aside, whatever differs: also where only an entry is missing, which for
/// `logs` is Administrators'.
#[skuld::test]
fn the_printed_command_makes_logs_and_runs_pass(#[fixture(scm_group)] _group: &Group) {
    type Change = fn(OwnFolder, &Path) -> Option<NarrowedDacl>;
    let changes: [(&str, Change); 3] = [
        ("inheriting", |_, folder| {
            fs::remove_dir(folder).unwrap();
            make_inheriting(folder);
            write_kept(folder);
            None
        }),
        ("another account's", |_, folder| {
            write_kept(folder);
            grant_users_modify(folder);
            set_owner(folder, USERS);
            None
        }),
        ("an entry missing", |own, folder| {
            write_kept(folder);
            let rest = match own {
                OwnFolder::Logs => "D:P(A;OICI;FA;;;SY)",
                OwnFolder::Goetia | OwnFolder::Runs => "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            };
            Some(NarrowedDacl::new(folder, rest))
        }),
    ];
    for shell in SHELLS {
        for own in [OwnFolder::Logs, OwnFolder::Runs] {
            for (start, change) in changes {
                let dir = tempfile::tempdir().unwrap();
                runs_under(dir.path())
                    .ensure_roots(&FolderCheck::new(CheckPermissions::Disable))
                    .unwrap();
                let folder = own.path(dir.path());
                let _access = change(own, &folder);
                assert_the_printed_command_mends(dir.path(), &folder, true, shell, &format!("{own:?}, {start}"));
            }
        }
    }
}

/// A move that fails after the command took the folder leaves it the person's who ran the command, so that the next
/// refusal moves it aside too, whatever entries an account with a handle from before then gives it: here those of the
/// folder goetia 0.4.0 made, which is taken over where Administrators own it.
#[skuld::test]
fn a_folder_whose_move_failed_is_still_to_be_moved_aside(#[fixture(scm_group)] _group: &Group) {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, READ_CONTROL, WRITE_DAC};

    let dir = tempfile::tempdir().unwrap();
    let goetia = goetia_folder(dir.path());
    make_goetia_as_an_install_does(dir.path());
    write_kept(&goetia);
    set_owner(&goetia, "S-1-5-19");
    let kept_handle = fs::OpenOptions::new()
        .access_mode(WRITE_DAC | READ_CONTROL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&goetia)
        .unwrap();
    let in_use = fs::File::open(goetia.join(KEPT)).unwrap();
    // LocalService's, which the test's token has no group of: an entry for Users would let it rename the folder.
    let _access = NarrowedDacl::new(&goetia, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;LS)");

    let said = refusal(dir.path());
    let ran = printed_command_in_cmd(&said);

    assert!(!ran.status.success(), "a file in the folder is open: {said}");
    assert!(goetia.is_dir(), "it was not moved: {said}");
    let (now, _) = read_permissions(&kept_handle, &goetia).unwrap();
    assert_eq!(now.owner, process_user_sid(), "the person who ran the command: {said}");
    Descriptor::from_sddl(STOCK_PROGRAM_DATA)
        .unwrap()
        .set_dacl_of(&kept_handle)
        .unwrap();
    let said = refusal(dir.path());
    assert!(printed_statements(&said)[0].contains("::Move("), "{said}");

    drop(in_use);
    assert_the_printed_command_mends(dir.path(), &goetia, true, SHELLS[0], "the file is closed");
}

/// The logs goetia 0.3 made inherit what their account may do from the folders above. `Goetia` is moved aside with them,
/// the daemon's next install makes a log its account may append to, and the old one is in the moved folder.
#[skuld::test]
fn a_log_an_older_goetia_made_is_its_accounts_again_after_an_install(#[fixture(scm_group)] _group: &Group) {
    let id = Id::try_from("frpc").unwrap();
    let account = sid_from_parts(5, &[19]);
    for shell in SHELLS {
        let dir = tempfile::tempdir().unwrap();
        // The entry `CREATOR OWNER` becomes on what LocalService makes, which this test cannot run as.
        let inherited = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;LS)(A;OICI;FRFX;;;BU)";
        set_dacl(&Descriptor::from_sddl(inherited).unwrap(), dir.path()).unwrap();
        let (goetia, logs) = (goetia_folder(dir.path()), logs_folder(dir.path()));
        fs::create_dir_all(&logs).unwrap();
        write_kept(&goetia);
        let log = default_log::path_in(&logs, id.as_str());
        fs::write(&log, "a line").unwrap();

        assert_the_printed_command_mends(dir.path(), &goetia, true, shell, "Goetia of an older goetia");
        default_log::ensure(dir.path(), &id, &Naming::alike(std::slice::from_ref(&account))).unwrap();

        let may = effective_rights(&log, &mut account.clone());
        assert_eq!(may, DEFAULT_LOG_ACCESS, "{}: the new log", shell.0);
        assert_eq!(fs::read_to_string(&log).unwrap(), "", "{}: the new log", shell.0);
        let old = moved_aside(&goetia).join("logs").join(log.file_name().unwrap());
        assert_eq!(fs::read_to_string(old).unwrap(), "a line", "{}: the old log", shell.0);
    }
}

/// A path with what either shell expands, or ends a string at, is given to each command as it is: cmd's `%NAME%`,
/// PowerShell's `$name` and backtick, its quotes, and a letter that is not ASCII.
#[skuld::test]
fn the_printed_command_names_a_path_a_shell_would_change_as_it_is(#[fixture(scm_group)] _group: &Group) {
    for shell in SHELLS {
        for moves in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let program_data = dir
                .path()
                .join("%TEMP% $x `n [1] it's  \u{2018}q\u{2019} \u{201c}é\u{201d} & ^");
            let goetia = goetia_folder(&program_data);
            fs::create_dir(&program_data).unwrap();
            set_dacl(&Descriptor::from_sddl(STOCK_PROGRAM_DATA).unwrap(), &program_data).unwrap();
            make_inheriting(&goetia);
            write_kept(&goetia);
            if moves {
                set_owner(&goetia, USERS);
            }
            assert_the_printed_command_mends(&program_data, &goetia, moves, shell, "a path to quote");
        }
    }
}

/// Asserts that the refusal `said` is of `folder` as a link or a file, and prints no command.
fn assert_refused_as_no_folder(said: &str, folder: &Path, case: &str) {
    assert!(
        said.contains(&format!("refusing {}: {NO_FOLDER}", folder.display())),
        "{case}: {said}"
    );
    assert!(printed_statements(said).is_empty(), "{case}: {said}");
}

/// The command would set the link's or file's permissions and make no folder, so neither refusal prints it.
#[skuld::test]
fn a_link_or_a_file_in_the_folders_place_is_refused_with_no_command() {
    let dir = tempfile::tempdir().unwrap();
    let goetia = goetia_folder(dir.path());
    let target = tempfile::tempdir().unwrap();
    junction(&goetia, target.path());

    assert_refused_as_no_folder(&refusal(dir.path()), &goetia, "a link");
    fs::remove_dir(&goetia).unwrap();

    fs::write(&goetia, "").unwrap();
    assert_refused_as_no_folder(&refusal(dir.path()), &goetia, "a file");
}

/// A link or a file is told from a folder where its permissions may not be read too.
#[skuld::test]
fn a_link_or_a_file_whose_permissions_may_not_be_read_is_refused_with_no_command() {
    let dir = tempfile::tempdir().unwrap();
    let goetia = goetia_folder(dir.path());
    let target = tempfile::tempdir().unwrap();
    junction(&goetia, target.path());

    let unreadable = NarrowedDacl::new(&goetia, NOT_READABLE);
    assert_refused_as_no_folder(&refusal(dir.path()), &goetia, "a link");
    drop(unreadable);
    fs::remove_dir(&goetia).unwrap();

    fs::write(&goetia, "").unwrap();
    let _unreadable = NarrowedDacl::new(&goetia, NOT_READABLE);
    assert_refused_as_no_folder(&refusal(dir.path()), &goetia, "a file");
}

const OWN_FOLDERS: [OwnFolder; 3] = [OwnFolder::Goetia, OwnFolder::Logs, OwnFolder::Runs];

/// Makes goetia's folders as an install does, and then takes away `own` with what is in it. Its path.
fn all_but(program_data: &Path, own: OwnFolder) -> PathBuf {
    runs_under(program_data)
        .ensure_roots(&FolderCheck::new(CheckPermissions::Disable))
        .unwrap();
    let folder = own.path(program_data);
    fs::remove_dir_all(&folder).unwrap();
    folder
}

/// A junction or a file with goetia's own owner and permissions, as the printed command leaves one, is still no folder
/// of goetia's: it is refused in the place of each, with no command, and nothing is made through the junction. In the
/// place of `Goetia` or `runs` it hid the folders of the tasks' run records, which only each task's install makes.
#[skuld::test]
fn a_link_or_a_file_with_goetias_owner_and_permissions_is_refused_with_no_command(
    #[fixture(scm_group)] _group: &Group,
) {
    for own in OWN_FOLDERS {
        let dir = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let folder = all_but(dir.path(), own);
        let descriptor = own.descriptor().unwrap();
        descriptor
            .create_each(std::slice::from_ref(&folder), &Judged::Unjudged)
            .unwrap();
        make_mount_point(&folder, target.path());
        let link = read_path(&folder).unwrap();
        assert!(is_as_wanted(&link, &descriptor.wanted().unwrap()), "{own:?}: {link:?}");

        let made = runs_under(dir.path()).ensure_roots(&FolderCheck::new(CheckPermissions::Disable));

        let through = fs::read_dir(target.path()).unwrap().count();
        assert_eq!(through, 0, "{own:?}: nothing is made through the link");
        let said = made.expect_err("a link is refused").report().to_string();
        assert_refused_as_no_folder(&said, &folder, &format!("a link at {own:?}"));
        assert!(said.contains(REINSTALL), "{own:?}: {said}");

        fs::remove_dir(&folder).unwrap();
        fs::write(&folder, "").unwrap();
        set_owner(&folder, "S-1-5-32-544");
        set_dacl(&descriptor, &folder).unwrap();
        let said = refusal(dir.path());
        assert_refused_as_no_folder(&said, &folder, &format!("a file at {own:?}"));
        assert!(said.contains(REINSTALL), "{own:?}: {said}");
    }
}

/// A folder whose reparse tag names no other file (`IO_REPARSE_TAG_HSM2` here) is no link: it is judged by its own owner
/// and permissions. The folder is `logs`, as Windows opens nothing in a folder whose tag no driver handles.
#[skuld::test]
fn a_folder_with_a_tag_that_is_no_links_is_held_to_its_owner_and_permissions(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let logs = logs_folder(dir.path());
    let install = || runs_under(dir.path()).ensure_roots(&FolderCheck::new(CheckPermissions::Disable));
    install().unwrap();
    set_reparse_point(&logs, 0x8000_0007, b"x");

    install().unwrap_or_else(|e| panic!("as goetia makes it: {}", e.report()));

    let unreadable = NarrowedDacl::new(&logs, NOT_READABLE);
    let said = refusal(dir.path());
    assert!(said.contains(MAY_NOT_BE_READ), "{said}");
    drop(unreadable);

    let _changed = NarrowedDacl::new(&logs, WITH_AN_UNKNOWN_ENTRY);
    let said = refusal(dir.path());
    assert!(said.contains(UNKNOWN_ENTRY), "{said}");
}

/// The judgement that makes nothing refuses such a junction too.
#[skuld::test]
fn a_link_with_goetias_owner_and_permissions_is_refused_where_nothing_is_made(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let goetia = goetia_folder(dir.path());
    make_goetia_as_an_install_does(dir.path());
    make_mount_point(&goetia, target.path());

    let refused = goetia_folders(dir.path(), |_| Ok(Judged::Unjudged), Making::Nothing).unwrap_err();

    assert_refused_as_no_folder(&refused.report().to_string(), &goetia, "a link");
}

/// A junction put in a folder's place once its refusal is printed, by an account that could still change it: each command
/// leaves what the junction leads to as it was. After the one that gives the folder goetia's permissions the next install
/// refuses the junction; the others move the junction itself aside, and the next install makes the folder.
#[skuld::test]
fn a_link_put_in_the_folders_place_before_the_command_is_refused_after_it_or_moved_by_it(
    #[fixture(scm_group)] _group: &Group,
) {
    for (shell, run) in SHELLS {
        for (own, remedy) in [
            (OwnFolder::Goetia, Remedy::TakeOver),
            (OwnFolder::Goetia, Remedy::Move),
            (OwnFolder::Goetia, Remedy::TakeAndMove),
            (OwnFolder::Logs, Remedy::Move),
            (OwnFolder::Runs, Remedy::Move),
        ] {
            let case = format!("{own:?}, {remedy:?}, in {shell}");
            let dir = tempfile::tempdir().unwrap();
            set_dacl(&Descriptor::from_sddl(STOCK_PROGRAM_DATA).unwrap(), dir.path()).unwrap();
            let target = tempfile::tempdir().unwrap();
            write_kept(target.path());
            let security = || [target.path().to_path_buf(), target.path().join(KEPT)].map(|at| read_path(&at).unwrap());
            let before = security();
            let folder = all_but(dir.path(), own);
            make_inheriting(&folder);
            let access = match remedy {
                Remedy::TakeOver => None,
                Remedy::Move => {
                    set_owner(&folder, USERS);
                    None
                }
                Remedy::TakeAndMove => Some(NarrowedDacl::new(&folder, NOT_READABLE)),
            };
            let said = refusal(dir.path());
            drop(access);
            fs::remove_dir(&folder).unwrap();
            junction(&folder, target.path());

            run(&said);

            assert_eq!(security(), before, "{case}: what the link leads to");
            if remedy != Remedy::TakeOver {
                let moved = moved_aside(&folder).symlink_metadata().unwrap();
                assert!(moved.is_symlink(), "{case}: the junction itself is moved");
                runs_under(dir.path())
                    .ensure_roots(&FolderCheck::new(CheckPermissions::Disable))
                    .unwrap_or_else(|e| panic!("{case}: {}", e.report()));
            } else {
                assert_refused_as_no_folder(&refusal(dir.path()), &folder, &case);
            }
            assert_eq!(
                fs::read_dir(target.path()).unwrap().count(),
                1,
                "{case}: nothing is made through the link"
            );
        }
    }
}

/// A `Goetia` at a path longer than `MAX_PATH` is read as any other.
#[skuld::test]
fn a_goetia_folder_at_a_path_longer_than_max_path_is_held_to_how_it_is_made() {
    let dir = tempfile::tempdir().unwrap();
    let program_data = dir
        .path()
        .join("a".repeat(100))
        .join("b".repeat(100))
        .join("c".repeat(100));
    let goetia = goetia_folder(&program_data);
    fs::create_dir_all(&goetia).unwrap();

    let said = refusal(&program_data);

    assert!(said.contains(&format!("refusing {}:", goetia.display())), "{said}");
    assert!(said.contains("- inheritance is on"), "{said}");
}

/// `Goetia` is made in the folder that was judged, and in no other: not where a mount point leads that the folder
/// became once it was judged.
#[skuld::test]
fn goetias_folder_is_not_made_where_its_parent_leads_since_it_was_judged() {
    let dir = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let program_data = dir.path().join("ProgramData");
    fs::create_dir(&program_data).unwrap();
    let judged_at = program_data.canonicalize().unwrap();

    let refused = make_goetia_folders(&program_data, |_| {
        make_mount_point(&program_data, target.path());
        Ok(Judged::At(judged_at.clone()))
    })
    .unwrap_err();

    assert!(
        matches!(&refused, Error::FolderNotAsJudged { path, .. } if path == &program_data),
        "{refused:?}"
    );
    assert_eq!(fs::read_dir(target.path()).unwrap().count(), 0, "nothing was made");
}

/// `logs` and `runs` are made and read in `Goetia` itself, and not where a mount point leads that it became, while it was
/// empty, after it was found as made. Where that leads passes the judgement, and may hold them as goetia makes them.
#[skuld::test]
fn logs_and_runs_are_not_made_where_goetia_leads_since_it_was_found_as_made(#[fixture(scm_group)] _group: &Group) {
    for (own, there) in [
        (OwnFolder::Logs, false),
        (OwnFolder::Runs, false),
        (OwnFolder::Logs, true),
        (OwnFolder::Runs, true),
    ] {
        let case = format!("{own:?}, already where the link leads: {there}");
        let dir = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let goetia = goetia_folder(dir.path());
        make_goetia_as_an_install_does(dir.path());
        if there {
            let name = own.path(dir.path()).file_name().unwrap().to_owned();
            own.descriptor()
                .unwrap()
                .create_each(&[target.path().join(name)], &Judged::Unjudged)
                .unwrap();
        }
        ensure_as_made(dir.path(), OwnFolder::Goetia, Making::Make, &|_: &Path| {
            Ok(Judged::Unjudged)
        })
        .unwrap();

        let made = ensure_as_made(dir.path(), own, Making::Make, &|_: &Path| {
            make_mount_point(&goetia, target.path());
            Ok(Judged::At(target.path().canonicalize().unwrap()))
        });

        let through = fs::read_dir(target.path()).unwrap().count();
        assert_eq!(through, usize::from(there), "{case}: nothing is made through the link");
        let refused = made.err().unwrap_or_else(|| panic!("{case}: a link is refused"));
        assert!(
            matches!(&refused, Error::OwnFolderLink { path, .. } if path == &goetia),
            "{case}: {refused:?}"
        );
        let said = refused.report().to_string();
        assert!(said.contains(REINSTALL), "{case}: {said}");
    }
}

/// The refusal of the folder `changed` that `change` changes after it was found as made, while the folder `judged` is
/// judged.
fn refusal_of_a_folder_changed_while_judged(
    program_data: &Path,
    (judged, changed): (OwnFolder, OwnFolder),
    change: impl Fn(&Path),
) -> String {
    make_goetia_folders(program_data, |_| Ok(Judged::Unjudged)).unwrap();
    let (judged, changed) = (judged.path(program_data), changed.path(program_data));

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
    said
}

const JUDGED_AND_CHANGED: [(OwnFolder, OwnFolder); 3] = [
    (OwnFolder::Goetia, OwnFolder::Goetia),
    (OwnFolder::Logs, OwnFolder::Goetia),
    (OwnFolder::Logs, OwnFolder::Logs),
];

/// A folder of goetia's that another account takes over after it was found as made, while it or one in it is judged,
/// is refused with what differs and the command too.
#[skuld::test]
fn a_folder_changed_while_it_is_judged_is_refused_with_the_command(#[fixture(scm_group)] _group: &Group) {
    for folders in JUDGED_AND_CHANGED {
        let dir = tempfile::tempdir().unwrap();

        let said = refusal_of_a_folder_changed_while_judged(dir.path(), folders, |changed| set_owner(changed, USERS));

        assert!(said.contains(&format!("- owner: {};", users())), "{said}");
        assert_eq!(printed_statements(&said).len(), 1, "{said}");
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

        assert!(said.contains(MAY_NOT_BE_READ), "{said}");
        assert_eq!(printed_statements(&said).len(), 1, "{said}");
    }
}

/// So is one that gets an entry of a kind goetia does not know, which the judgement cannot read.
#[skuld::test]
fn a_folder_given_an_unknown_entry_while_it_is_judged_is_refused_with_the_command(
    #[fixture(scm_group)] _group: &Group,
) {
    for folders in JUDGED_AND_CHANGED {
        let dir = tempfile::tempdir().unwrap();
        let narrowed = RefCell::new(None);

        let said = refusal_of_a_folder_changed_while_judged(dir.path(), folders, |changed| {
            *narrowed.borrow_mut() = Some(NarrowedDacl::new(changed, WITH_AN_UNKNOWN_ENTRY));
        });

        assert!(said.contains(UNKNOWN_ENTRY), "{said}");
        assert_eq!(printed_statements(&said).len(), 1, "{said}");
    }
}

/// One that becomes a link is refused as a link, not for what it leads to, which the judgement read.
#[skuld::test]
fn a_folder_that_becomes_a_link_while_it_is_judged_is_refused_as_one(#[fixture(scm_group)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    set_owner(target.path(), USERS);

    let said = refusal_of_a_folder_changed_while_judged(dir.path(), (OwnFolder::Logs, OwnFolder::Logs), |logs| {
        make_mount_point(logs, target.path());
    });

    assert_refused_as_no_folder(&said, &logs_folder(dir.path()), "a link");
}
