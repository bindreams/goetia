//! The check of a daemon's own `logs:` path, on folders and files these tests make in a temporary directory
//! (ordinary files, with permissions the tests set on them: no system state is touched), and on stated entries for
//! the file the shim would make.

use std::fs;
use std::path::{Path, PathBuf};

use skuld::temp_dir;

use super::*;
use crate::backend::scm::shim::acl::acl_tests::windows::junction;
use crate::backend::scm::shim::acl::acl_tests::{FULL, OBJECT_INHERIT, allow, users};
use crate::backend::scm::sid::{administrators, sid_display, sid_from_parts, system};
use crate::elevation::test_support::process_user_sid;
use crate::testing::run_printed_icacls;

const CONTAINER_INHERIT_ONLY: u8 = 0x02 | 0x08;
const OBJECT_INHERIT_ONLY: u8 = OBJECT_INHERIT | 0x08;

fn id() -> Id {
    Id::try_from("nightly").unwrap()
}

/// The daemon of these tests: the account this process runs as, which owns what the tests make.
fn daemon() -> Sid {
    process_user_sid()
}

/// Makes the folder `parent\name` with protected permissions: SYSTEM and Administrators full control, the daemon
/// modify, and the entries `extra` (SDDL), each inherited by what is made in it. Returns its final path.
fn make_folder(parent: &Path, name: &str, extra: &str) -> PathBuf {
    let sddl = format!(
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;{}){extra}",
        sid_display(&daemon())
    );
    let folder = parent.join(name);
    Descriptor::from_sddl(&sddl).unwrap().create_dir(&folder).unwrap();
    folder.canonicalize().unwrap()
}

/// Makes the file `path` with permissions of its own, whatever its folder would have it inherit.
fn make_file(path: &Path) {
    make_file_with(path, "");
}

/// [`make_file`], with the entries `extra` (SDDL) besides.
fn make_file_with(path: &Path, extra: &str) {
    let sddl = format!(
        "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1301bf;;;{}){extra}",
        sid_display(&daemon())
    );
    Descriptor::from_sddl(&sddl).unwrap().create_file(path).unwrap();
}


fn check(log: &Path) -> Result<()> {
    check_log(&id(), log, &daemon())
}

/// What `check` refused of `log` for its permissions: the object, the right, and the account that has it.
fn unsafe_refusal(log: &Path) -> (PathBuf, &'static str, String) {
    match check(log) {
        Err(Error::FolderUnsafe {
            path,
            right,
            account,
            role,
        }) => {
            let FolderRole::DaemonLog { daemon: named, .. } = *role else {
                panic!("a daemon's log is refused as one: {role:?}");
            };
            assert_eq!(named, account_name(&daemon()), "the refusal names the daemon's account");
            (path, right, account)
        }
        other => panic!("{} must be refused for its permissions: {other:?}", log.display()),
    }
}

/// What `check` refused of `log` for what it is or where it is, as the text the user reads.
fn invalid_refusal(log: &Path) -> String {
    match check(log) {
        Err(Error::Invalid { daemon, message, .. }) => {
            assert_eq!(daemon, "nightly");
            message
        }
        other => panic!("{} must be refused: {other:?}", log.display()),
    }
}

#[skuld::test]
fn a_log_in_a_folder_only_the_daemon_and_administrators_can_change_is_accepted(#[fixture(temp_dir)] dir: &Path) {
    let folder = make_folder(&dir.canonicalize().unwrap(), "app", "");
    let log = folder.join("app.log");

    assert!(check(&log).is_ok(), "a file the shim would make");

    fs::write(&log, "x").unwrap();
    assert!(
        check(&log).is_ok(),
        "a file that is there, as it inherited its permissions"
    );
}

#[skuld::test]
fn a_log_that_is_there_is_judged_as_it_is_and_not_by_what_its_folder_would_pass_on(#[fixture(temp_dir)] dir: &Path) {
    let folder = make_folder(&dir.canonicalize().unwrap(), "app", "(A;OIIO;FA;;;BU)");
    let log = folder.join("app.log");
    make_file(&log);

    assert!(check(&log).is_ok());
}

/// An entry for accounts to add files that does not reach the folder's own folder is no refusal of the folder
/// above: only the folder the log is looked up in is judged strictly.
#[skuld::test]
fn an_account_that_adds_entries_above_the_logs_folder_is_accepted(#[fixture(temp_dir)] dir: &Path) {
    let outer = make_folder(&dir.canonicalize().unwrap(), "outer", "");
    let loose = format!(
        "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1301bf;;;{})(A;;0x2;;;BU)",
        sid_display(&daemon())
    );
    Descriptor::from_sddl(&loose)
        .unwrap()
        .create_dir(&outer.join("loose"))
        .unwrap();
    let folder = make_folder(&outer.join("loose"), "app", "");

    assert!(check(&folder.join("app.log")).is_ok());
}

#[skuld::test]
fn a_folder_everyone_can_write_is_refused(#[fixture(temp_dir)] dir: &Path) {
    let folder = make_folder(&dir.canonicalize().unwrap(), "app", "(A;OICI;FA;;;WD)");

    let (path, right, _account) = unsafe_refusal(&folder.join("app.log"));

    assert_eq!(path, display_path(&folder));
    assert_eq!(right, CHANGE_PERMISSIONS_OF);
}

#[skuld::test]
fn an_account_that_can_add_entries_to_the_logs_folder_is_refused(#[fixture(temp_dir)] dir: &Path) {
    for mask in ["0x2", "0x4"] {
        let folder = make_folder(
            &dir.canonicalize().unwrap(),
            &format!("app{mask}"),
            &format!("(A;OICI;{mask};;;BU)"),
        );

        let (path, right, account) = unsafe_refusal(&folder.join("app.log"));

        assert_eq!((path, right), (display_path(&folder), ADD_ENTRIES_TO), "{mask}");
        assert_eq!(account, account_name(&users()), "{mask}");
    }
}

#[skuld::test]
fn a_log_that_is_there_and_another_account_can_write_is_refused(#[fixture(temp_dir)] dir: &Path) {
    let folder = make_folder(&dir.canonicalize().unwrap(), "app", "");
    let log = folder.join("app.log");
    make_file_with(&log, "(A;;FA;;;BU)");

    let (path, right, account) = unsafe_refusal(&log);

    assert_eq!((path, right), (display_path(&log), WRITE_TO));
    assert_eq!(account, account_name(&users()));
}

/// Each refusal names what it refused, and the commands it prints, run as printed, make the path pass.
#[skuld::test]
fn the_commands_a_refusal_prints_make_the_path_pass(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();
    let me = sid_display(&daemon());
    let protected = |extra: &str| format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;{me}){extra}");

    // The log's folder: users may add entries to it.
    let explicit = make_folder(&root, "explicit", "(A;OICI;0x2;;;BU)");
    // A folder on the way: users may delete it.
    let outer = root.join("outer");
    Descriptor::from_sddl(&protected("(A;;0x10000;;;BU)"))
        .unwrap()
        .create_dir(&outer)
        .unwrap();
    let below = make_folder(&outer, "app", "");
    // The log the shim would make: the folder passes users the right to write it.
    let passes_on = make_folder(&root, "passes-on", "(A;OIIO;0x2;;;BU)");
    // A log that is there: an entry of its own lets users write it, or one it inherited.
    let own_entry = make_folder(&root, "own-entry", "");
    make_file_with(&own_entry.join("app.log"), "(A;;FA;;;BU)");
    let inherited = make_folder(&root, "inherited", "(A;OIIO;FA;;;BU)");
    fs::write(inherited.join("app.log"), "x").unwrap();

    for (folder, refused) in [
        (&explicit, display_path(&explicit)),
        (&below, display_path(&outer)),
        (&passes_on, display_path(&passes_on.join("app.log"))),
        (&own_entry, display_path(&own_entry.join("app.log"))),
        (&inherited, display_path(&inherited.join("app.log"))),
    ] {
        let log = folder.join("app.log");
        let (path, ..) = unsafe_refusal(&log);
        assert_eq!(path, refused, "the refusal names what it refused");

        run_printed_icacls(&check(&log).unwrap_err().report().to_string());

        assert!(check(&log).is_ok(), "{}: {:?}", log.display(), check(&log));
    }

    // A folder that is missing: it is made, then the command is run.
    let missing = root.join("missing").join("app");
    let said = invalid_refusal(&missing.join("app.log"));
    fs::create_dir_all(&missing).unwrap();
    run_printed_icacls(&said);
    assert!(check(&missing.join("app.log")).is_ok(), "{said}");
}

#[skuld::test]
fn a_log_the_shim_would_make_is_judged_by_what_it_would_inherit(#[fixture(temp_dir)] dir: &Path) {
    let folder = make_folder(&dir.canonicalize().unwrap(), "app", "(A;OIIO;0x2;;;BU)");
    let log = folder.join("app.log");

    let (path, right, account) = unsafe_refusal(&log);

    assert_eq!((right, account), (WRITE_TO, account_name(&users())));
    assert_eq!(path.file_name(), log.file_name());
    assert_eq!(path.parent(), Some(display_path(&folder).as_path()));
}

#[skuld::test]
fn a_missing_folder_is_refused_naming_the_first_that_is_missing(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();
    let log = root.join("a").join("b").join("app.log");

    let said = invalid_refusal(&log);

    assert!(
        said.contains(&format!("does not exist ({})", root.join("a").display())),
        "{said}"
    );
    assert!(said.contains("icacls"), "{said}");
    assert!(!root.join("a").exists(), "the check made a folder");
}

#[skuld::test]
fn a_folder_that_is_a_file_is_refused(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();
    fs::write(root.join("app"), "x").unwrap();

    let said = invalid_refusal(&root.join("app").join("app.log"));

    assert!(said.contains("not a folder"), "{said}");
}

#[skuld::test]
fn a_link_at_the_logs_name_is_refused(#[fixture(temp_dir)] dir: &Path) {
    let folder = make_folder(&dir.canonicalize().unwrap(), "app", "");
    let elsewhere = make_folder(&dir.canonicalize().unwrap(), "elsewhere", "");
    let log = folder.join("app.log");
    junction(&log, &elsewhere);

    let said = invalid_refusal(&log);

    assert!(said.contains("is a link"), "{said}");
    assert!(said.contains(&log.display().to_string()), "{said}");
}

#[skuld::test]
fn a_log_with_two_names_is_refused(#[fixture(temp_dir)] dir: &Path) {
    let folder = make_folder(&dir.canonicalize().unwrap(), "app", "");
    let log = folder.join("app.log");
    make_file(&log);
    fs::hard_link(&log, folder.join("other-name")).unwrap();

    let said = invalid_refusal(&log);

    assert!(said.contains("more than one name"), "{said}");
}

/// A stream is opened through the entry it belongs to, which the check would not see: a junction, or a file that
/// is there, is passed by as a log to be made.
#[skuld::test]
fn a_log_that_names_a_stream_is_refused(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();
    let folder = make_folder(&root, "app", "");
    let elsewhere = make_folder(&root, "elsewhere", "");
    junction(&folder.join("x.log"), &elsewhere);
    make_file(&folder.join("plain.log"));

    for log in [
        folder.join("x.log:out"),
        folder.join("plain.log::$DATA"),
        folder.join("new.log:out"),
    ] {
        let said = invalid_refusal(&log);

        assert!(said.contains(&log.display().to_string()), "{said}");
        assert!(said.contains("stream"), "{said}");
    }
}

#[skuld::test]
fn a_folder_at_the_logs_name_is_refused(#[fixture(temp_dir)] dir: &Path) {
    let folder = make_folder(&dir.canonicalize().unwrap(), "app", "");
    fs::create_dir(folder.join("app.log")).unwrap();

    let said = invalid_refusal(&folder.join("app.log"));

    assert!(said.contains("is a folder"), "{said}");
}

/// A junction on the way is judged through to the folder the log's name is looked up in, which is the final one:
/// the strict rule applies to it, whatever the junction's own permissions are.
#[skuld::test]
fn a_junction_on_the_way_is_judged_through_to_the_final_folder(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();
    let safe = make_folder(&root, "safe", "");
    let open = make_folder(&root, "open", "(A;OICI;0x2;;;BU)");
    let to_safe = root.join("to-safe");
    let to_open = root.join("to-open");
    junction(&to_safe, &safe);
    junction(&to_open, &open);

    assert!(check(&to_safe.join("app.log")).is_ok());
    let (path, right, _account) = unsafe_refusal(&to_open.join("app.log"));
    assert_eq!((path, right), (display_path(&open), ADD_ENTRIES_TO));
}

/// A folder as the entries `acl` read from it, whose entries are passed on to what is made in it.
fn folder_with(dacl: Vec<Ace>) -> ObjectSecurity {
    ObjectSecurity {
        path: PathBuf::from(r"C:\Logs\app"),
        owner: administrators(),
        protected: true,
        kind: ObjectKind::LogFolder,
        dacl: Some(dacl),
    }
}

fn account() -> Sid {
    sid_from_parts(5, &[21, 1, 2, 3, 1001])
}

fn judged(dacl: Vec<Ace>) -> std::result::Result<(), Unsafe> {
    let file = inherited_file(&folder_with(dacl), &account(), PathBuf::from(r"C:\Logs\app\app.log"));
    verdict(&[file], Some(&account()))
}

#[skuld::test]
fn the_made_file_is_the_daemons_and_holds_what_its_folder_passes_to_files() {
    let owner = sid_from_parts(3, &[0]);
    let file = inherited_file(
        &folder_with(vec![
            allow(system(), FULL, OBJECT_INHERIT),
            allow(owner, 0x1301bf, OBJECT_INHERIT_ONLY),
            allow(users(), FULL, CONTAINER_INHERIT_ONLY),
            allow(users(), FULL, 0),
        ]),
        &account(),
        PathBuf::from(r"C:\Logs\app\app.log"),
    );

    assert_eq!(file.kind, ObjectKind::File);
    assert_eq!(file.owner, account());
    assert_eq!(file.path, PathBuf::from(r"C:\Logs\app\app.log"));
    let held: Vec<(Sid, u8)> = file
        .dacl
        .unwrap()
        .into_iter()
        .map(|ace| (ace.trustee, ace.flags))
        .collect();
    assert_eq!(held, vec![(system(), 0), (account(), 0)]);
}

#[skuld::test]
fn a_creator_owner_entry_is_the_daemon_and_passes() {
    let creator_owner = sid_from_parts(3, &[0]);
    assert!(judged(vec![allow(creator_owner, FULL, OBJECT_INHERIT_ONLY)]).is_ok());
}

#[skuld::test]
fn an_owner_rights_entry_is_the_daemon_and_passes() {
    let owner_rights = sid_from_parts(3, &[4]);
    assert!(judged(vec![allow(owner_rights, FULL, OBJECT_INHERIT_ONLY)]).is_ok());
}

#[skuld::test]
fn a_creator_group_entry_is_not_trusted() {
    let creator_group = sid_from_parts(3, &[1]);

    let refusal = judged(vec![allow(creator_group.clone(), FULL, OBJECT_INHERIT_ONLY)]).unwrap_err();

    assert_eq!(refusal.account, creator_group);
    assert_eq!(refusal.path, PathBuf::from(r"C:\Logs\app\app.log"));
}

#[skuld::test]
fn an_inheritable_entry_for_files_that_lets_an_untrusted_account_tamper_is_refused() {
    for (mask, right) in [
        (0x2, WRITE_TO),
        (0x4, WRITE_TO),
        (0x4_0000, CHANGE_PERMISSIONS_OF),
        (0x8_0000, TAKE_OWNERSHIP_OF),
        (0x1_0000, DELETE_OR_RENAME),
    ] {
        for flags in [OBJECT_INHERIT, OBJECT_INHERIT_ONLY, OBJECT_INHERIT | 0x02] {
            let refusal = judged(vec![allow(users(), mask, flags)]).unwrap_err();
            assert_eq!(
                (refusal.right, refusal.account),
                (right, users()),
                "{mask:#x} {flags:#x}"
            );
        }
    }
}

#[skuld::test]
fn what_a_file_does_not_inherit_is_not_judged() {
    assert!(
        judged(vec![
            // Folders only, and not inheritable at all.
            allow(users(), FULL, CONTAINER_INHERIT_ONLY),
            allow(users(), FULL, 0),
            // Read access is not tampering.
            allow(users(), 0x12_0089, OBJECT_INHERIT),
        ])
        .is_ok()
    );
}
